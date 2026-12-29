import test from "node:test";
import assert from "node:assert/strict";
import { generateKeyPairSync, randomUUID, verify } from "node:crypto";
import { approved } from "./relay.mjs";
import { rightsVerifier,signLease } from "./rights.mjs";

const member=slot=>({slot,foxy_id:randomUUID(),binding:randomUUID(),profile:randomUUID(),minecraft_id:randomUUID(),pin:slot+"-pin"});
const host=member("host"),guest=member("guest");
const session={room:randomUUID(),invitation:randomUUID(),scope:"game",host,guest};
const account={...host,expiresAt:Date.now()+120000,accessToken:"fixture-only"};
const values={
  "minecraft/profile":{id:host.minecraft_id.replaceAll("-","")},
  "player/attributes":{privileges:{multiplayerServer:{enabled:true}}}
};

test("a local profile cannot create evidence or initiate sign-in",async t=>{
  const http=t.mock.method(globalThis,"fetch",()=>{throw Error("unexpected HTTP")});
  for(const local of [null,{...account,profile:guest.profile},{...account,binding:guest.binding},
    {...account,accessToken:"0"},{...account,expiresAt:0},{...account,foxy_id:guest.foxy_id}]){
    assert.equal(await rightsVerifier(async()=>local)(host),null);
  }
  assert.equal(await rightsVerifier()(guest),null);
  assert.equal(http.mock.calls.length,0);
});

test("only the profile and multiplayer endpoints are contacted, without a purchase lookup",async t=>{
  const urls=[];
  t.mock.method(globalThis,"fetch",async (url,options)=>{
    const endpoint=new URL(url);
    urls.push(endpoint.href);
    assert.equal(options.redirect,"error");
    assert.equal(options.headers.Authorization,"Bearer fixture-only");
    return Response.json(values[endpoint.pathname.slice(1)]);
  });
  const verified=await rightsVerifier(async()=>account)(host);
  assert.deepEqual(urls.sort(),[
    "https://api.minecraftservices.com/minecraft/profile",
    "https://api.minecraftservices.com/player/attributes"
  ]);
  assert.equal(verified,host.minecraft_id);
});

test("require a matching profile and explicit multiplayer permission",async t=>{
  let reply;
  t.mock.method(globalThis,"fetch",async url=>{
    const result=reply[new URL(url).pathname.slice(1)];
    return result instanceof Response?result:Response.json(result);
  });
  const check=rightsVerifier(async()=>account);
  for(const patch of [
    {"player/attributes":{privileges:{multiplayerServer:{enabled:false}}}},
    {"player/attributes":{privileges:{multiplayerServer:{enabled:"true"}}}},
    {"minecraft/profile":{id:guest.minecraft_id.replaceAll("-","")}},
    {"player/attributes":{}},
    {"minecraft/profile":new Response(null,{status:401})},
    {"player/attributes":new Response("private",{status:403})},
    {"minecraft/profile":new Response(".".repeat(66000))},
  ]){
    reply={...values,...patch};
    assert.equal(await check(host),null);
  }
});

test("both relay participants must have distinct verified accounts, never a flag",async()=>{
  const rows=[guest,host];
  assert.equal(await approved(session,rows,async()=>true),false);
  assert.equal(await approved(session,rows,async()=>host.minecraft_id),false);
  assert.equal(await approved(session,rows,async m=>m.minecraft_id),true);
  const duplicate={...session,guest:{...guest,minecraft_id:host.minecraft_id}};
  assert.equal(await approved(duplicate,rows,async()=>host.minecraft_id),false);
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
