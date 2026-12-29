import test from "node:test";
import assert from "node:assert/strict";
import { generateKeyPairSync, randomUUID, verify } from "node:crypto";
import { approved } from "./relay.mjs";
import { rightsVerifier,signLease } from "./rights.mjs";

const member=slot=>({slot,foxy_id:randomUUID(),binding:randomUUID(),profile:randomUUID(),minecraft_id:randomUUID(),pin:slot+"-pin"});
const host=member("host"),guest=member("guest");
const session={room:randomUUID(),invitation:randomUUID(),scope:"game",host,guest};
const account={...host};

test("a local profile cannot create evidence or initiate sign-in",async t=>{
  const http=t.mock.method(globalThis,"fetch",()=>{throw Error("unexpected HTTP")});
  for(const local of [null,{...account,profile:guest.profile},{...account,binding:guest.binding},
    {...account,foxy_id:guest.foxy_id},{...account,minecraft_id:"0"}]){
    assert.equal(await rightsVerifier(async()=>local)(host),null);
  }
  assert.equal(await rightsVerifier()(guest),null);
  assert.equal(http.mock.calls.length,0);
});

test("offline identity is resolved from Foxy ID, binding and profile without external calls",async t=>{
  const http=t.mock.method(globalThis,"fetch",()=>{throw Error("unexpected HTTP")});
  assert.equal(await rightsVerifier(async()=>account)(host),host.minecraft_id);
  assert.equal(http.mock.calls.length,0);
});

test("Foxy identities and distinct offline UUIDs authorize the game, verifier optional",async()=>{
  const rows=[guest,host];
  assert.equal(await approved(session,rows),true);
  assert.equal(await approved(session,rows,async m=>m.minecraft_id),true);
  assert.equal(await approved(session,rows,async()=>null),false);
  assert.equal(await approved(session,rows,async m=>m===host?guest.minecraft_id:host.minecraft_id),false);
  const duplicate={...session,guest:{...guest,minecraft_id:host.minecraft_id}};
  assert.equal(await approved(duplicate,rows),false);
  const unknown={...session,scope:"unknown"};
  assert.equal(await approved(unknown,rows),false);
});

test("a server grant is scoped to this channel, player and invitation",()=>{
  const key=generateKeyPairSync("ed25519"),nonce=randomUUID(),until=Date.now()+5000;
  const grant=signLease(key.privateKey,session,"guest",nonce,until);
  assert.ok(verify(null,Buffer.from(grant.body),key.publicKey,Buffer.from(grant.signature,"base64")));
  assert.deepEqual(grant.body.split("\n"),["foxy-connect/1.21.1","guest",session.room,session.invitation,
    guest.foxy_id,guest.binding,guest.profile,guest.minecraft_id,nonce,String(until)]);
  assert.throws(()=>signLease(key.privateKey,{...session,scope:"diagnostic"},"host",nonce,until));
  assert.throws(()=>signLease(key.privateKey,session,"guest",nonce,Date.now()+20000));
});
