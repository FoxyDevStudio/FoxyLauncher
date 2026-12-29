const assert = require("node:assert/strict")
const {readFileSync} = require("node:fs")
const path = require("node:path")
const {db,setup,admin,id,actor,pair,sync,lobby} = require("./lobby.cjs")
const sql = readFileSync(path.join(__dirname,"../relay.sql"),"utf8")
const pin = b => Array(32).fill(b).join(":")
const loginSql = "select public.foxy_connect_login($1,$2,$3,$4) ok"
const query = "select * from foxy_private.authenticated_members($1,$2)"

async function run(){
  const people=await setup()
  await admin(sql)
  await admin(sql)
  await sync(1,"request","Player2#1234")
  await sync(2,"accept",people[1].friend_id)
  await pair(6,1)
  const b=await pair(7,2)
  await pair(8,3)
  const room=(await lobby(1,"create")).room.id
  let inv=(await lobby(1,"invite",room,b.id)).room.invitation
  async function login(n,fingerprint,profile=id(100+n),session=id(500+n),ref=inv){
    await actor(n,session)
    return (await db.query(loginSql,[room,ref,profile,fingerprint])).rows[0].ok
  }
  async function members(){
    await admin("")
    return (await db.query(query,[room,inv])).rows
  }
  async function claim(){
    await admin("")
    return (await db.query("select foxy_private.claim_relay($1,$2) ok",[room,inv])).rows[0].ok
  }
  await admin("set role anon")
  await assert.rejects(db.query(loginSql,[room,inv,id(101),pin("AA")]),/permission denied/)
  assert.equal(await login(2,pin("BB")),false)
  await lobby(2,"accept",room,inv)
  await assert.rejects(db.query(query,[room,inv]),/permission denied/)
  await admin("insert into auth.sessions values('"+id(991)+"','"+id(1)+"',null)")
  assert.equal(await login(1,pin("AA"),id(101),id(991)),false)
  assert.equal(await login(1,pin("AA"),id(102)),false)
  assert.equal(await login(3,pin("EE")),false)
  for(const bad of [null,"",pin("aa"),pin("GG"),pin("11")+"0"])assert.equal(await login(1,bad),false)
  console.log("OK consent, ACL, unrelated member, second device session, wrong profile, malformed pins")

  assert.equal(await login(1,pin("AA")),true)
  assert.equal(await login(1,pin("AA")),true)
  assert.equal(await login(1,pin("CC")),false)
  assert.equal(await login(2,pin("AA")),false)
  assert.deepEqual(await members(),[])
  assert.equal(await claim(),false)
  assert.equal(await login(2,pin("BB")),true)
  const both=await members()
  assert.equal(both.length,2)
  assert.equal(both.find(r=>r.slot==="guest").foxy_id,b.id)
  assert.equal(both.find(r=>r.slot==="guest").pin,pin("BB"))
  assert.equal(await claim(),true)
  assert.equal(await claim(),false)
  const status=await lobby(2)
  assert.equal(status.authenticated,true)
  assert.doesNotMatch(JSON.stringify(status),/pin|device_session|account|AA:AA|BB:BB/)
  console.log("OK two unique logins, no substitution, private pins and one broker claim")

  const stale=inv
  await lobby(1,"revoke",room,inv)
  assert.deepEqual(await members(),[])
  await admin("update foxy_private.identities set last_invite=null")
  inv=(await lobby(1,"invite",room,b.id)).room.invitation
  assert.notEqual(stale,inv)
  await lobby(2,"accept",room,inv)
  assert.deepEqual(await members(),[])
  assert.equal(await login(2,pin("BB"),id(102),id(502),stale),false)
  assert.equal(await login(2,pin("DD")),true)
  assert.deepEqual(await members(),[])
  assert.equal(await login(1,pin("CC")),true)
  assert.equal((await members()).length,2)
  console.log("OK new invitation requires both devices again")

  await admin("update auth.sessions set not_after=now()+interval '6 seconds' where id='"+id(502)+"'")
  const clipped=await members()
  assert.equal(clipped.length,2)
  assert.ok(clipped.every(m=>m.lease_ms>0 && m.lease_ms<=6000))
  await admin("update auth.users set banned_until=now()+interval '1 hour' where id='"+id(7)+"'")
  assert.deepEqual(await members(),[])
  assert.equal(await login(1,pin("CC")),false)
  await admin("update auth.users set banned_until=null; delete from auth.sessions where id='"+id(502)+"'")
  assert.deepEqual(await members(),[])
  assert.equal(await login(2,pin("DD")),false)
  assert.equal(await claim(),false)
  assert.equal((await lobby(1)).room,null)
  console.log("OK shortened lease, Hub suspension, session revocation, lobby closed")
}
run().catch(e=>{console.error(e.message,e.where,e.stack.split("\n").slice(-4));process.exitCode=1}).finally(()=>db.close())
