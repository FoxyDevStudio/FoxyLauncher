import { createHash, sign } from "node:crypto";
import { connect } from "node:net";
import { createServer } from "node:tls";
import { once } from "node:events";
import { setTimeout as sleep } from "node:timers/promises";
import { approved, roomBudget } from "./relay.mjs";
import { signLease, validId } from "./rights.mjs";

const protocol = "foxy-fabric/1";
const binary = id => Buffer.from(id.replaceAll("-", ""), "hex");
const uuid = bytes => bytes.toString("hex").replace(
  /^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");

export function offlineId(name) {
  if (typeof name !== "string" || !/^[a-zA-Z0-9_]{3,16}$/.test(name)) throw Error("bad_name");
  const bytes = createHash("md5").update("OfflinePlayer:" + name, "ascii").digest();
  bytes[6] = (bytes[6] & 15) | 48;
  bytes[8] = (bytes[8] & 63) | 128;
  return uuid(bytes);
}

// TLS verifies the issuing CA. The operator binds a unique game name and Foxy ID
// to that device certificate. Only the database assigns a slot.
export function memberForCertificate(rows, cert, hostId) {
  if (!Array.isArray(rows) || rows.length !== 2 || !validId(cert.subject?.OU) ||
      !cert.fingerprint256 || !rows.some(r => r.slot === "guest") ||
      !rows.some(r => r.slot === "host" && r.foxy_id === hostId))
    throw Error("wrong_lobby");
  const row = rows.find(r => r.pin === cert.fingerprint256 && r.foxy_id === cert.subject.OU);
  if (!row || !["host","guest"].includes(row.slot)) throw Error("wrong_device");
  return {...row, minecraft_id:offlineId(cert.subject.CN)};
}

function read(socket, size) {
  return new Promise((resolve, reject) => {
    function finish(data) {
      socket.off("readable", check);
      socket.off("close", closed);
      socket.off("end", closed);
      if (data) resolve(data);
      else reject(Error("channel_closed"));
    }
    function closed() { finish(null); }
    function check() {
      const data = socket.read(size);
      if (data) finish(data);
      else if (socket.destroyed || socket.readableEnded) closed();
    }
    socket.on("readable", check);
    socket.once("close", closed);
    socket.once("end", closed);
    check();
  });
}

function leaseFrame({body, signature}) {
  const header = Buffer.alloc(4);
  header.writeUInt16BE(body.length, 2);
  return Buffer.concat([header, Buffer.from(body, "ascii"), Buffer.from(signature, "base64")]);
}

// Each accepted TLS stream owns one fixed loopback connection. Control bytes
// never come from the launcher, even if a client sends a frame-shaped payload.
async function openGuard(pair, peer, port, key) {
  const {room, invitation} = pair.session;
  const {slot} = peer;
  const guard = peer.guard = connect({host:"127.0.0.1", port});
  guard.on("error", () => pair.stop("guard_error"));
  guard.once("close", () => pair.stop("guard_closed"));
  guard.setNoDelay(true);
  guard.setTimeout(5000, () => pair.stop("guard_timeout"));
  guard.write(Buffer.of(0));
  const nonce = uuid(await read(guard, 16));
  const open = ["foxy-open/1", nonce, room, invitation, slot].join("\n");
  guard.write(Buffer.concat([binary(room), binary(invitation), Buffer.of(slot === "host" ? 0 : 1),
    sign(null, Buffer.from(open, "ascii"), key)]));
  const challenge = uuid(await read(guard, 16));
  let previous = 0;
  peer.renew = () => {
    if (pair.closed || performance.now() >= pair.deadline) throw Error("expired");
    const until = Date.now() + Math.floor(pair.deadline - performance.now());
    if (until <= previous) return;
    const lease = signLease(key, pair.session, slot, challenge, until);
    guard.write(leaseFrame(lease));
    previous = until;
  };
  peer.renew();
  if ((await read(guard, 1))[0] !== 1) throw Error("guard_rejected");
  guard.setTimeout(0);
  peer.socket.setTimeout(0);
  void pump(pair, guard, peer.socket, false).catch(() => pair.stop("server_stream"));
  void pump(pair, peer.socket, guard, true).catch(() => pair.stop("client_stream"));
}

async function pump(pair, from, to, wrap) {
  for await (const chunk of from.iterator({destroyOnReturn:false})) {
    for (let pos = 0; pos < chunk.length; pos += 16384) {
      let data = chunk.subarray(pos, pos + 16384);
      // Pace chunk bursts rather than dropping the initial world download.
      for (;;) {
        const now = performance.now();
        if (pair.closed || now >= pair.deadline) throw Error("expired");
        const reason = pair.charge(data.length, now);
        if (!reason) break;
        if (reason !== "rate") return pair.stop(reason);
        await sleep(40);
      }
      if (wrap) {
        const header = Buffer.alloc(2);
        header.writeUInt16BE(data.length);
        data = Buffer.concat([header, data]);
      }
      if (!to.write(data)) await once(to, "drain", {signal:pair.abort.signal});
    }
  }
  pair.stop("disconnect");
}

export function fabricRelay({credentials, admissionKey, hostId, fabricPort,
                             readMembers, claim, onClose}) {
  if (!validId(hostId) || !Number.isInteger(fabricPort) || fabricPort < 1 || fabricPort > 65535 ||
      admissionKey?.type !== "private" || admissionKey.asymmetricKeyType !== "ed25519" ||
      typeof readMembers !== "function" || typeof claim !== "function") throw Error("bad_config");

  const sockets = new Set();
  let active;
  let budget;
  function attach(socket, room, invitation, member) {
    if (socket.destroyed || socket.readableEnded) return;
    if (!active) {
      if (!budget || budget.room !== room) budget = {room, charge:roomBudget()};
      const pair = active = {
        session:{scope:"game", room, invitation}, peers:new Map(), charge:budget.charge,
        abort:new AbortController(), deadline:performance.now() + 120000,
        stop(reason) {
          if (pair.closed) return;
          pair.closed = true;
          pair.abort.abort();
          clearInterval(pair.watch);
          clearInterval(pair.heartbeat);
          for (const p of pair.peers.values()) {
            p.guard?.destroy();
            // Stop forwarding immediately, then allow TLS to send close_notify.
            p.socket.end();
            const timer = setTimeout(() => p.socket.destroy(), 1000);
            timer.unref();
            p.socket.once("close", () => clearTimeout(timer));
          }
          active = undefined;
          onClose?.(reason);
        }
      };
      pair.watch = setInterval(() => {
        if (performance.now() >= pair.deadline) pair.stop("expired");
      }, 100);
    }
    const pair = active;
    if (pair.session.room !== room || pair.session.invitation !== invitation ||
        pair.peers.has(member.slot)) return socket.destroy();
    pair.session[member.slot] = member;
    const peer = {socket, slot:member.slot, expiry:Date.parse(socket.getPeerCertificate().valid_to)};
    pair.peers.set(member.slot, peer);
    socket.once("close", () => pair.stop("disconnect"));
    socket.once("end", () => pair.stop("disconnect"));
    if (pair.peers.size === 2) activate(pair).catch(() => pair.stop("activation"));
  }

  async function refresh(pair) {
    const {session} = pair;
    const at = performance.now();
    const rows = await readMembers(session.room, session.invitation);
    if (!await approved(session, rows) || pair.closed || performance.now() >= pair.deadline)
      throw Error("revoked");
    const cap = Math.min(10000, ...rows.map(row => row.lease_ms),
      ...Array.from(pair.peers.values(), p => p.expiry - Date.now()));
    if (!Number.isInteger(cap) || at + cap <= performance.now()) throw Error("expired");
    pair.deadline = at + cap;
    for (const p of pair.peers.values()) p.renew?.();
  }

  async function activate(pair) {
    await refresh(pair);
    if (await claim(pair.session.room, pair.session.invitation) !== true) throw Error("used");
    await refresh(pair);
    let checking = false;
    pair.heartbeat = setInterval(async () => {
      if (checking) return;
      checking = true;
      try { await refresh(pair); }
      catch { pair.stop("revoked"); }
      finally { checking = false; }
    }, 3000);
    for (const p of pair.peers.values()) {
      // Don't start the vanilla login timeout during JVM startup.
      const start = () => {
        if (pair.closed || p.socket.readableEnded) return;
        openGuard(pair, p, fabricPort, admissionKey).catch(() => pair.stop("guard_handshake"));
      };
      p.socket.setTimeout(125000);
      p.socket.write(Buffer.of(1));
      if (p.socket.readableLength) start();
      else p.socket.once("readable", start);
    }
  }

  async function identify(socket) {
    const cert = socket.getPeerCertificate();
    if (!socket.authorized || socket.isSessionReused() || socket.alpnProtocol !== protocol ||
        !validId(cert.subject?.OU)) return socket.destroy();
    const header = await read(socket, 32);
    const room = uuid(header.subarray(0, 16)), invitation = uuid(header.subarray(16));
    if (!validId(room) || !validId(invitation)) return socket.destroy();
    // authenticated_members returns no rows until both devices register their pins.
    const end = performance.now() + 115000;
    while (!socket.destroyed && performance.now() < end) {
      const rows = await readMembers(room, invitation);
      if (rows.length === 0) { await sleep(1000); continue; }
      return attach(socket, room, invitation, memberForCertificate(rows, cert, hostId));
    }
    socket.destroy();
  }

  const server = createServer({
    key:credentials.key, cert:credentials.cert, ca:credentials.ca, requestCert:true,
    rejectUnauthorized:true, minVersion:"TLSv1.3", maxVersion:"TLSv1.3",
    handshakeTimeout:5000, ALPNProtocols:[protocol]
  }, socket => {
    sockets.add(socket);
    socket.once("close", () => sockets.delete(socket));
    socket.on("error", () => socket.destroy());
    socket.setNoDelay(true);
    socket.setTimeout(120000, () => socket.destroy());
    identify(socket).catch(() => socket.destroy());
  });
  server.maxConnections = 8;
  return {
    async start(port = 0, host = "127.0.0.1") {
      server.listen(port, host);
      await once(server, "listening");
      return server.address().port;
    },
    revoke() { active?.stop("revoked"); },
    close() {
      server.close();
      active?.stop("shutdown");
      for (const socket of sockets) socket.destroy();
    }
  };
}

export function postgresAuthority(db) {
  return {
    async readMembers(room, invitation) {
      return (await db.query("select * from foxy_private.authenticated_members($1,$2)",
        [room, invitation])).rows;
    },
    async claim(room, invitation) {
      return (await db.query("select foxy_private.claim_relay($1,$2) ok",
        [room, invitation])).rows[0]?.ok === true;
    }
  };
}
