import test from "node:test";
import assert from "node:assert/strict";
import { approved, roomBudget, tickets } from "./relay.mjs";

const host = {slot:"host",foxy_id:"a",binding:"device1",profile:"one",pin:"host-pin"};
const guest = {slot:"guest",foxy_id:"b",binding:"device2",profile:"two",pin:"guest-pin"};
const room = {room:"world",invitation:"invite",scope:"game",host,guest};

test("a confirmed invitation alone never authorizes a game",async()=>{
  assert.equal(await approved(room,[host,guest]),false);
  for (const who of [host,guest]) {
    assert.equal(await approved(room,[guest,host],async m=>m !== who),false);
  }
  assert.equal(await approved(room,[host,guest],async()=>({ok:true})),false);
  assert.equal(await approved({...room,scope:"unknown"},[host,guest]),false);
});
test("accepted invitation and Foxy identities authorize the game without a Microsoft session",async()=>{
  const game={...room,host:{...host,minecraft_id:"00000000-0000-4000-8000-000000000001"},
    guest:{...guest,minecraft_id:"00000000-0000-4000-8000-000000000002"}};
  assert.equal(await approved(game,[guest,host]),true);
  const duplicate={...game,guest:{...game.guest,minecraft_id:game.host.minecraft_id}};
  assert.equal(await approved(duplicate,[guest,host]),false);
});
test("same two current profiles and bindings required even in diagnostics",async()=>{
  const session={...room,scope:"diagnostic"};
  assert.ok(await approved(session,[guest,host]));
  for(const field of ["foxy_id","binding","profile","slot","pin"]){
    assert.equal(await approved(session,[host,{...guest,[field]:"other"}]),false);
  }
  for(const rows of [[],[host],[host,host],[host,guest,host]])assert.equal(await approved(session,rows),false);
});
test("role-bound admission is single use and expires at 15 seconds",async()=>{
  const t=tickets();
  const one=t.issue("host",0);
  assert.equal(t.issue("host",1),null);
  assert.equal(t.take("guest",one,1),false);
  assert.equal(t.take("host",one.subarray(1),1),false);
  assert.equal(t.take("host",one,15000),false);
  const two=t.issue("host",15000);
  assert.equal(t.take("host",one,15001),false);
  const results=await Promise.all(Array.from({length:8},async()=>t.take("host",two,15001)));
  assert.equal(results.filter(Boolean).length,1);
  assert.equal(t.issue("host",16000),null);
});
test("a single budget survives direction changes and new invitations",()=>{
  const charge=roomBudget(0,500001);
  assert.equal(charge(250000,0),null);
  assert.equal(charge(1,0),"rate");
  assert.equal(charge(500,1),null);
  assert.equal(charge(249501,500),"rate");
  assert.equal(charge(249500,500),null);
  assert.equal(charge(2,600),"quota");
  assert.equal(charge(1,600),null);
  assert.equal(charge(1,601),"quota");
  assert.equal(roomBudget(0)(1,3600000),"expired");
});
