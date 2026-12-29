import { randomBytes, timingSafeEqual } from "node:crypto";
import { createServer } from "node:tls";
import { signLease, validId } from "./rights.mjs";

// One broker per accepted invitation. There is no dial/connect API.
// Both peers initiate mTLS, then run a second, peer-to-peer TLS session inside it.
const roles = ["host", "guest"];
const TICKET_MS = 15_000;
const LEASE_MS = 10_000;
const MAX_MS = 3_600_000;
const MAX_BUFFER = 65_536;

export function roomBudget(now = performance.now(), remaining = 1024 ** 3) {
  // Shared across both directions and all invitations for the same room.
  let credit = 250_000;
  let last = now;
  return (bytes, at) => {
    if (at - now >= MAX_MS || at < last) return "expired";
    if (bytes > remaining) return "quota";
    credit = Math.min(250_000, credit + (at - last) * 500);
    last = at;
    if (bytes > credit) return "rate";
    credit -= bytes;
    remaining -= bytes;
    return null;
  };
}

// This is server state. A client never supplies a role, Foxy ID, destination or
// identity result. The accepted invitation plus both Foxy identities authorize
// the game scope; an external verifier is optional and only confirms the UUIDs.
export async function approved(session, members, verifyGame) {
  if (!Array.isArray(members) || members.length !== 2) return false;
  const [host,guest] = roles.map(role => members.find(row => row.slot === role));
  if (!host || !guest || host.foxy_id === guest.foxy_id || host.binding === guest.binding ||
      host.pin === guest.pin) return false;
  for (const member of [host,guest]) {
    const expected = session[member.slot];
    for (const key of ["foxy_id","binding","profile","pin"]) {
      if (!member[key] || member[key] !== expected[key]) return false;
    }
  }
  if (session.scope === "diagnostic") return true;
  if (session.scope !== "game") return false;
  const ids = [session.host.minecraft_id,session.guest.minecraft_id];
  if (!ids.every(validId) || ids[0] === ids[1]) return false;
  if (!verifyGame) return true;
  const decisions = await Promise.all([host,guest].map(m => verifyGame(m, session.room, session.invitation)));
  return decisions.every((v,i) => v === ids[i]);
}

export function tickets() {
  const pending = new Map();
  const consumed = new Set();
  return {
    issue(role, now) {
      if (consumed.has(role) || pending.get(role)?.expires > now) return null;
      const value = randomBytes(32);
      pending.set(role, {value, expires: now + TICKET_MS});
      return value;
    },
    take(role, bytes, now) {
      const ticket = pending.get(role);
      if (!ticket || ticket.expires <= now || bytes.length !== 32 ||
          !timingSafeEqual(bytes, ticket.value)) return false;
      pending.delete(role);
      consumed.add(role);
      return true;
    },
    clear() { pending.clear(); }
  };
}

// Callers supply two separately authenticated certificate pins and the server's
// authoritative database reader. Fail closed when either source is unavailable.
export function relay({ credentials, session, readMembers, claim, verifyGame, charge, onClose }) {
  if (!session.room || !session.invitation || !session.host.pin || !session.guest.pin ||
      session.host.pin === session.guest.pin || typeof charge !== "function" || typeof claim !== "function" ||
      !["diagnostic", "game"].includes(session.scope)) throw Error("bad_session");

  const passes = tickets();
  const joined = new Map();
  const connections = new Set();
  let ended = false, active = false, checking;
  const started = performance.now();
  let lease = started + LEASE_MS;
  const bytes = { host:0, guest:0 };

  function stop(reason) {
    if (ended) return;
    ended = true;
    clearInterval(heartbeat);
    clearInterval(watchdog);
    passes.clear();
    server.close();
    for (const socket of connections) socket.destroy();
    onClose?.({reason,bytes:{...bytes}});
  }

  function alive() {
    const now = performance.now();
    if (now >= lease) stop("lease");
    if (now - started >= MAX_MS) stop("expired");
    if (!active && now - started >= 120_000) stop("join_timeout");
    return !ended;
  }

  async function allowed() {
    if (!alive()) return false;
    const at = performance.now();
    try {
      const rows = await readMembers(session.room, session.invitation);
      if (!await approved(session, rows, verifyGame)) {
        stop("revoked");
        return false;
      }
      if (!alive()) return false;
      const cap = Math.min(LEASE_MS, ...rows.map(row => row.lease_ms));
      if (!Number.isInteger(cap) || cap <= 0) return stop("lease");
      lease = at + cap;
    } catch { stop("authority_unavailable"); }
    return alive();
  }

  async function recheck() {
    if (ended) return;
    if (checking) await checking;
    if (ended) return;
    checking = allowed();
    await checking;
    checking = undefined;
  }

  function forward(role, source, destination) {
    source.on("data", chunk => {
      if (!alive()) return;
      if (session.scope === "diagnostic" && bytes.host + bytes.guest + chunk.length > 32768)
        return stop("diagnostic_limit");
      const rejection = charge(chunk.length, performance.now());
      if (rejection) return stop(rejection);
      if (destination.writableLength + chunk.length > MAX_BUFFER) return stop("buffer");
      bytes[role] += chunk.length;
      if (!destination.write(chunk)) {
        source.pause();
        destination.once("drain", () => { if (alive()) source.resume(); });
      }
    });
  }

  async function join(role, socket, token) {
    // Consume synchronously before the first await, including on failed rechecks.
    if (!passes.take(role, token, performance.now())) return socket.destroy();
    joined.set(role, socket);
    socket.once("close", () => stop("disconnect"));
    socket.once("end", () => stop("disconnect"));
    socket.setTimeout(TICKET_MS, () => stop("join_timeout"));
    if (joined.size !== 2 || !await allowed()) return;
    if (await claim(session.room,session.invitation) !== true) return stop("used_invitation");
    if (!await allowed()) return;
    const a = joined.get("host"), b = joined.get("guest");
    if (a.destroyed || b.destroyed) return stop("disconnect");
    active = true;
    for (const s of [a,b]) {
      s.setTimeout(0);
      s.write(Buffer.of(1));
    }
    forward("host", a, b);
    forward("guest", b, a);
    a.resume();
    b.resume();
  }

  const server = createServer({
    key:credentials.key, cert:credentials.cert, ca:credentials.ca,
    requestCert:true, rejectUnauthorized:true, minVersion:"TLSv1.3", maxVersion:"TLSv1.3",
    handshakeTimeout:5000, ALPNProtocols:["foxy-game/1","foxy-check/1","foxy-stream/1"]
  }, socket => {
    // Only the TLSSocket owns its transport. Do not close the underlying TCP
    // handle a second time while TLS still has writes in flight.
    connections.add(socket);
    socket.once("close", () => connections.delete(socket));
    socket.on("error", () => socket.destroy());
    const role = roles.find(r => session[r].pin === socket.getPeerCertificate()?.fingerprint256);
    if (!role || !socket.authorized || socket.isSessionReused() || !alive()) return socket.destroy();
    socket.setNoDelay(true);
    socket.setTimeout(5000, () => socket.destroy());
    if (socket.alpnProtocol === "foxy-stream/1") {
      // Fixed-size binary admission, no parsing of user-supplied routes or hostnames.
      const token = Buffer.alloc(32);
      let used = 0;
      function read(chunk) {
        if (chunk.length + used > token.length) return socket.destroy();
        used += chunk.copy(token, used);
        if (used < token.length) return;
        socket.pause();
        socket.off("data", read);
        join(role, socket, token).catch(() => stop("join_error"));
      }
      socket.on("data", read);
      return;
    }
    const protocol = session.scope === "game" ? "foxy-game/1" : "foxy-check/1";
    if (socket.alpnProtocol !== protocol) return socket.end(Buffer.of(0));
    allowed().then(ok => {
      if (!ok || ended || socket.destroyed) return socket.destroy();
      const ticket = passes.issue(role, performance.now());
      socket.end(ticket ?? Buffer.of(0));
    }).catch(() => stop("authority_unavailable"));
  });
  server.maxConnections = 8;
  server.on("error", () => stop("listener"));
  const heartbeat = setInterval(recheck, 5000);
  const watchdog = setInterval(alive, 200);
  return {
    // The only listener for the isolated build is IPv4 loopback on an ephemeral port.
    start: () => new Promise((resolve,reject) => {
      server.once("error",reject);
      server.listen(0,"127.0.0.1",()=>resolve(server.address().port));
    }),
    revoke: () => stop("revoked"),
    // Only the server-side transport may call this. Never accept challenges
    // submitted by a game client or expose this method as a public RPC.
    grant: (key,slot,challenge) => {
      if (!active || !alive() || !joined.has(slot) || session.scope!=="game") return null;
      const remaining=Math.floor(lease-performance.now());
      return remaining>0 ? signLease(key,session,slot,challenge,Date.now()+remaining) : null;
    },
    recheck
  };
}
