import test from "node:test";
import assert from "node:assert/strict";
import { generateKeyPairSync, randomUUID } from "node:crypto";
import { fabricRelay, memberForCertificate, offlineId } from "./fabric.mjs";

test("Fabric uses the offline UUID for the exact certified nickname", () => {
  assert.equal(offlineId("Player1"), "681f539b-8bb8-3f85-85e5-a2945f6c6539");
  assert.notEqual(offlineId("Player1"), offlineId("player1"));
  for (const bad of ["", "ab", "A".repeat(17), "Alice\nBob", ["Alice", "Bob"]])
    assert.throws(() => offlineId(bad), /bad_name/);
});

test("certificate, pin, owner and both slots must belong to this lobby", () => {
  const host = {slot:"host", foxy_id:randomUUID(), pin:"first"};
  const guest = {slot:"guest", foxy_id:randomUUID(), pin:"second"};
  const rows = [guest, host];
  const cert = {fingerprint256:guest.pin, subject:{OU:guest.foxy_id, CN:"Player2"}};
  const select = (members, identity = cert, owner = host.foxy_id) =>
    memberForCertificate(members, identity, owner);
  assert.deepEqual(select(rows), {...guest, minecraft_id:offlineId("Player2")});
  assert.throws(() => select([guest]), /wrong_lobby/);
  assert.throws(() => select(rows, cert, randomUUID()), /wrong_lobby/);
  assert.throws(() => select(rows, {...cert, fingerprint256:host.pin}), /wrong_device/);
  assert.throws(() => select(rows, {...cert, subject:{...cert.subject, OU:host.foxy_id}}), /wrong_device/);
});

test("dedicated listener fails closed without the admission authority", () => {
  const opts = {hostId:randomUUID(), fabricPort:25565, readMembers:async () => [], claim:async () => false};
  assert.throws(() => fabricRelay(opts), /bad_config/);
  const {publicKey, privateKey} = generateKeyPairSync("ed25519");
  assert.throws(() => fabricRelay({...opts, admissionKey:publicKey}), /bad_config/);
  assert.throws(() => fabricRelay({...opts, admissionKey:privateKey, claim:null}), /bad_config/);
  assert.throws(() => fabricRelay({...opts, admissionKey:privateKey, fabricPort:0}), /bad_config/);
});
