// PostgreSQL in memory. No environment credentials or external calls.
const {PGlite}=require('@electric-sql/pglite')
const assert=require('node:assert/strict'),fs=require('node:fs'),path=require('node:path')
const db=new PGlite()
const sql=file=>fs.readFileSync(path.join(__dirname,'../..',file),'utf8')
const id=n=>'00000000-0000-4000-8000-'+String(n).padStart(12,'0')
const q=async (s,args=[])=>(await db.query(s,args)).rows
const actor=(n,sid=id(n+500))=>db.exec("reset role; set request.jwt.claim.sub='"+id(n)+"'; set request.jwt.claim.sid='"+sid+"'; set role authenticated;")
let checks=0
async function test(name,run){await run(); console.log('OK',++checks,name)}
const fail=async (action,pattern)=>assert.rejects(action,pattern)
const hub=async (n,op='status',ref=null)=>{await actor(n);return (await q('select public.foxy_hub_device($1,$2) r',[op,ref]))[0].r}
const lobby=async(n,op='status',room=null,target=null,code=null,profile=id(n+100))=>{
 await actor(n)
 return (await q('select public.foxy_lobby($1,$2,$3,$4,$5) r',[op,profile,room,target,code]))[0].r
}
const sync=async(n,op='sync',target='',tag='Player'+n+'#1234')=>{
 await actor(n)
 return (await q("select public.foxy_sync_v2($1,$2,null,$3,$4) r",[id(n),tag,op,target]))[0].r
}
async function pair(user,device){
 const init=await hub(user,'issue')
 assert.match(init.code,/^[A-F0-9]{20}$/)
 const waiting=await lobby(device,'pair',null,null,init.code)
 assert.equal(waiting.state,'waiting')
 assert.equal((await lobby(device,'status',null,null,null,id(999))).state,'other_profile')
 const pending=await hub(user)
 assert(!pending.code && pending.pending.tag)
 assert.equal(waiting.check,pending.pending.id.slice(0,8).toUpperCase())
 await fail(hub(user,'approve',init.pending.id),/stale_request/)
 const linked=await hub(user,'approve',pending.pending.id)
 assert.equal((await lobby(device)).id,linked.id)
 await fail(hub(user,'approve',pending.pending.id),/stale_request/)
 return linked
}
async function admin(s){await db.exec('reset role; '+s)}
async function setup(){
 await db.exec(`create role anon;create role authenticated;create schema auth;
 create table auth.users(id uuid primary key,is_anonymous boolean not null,email_confirmed_at timestamptz,banned_until timestamptz);
 create table auth.sessions(id uuid primary key,user_id uuid references auth.users,not_after timestamptz);
 create function auth.jwt() returns jsonb language sql as $$ select jsonb_build_object('session_id',current_setting('request.jwt.claim.sid',true)) $$;
 create function auth.uid() returns uuid language sql as $$ select current_setting('request.jwt.claim.sub',true)::uuid $$;
 create publication supabase_realtime;`)
 for(let n=1;n<=10;n++){
  await q('insert into auth.users values($1,$2,case when $3 then now() end,null)',[id(n),n<=5,n>5&&n!==10])
  await q('insert into auth.sessions values($1,$2,null)',[id(n+500),id(n)])
 }
 await db.exec(sql('friends.sql'))
 await db.exec(sql('foxy-connect.sql'))
 await db.exec(sql('foxy-connect.sql'))
 const people={}
 for(let i=1;i<=5;i++)people[i]=await sync(i)
 return people
}
async function run(){
 const people=await setup()
 await test('ACL, roles, verified users',async()=>{
  await db.exec('reset role; set role anon')
  await fail(q("select public.foxy_hub_device('issue')"),/permission denied/)
  await fail(q("select public.foxy_lobby('status',$1)",[id(3)]),/permission denied/)
  await fail(hub(1,'issue'),/confirmed_account_required/)
  await fail(hub(10,'issue'),/confirmed_account_required/)
  await fail(lobby(6),/invalid_device/)
  await fail(q('select * from foxy_private.identities'),/permission denied/)
 })
 await test('expiry, cancel and one-use code',async()=>{
  const created=await hub(9,'issue')
  await admin("update foxy_private.pairings set expires=now()-interval '1 minute'")
  await fail(lobby(5,'pair',null,null,created.code),/bad_code/)
  assert.equal((await hub(9)).pending,null)
  await admin('update foxy_private.identities set last_code=null')
  const x=await hub(9,'issue')
  await lobby(5,'pair',null,null,x.code)
  await fail(lobby(5,'pair',null,null,x.code),/busy/)
  await fail(lobby(4,'pair',null,null,x.code),/bad_code/)
  const pending=(await hub(9)).pending
  await fail(hub(8,'approve',pending.id),/stale_request/)
  await hub(9,'cancel',pending.id)
  assert.equal((await lobby(5)).state,'unlinked')
 })
 const a=await pair(6,1), b=await pair(7,2), c=await pair(8,3)
 await test('account, device and profile binding',async()=>{
  assert.notEqual(a.id,b.id)
  assert.equal((await lobby(1,'status',null,null,null,id(991))).state,'other_profile')
  await fail(lobby(1,'create',null,null,null,id(991)),/wrong_profile/)
  await fail(lobby(5,'create'),/not_linked/)
  await fail(hub(6,'issue'),/busy/)
 })
 const room=(await lobby(1,'create')).room.id
 await test('host-only and accepted friendships',async()=>{
  await fail(lobby(1,'create'),/busy/)
  await fail(lobby(1,'invite',room,c.id),/not_available/)
  await sync(1,'request','Player2#1234')
  await fail(lobby(1,'invite',room,b.id),/not_available/)
  await sync(2,'accept',people[1].friend_id)
  await sync(1,'sync','','Renamed#4321')
  assert.equal((await lobby(2)).contacts[0].tag,'Renamed#4321')
  assert.equal((await lobby(1)).id,a.id)
 })
 const invite=(await lobby(1,'invite',room,b.id)).room.invitation
 await test('wrong guest, room, stale invite, role',async()=>{
  await fail(lobby(3,'accept',room,invite),/stale_request/)
  await fail(lobby(2,'accept',id(99),invite),/stale_request/)
  await fail(lobby(2,'accept',room,id(88)),/stale_request/)
  await fail(lobby(2,'close',room),/not_host/)
  await fail(lobby(1,'accept',room,invite),/stale_request/)
  assert.equal((await lobby(3)).room,null)
 })
 await test('status renews the host lease but not a pending invitation',async()=>{
  await admin("update foxy_private.lobbies set host_until=now()+interval '20 seconds',guest_until=now()+interval '25 seconds'")
  await lobby(1)
  await lobby(2)
  await admin('')
  const [row]=await q("select host_until>now()+interval '60 seconds' as live, guest_until<now()+interval '30 seconds' as pending from foxy_private.lobbies")
  assert.deepEqual(row,{live:true,pending:true})
 })
 await test('explicit acceptance, replay and revocation',async()=>{
  assert.equal((await lobby(2,'accept',room,invite)).room.accepted,true)
  await fail(lobby(2,'accept',room,invite),/stale_request/)
  await admin("update foxy_private.lobbies set guest_until=now()+interval '15 seconds'")
  assert.equal((await lobby(2)).room.accepted,true)
  await admin('')
  assert((await q("select guest_until>now()+interval '60 seconds' as live from foxy_private.lobbies"))[0].live)
  assert.equal((await lobby(1)).room.accepted,true)
  await lobby(1,'revoke',room,invite)
  assert.equal((await lobby(2)).room,null)
  await fail(lobby(2,'accept',room,invite),/stale_request/)
  await fail(lobby(1,'invite',room,b.id),/rate_limit/)
 })
 const again=async()=>{await admin("update foxy_private.identities set last_invite=null");return (await lobby(1,'invite',room,b.id)).room.invitation}
 await test('invite timeout and stale replay',async()=>{
  const ref=await again()
  await admin("update foxy_private.lobbies set guest_until=now()-interval '1 second'")
  await fail(lobby(2,'accept',room,ref),/stale_request/)
  assert.equal((await lobby(2)).room,null)
  const next=await again()
  await fail(lobby(2,'accept',room,ref),/stale_request/)
  await lobby(2,'decline',room,next)
  assert.equal((await lobby(1)).room.guest,null)
 })
 await test('leave and expiry of active guest',async()=>{
  let ref=await again()
  await lobby(2,'accept',room,ref)
  await lobby(2,'leave',room,ref)
  ref=await again()
  await lobby(2,'accept',room,ref)
  await admin("update foxy_private.lobbies set guest_until=now()-interval '1 second'")
  assert.equal((await lobby(1)).room.guest,null)
 })
 await test('friendship removal invalidates lobbies',async()=>{
  const ref=await again()
  await lobby(2,'accept',room,ref)
  await sync(2,'remove',people[1].friend_id)
  assert.equal((await lobby(2)).room,null)
  assert.equal((await lobby(1)).room,null)
 })
 await test('host lease, time limit and explicit close',async()=>{
  for(const col of ['host_until','expires']){
   await lobby(1,'create')
   await admin("update foxy_private.lobbies set "+col+"=now()-interval '1 second'")
   assert.equal((await lobby(1)).room,null)
  }
  const r=(await lobby(1,'create')).room
  assert.equal((await lobby(1,'close',r.id)).room,null)
 })
 await test('device reset, stable ID on a new device, no leaked auth ID',async()=>{
  await lobby(1,'create')
  await fail(hub(6,'unlink',b.device.ref),/stale_request/)
  await hub(6,'unlink',a.device.ref)
  assert.equal((await lobby(1)).state,'unlinked')
  await admin('update foxy_private.identities set last_code=null')
  const next=await pair(6,4)
  assert.equal(next.id,a.id)
  const status=await lobby(4)
  assert.equal(status.room,null)
  assert(!JSON.stringify(status).includes(id(6)))
  assert(!JSON.stringify(status).match(/address|token|port|secret|password/))
  await fail(lobby(4,'unlink',null,a.id),/stale_request/)
  await lobby(4,'unlink',null,status.binding)
  assert.equal((await hub(6)).device,null)
 })
 await test('re-linking the same device invalidates old unlink operations',async()=>{
  await admin('update foxy_private.identities set last_code=null')
  await hub(7,'unlink',b.device.ref)
  const fresh=await pair(7,2)
  assert.equal(fresh.id,b.id)
  assert.notEqual(fresh.device.ref,b.device.ref)
  await fail(hub(7,'unlink',b.device.ref),/stale_request/)
  await fail(lobby(2,'unlink',null,b.device.ref),/stale_request/)
  assert.equal((await lobby(2)).binding,fresh.device.ref)
 })
 await test('active guest unlink closes both sides immediately',async()=>{
  await sync(3,'request','Player2#1234')
  await sync(2,'accept',people[3].friend_id)
  const r=(await lobby(3,'create')).room
  const invite=(await lobby(3,'invite',r.id,b.id)).room.invitation
  await lobby(2,'accept',r.id,invite)
  await hub(7,'unlink',(await hub(7)).device.ref)
  assert.equal((await lobby(2)).state,'unlinked')
  assert.equal((await lobby(3)).room,null)
 })
 await test('a second session cannot impersonate a confirmed device or unlink it',async()=>{
  await admin('')
  await q('insert into auth.sessions values($1,$2,null)',[id(999),id(3)])
  await actor(3,id(999))
  const call=(op,target=null)=>q("select public.foxy_lobby($1,$2,null,$3,null) r",[op,id(103),target])
  assert.deepEqual((await call('status'))[0].r,{state:'relink'})
  await fail(call('create'),/invalid_device/)
  await fail(call('unlink',c.device.ref),/invalid_device/)
  await actor(3,id(501))
  await fail(call('status'),/invalid_device/)
  await actor(3,'')
  await fail(call('status'),/invalid_device/)
  assert.equal((await lobby(3)).id,c.id)
 })
 await test('expired device login and suspended Hub account fail closed',async()=>{
  await admin("update auth.sessions set not_after=now()-interval '1 second' where user_id='"+id(3)+"'")
  await fail(lobby(3),/invalid_device/)
  await admin("update auth.sessions set not_after=null;update auth.users set banned_until=now()+interval '1 minute' where id='"+id(8)+"'")
  assert.equal((await lobby(3)).state,'relink')
  await fail(lobby(3,'create'),/invalid_device/)
  await fail(hub(8),/confirmed_account_required/)
 })
 await test('legacy pending link never blocks a new pairing',async()=>{
  const issue=await hub(9,'issue')
  await lobby(5,'pair',null,null,issue.code)
  await admin("update foxy_private.pairings set device_session=null where device='"+id(5)+"'")
  assert.equal((await lobby(5)).state,'unlinked')
  assert.equal((await hub(9)).pending,null)
  await admin("update foxy_private.identities set last_code=null where account='"+id(9)+"'")
  const next=await hub(9,'issue')
  assert.equal((await lobby(5,'pair',null,null,next.code)).state,'waiting')
  await admin("delete from auth.sessions where id='"+id(505)+"'")
  assert.equal((await hub(9)).pending,null)
 })
 console.log('PASS',checks,'groups')
}
module.exports={setup,db,lobby,hub,sync,id,admin,actor,pair}
if(require.main===module)run().catch(e=>{console.error(e.message,e.position,e.where,e.stack.split('\n').slice(-3));process.exitCode=1}).finally(()=>db.close())
