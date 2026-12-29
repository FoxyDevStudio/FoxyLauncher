-- Install AFTER friends.sql (or friends-security-migration.sql). Private lobbies only.
-- No gameplay credentials, addresses, network routes or entitlement grants.
begin;

create table if not exists foxy_private.identities (
  account uuid primary key references auth.users(id) on delete cascade,
  foxy_id uuid unique not null default gen_random_uuid(),
  device uuid unique references public.foxy_players(owner) on delete set null,
  binding uuid,
  profile uuid,
  last_code timestamptz,
  last_invite timestamptz
);
create table if not exists foxy_private.pairings (
  account uuid primary key references foxy_private.identities on delete cascade,
  request_id uuid not null default gen_random_uuid(),
  code text unique,
  expires timestamptz not null,
  device uuid unique references public.foxy_players(owner) on delete cascade,
  profile uuid,
  label text
);
-- A device session survives access-token refresh, but is not interchangeable
-- with another sign-in as the same auth user. Never send this ID to a peer.
alter table foxy_private.identities add column if not exists device_session uuid;
alter table foxy_private.pairings add column if not exists device_session uuid;
create table if not exists foxy_private.lobbies (
  room_id uuid primary key default gen_random_uuid(),
  host uuid not null unique references foxy_private.identities(foxy_id) on delete cascade,
  guest uuid unique references foxy_private.identities(foxy_id) on delete cascade,
  invite_id uuid unique,
  accepted boolean not null default false,
  expires timestamptz not null,
  host_until timestamptz not null,
  guest_until timestamptz,
  check (guest is distinct from host),
  check ((guest is null and invite_id is null and guest_until is null and not accepted)
      or (guest is not null and invite_id is not null and guest_until is not null))
);
alter table foxy_private.identities enable row level security;
alter table foxy_private.pairings enable row level security;
alter table foxy_private.lobbies enable row level security;
revoke all on foxy_private.identities,foxy_private.pairings,foxy_private.lobbies from public,anon,authenticated;

create or replace function foxy_private.session_live(owner_ref uuid, session_ref uuid, anonymous_user boolean)
returns boolean language sql stable set search_path='' as $$
  select exists (
    select from auth.sessions s join auth.users u on u.id=s.user_id
    where s.id=session_ref and s.user_id=owner_ref and u.is_anonymous=anonymous_user
      and (anonymous_user or u.email_confirmed_at is not null)
      and (s.not_after is null or s.not_after>statement_timestamp())
      and (u.banned_until is null or u.banned_until<=statement_timestamp())
  )
$$;

create or replace function foxy_private.signed_in(i foxy_private.identities)
returns boolean language sql stable set search_path='' as $$
  select i.binding is not null and i.profile is not null
    and foxy_private.session_live(i.device,i.device_session,true)
    and exists(select from auth.users a where a.id=i.account and a.is_anonymous is false
      and a.email_confirmed_at is not null and (a.banned_until is null or a.banned_until<=statement_timestamp()))
$$;
revoke all on function foxy_private.session_live(uuid,uuid,boolean),
 foxy_private.signed_in(foxy_private.identities) from public,anon,authenticated;

-- Do not let a removed and subsequently re-added friendship resurrect an invitation.
create or replace function foxy_private.forget_lobby()
returns trigger language plpgsql security definer set search_path='' as $$
begin
  if tg_table_name='foxy_links' then
    delete from foxy_private.lobbies r using foxy_private.identities h,foxy_private.identities g
    where h.foxy_id=r.host and g.foxy_id=r.guest
      and (h.device,g.device) in ((old.sender,old.recipient),(old.recipient,old.sender));
  elsif old.device is distinct from new.device then
    delete from foxy_private.lobbies where old.foxy_id in (host,guest);
  end if;
  return null;
end $$;
revoke all on function foxy_private.forget_lobby() from public,anon,authenticated;
drop trigger if exists foxy_forget_lobby on public.foxy_links;
create trigger foxy_forget_lobby after delete on public.foxy_links
 for each row when (old.accepted) execute function foxy_private.forget_lobby();
drop trigger if exists foxy_unlink_lobby on foxy_private.identities;
create trigger foxy_unlink_lobby after update of device on foxy_private.identities
 for each row execute function foxy_private.forget_lobby();

-- Only a confirmed non-anonymous Hub user can issue a code and approve a device.
create or replace function foxy_private.hub_device(op text, expected uuid)
returns jsonb language plpgsql security definer set search_path='' as $$
declare
  me uuid := auth.uid();
  i foxy_private.identities;
  p foxy_private.pairings;
  issued text;
  stamp timestamptz := clock_timestamp();
begin
  if not foxy_private.session_live(me,nullif(auth.jwt()->>'session_id','')::uuid,false)
    then raise exception 'confirmed_account_required'; end if;
  if op is null or op not in ('status','issue','approve','cancel','unlink') then raise exception 'invalid_action'; end if;
  insert into foxy_private.identities(account) values(me) on conflict do nothing;
  select * into strict i from foxy_private.identities where account=me for update;
  stamp:=clock_timestamp();
  delete from foxy_private.pairings where account=me and (expires<=stamp
    or (device is not null and not foxy_private.session_live(device,device_session,true)));
  select * into p from foxy_private.pairings where account=me for update;
  if op='issue' then
    if i.device is not null or p.account is not null then raise exception 'busy'; end if;
    if i.last_code > stamp-interval '10 seconds' then raise exception 'rate_limit'; end if;
    issued:=upper(left(replace(gen_random_uuid()::text,'-',''),20));
    insert into foxy_private.pairings(account,code,expires) values(me,issued,stamp+interval '5 minutes') returning * into p;
    update foxy_private.identities set last_code=stamp where account=me;
  elsif op in ('approve','cancel') then
    if expected is null or p.request_id is distinct from expected or p.expires<=clock_timestamp()
       then raise exception 'stale_request'; end if;
    if op='approve' then
      if not foxy_private.session_live(p.device,p.device_session,true) or i.device is not null or not exists(
        select from public.foxy_players where owner=p.device and tag=p.label)
        then raise exception 'stale_request'; end if;
      update foxy_private.identities set device=p.device,device_session=p.device_session,
        profile=p.profile,binding=gen_random_uuid()
        where account=me returning * into i;
    end if;
    delete from foxy_private.pairings where account=me;
    p:=null;
  elsif op='unlink' then
    if expected is null or i.device is null or i.binding is distinct from expected
      then raise exception 'stale_request'; end if;
    update foxy_private.identities set device=null,device_session=null,profile=null,binding=null where account=me returning * into i;
  end if;
  return jsonb_build_object('id',i.foxy_id,'code',issued,
    'device',(select jsonb_build_object('ref',i.binding,'tag',tag) from public.foxy_players where owner=i.device),
    'pending',case when p.account is not null then jsonb_build_object('id',p.request_id,'tag',p.label,'expires',p.expires) end);
end $$;

create or replace function foxy_private.lobby(op text, profile_ref uuid, room_ref uuid, target_ref uuid, pair_code text)
returns jsonb language plpgsql security definer set search_path='' as $$
declare
  device_id uuid := auth.uid();
  sid uuid := nullif(auth.jwt()->>'session_id','')::uuid;
  mine foxy_private.identities;
  other_device uuid;
  r foxy_private.lobbies;
  stamp timestamptz;
  contacts jsonb;
  tag_name text;
begin
  if op is null or op not in ('status','pair','create','close','invite','accept','decline','leave','revoke','unlink')
     or profile_ref is null or not foxy_private.session_live(device_id,sid,true)
    then raise exception 'invalid_device'; end if;

  -- Lock the endpoints in the same order as foxy_sync. Recheck the mapping under the locks.
  if op='invite' then
    select device into other_device from foxy_private.identities where foxy_id=target_ref;
    if other_device is null or other_device=device_id then raise exception 'not_available'; end if;
  end if;
  perform pg_advisory_xact_lock(hashtextextended(least(device_id,other_device)::text,0));
  if other_device is not null then
    perform pg_advisory_xact_lock(hashtextextended(greatest(device_id,other_device)::text,0));
  end if;
  stamp:=clock_timestamp();
  select tag into tag_name from public.foxy_players where owner=device_id;
  if tag_name is null then raise exception 'sync_first'; end if;
  select * into mine from foxy_private.identities where device=device_id for update;
  if mine.foxy_id is null then
    delete from foxy_private.pairings where device=device_id and (expires<=stamp
      or not foxy_private.session_live(device,device_session,true));
    if op='pair' then
      if exists(select from foxy_private.pairings where device=device_id) then raise exception 'busy'; end if;
      if pair_code is null or pair_code !~ '^[A-F0-9]{20}$' then raise exception 'bad_code'; end if;
      update foxy_private.pairings set device=device_id,device_session=sid,profile=profile_ref,label=tag_name,code=null,request_id=gen_random_uuid()
        where device is null and code=pair_code and expires>clock_timestamp();
      if not found then raise exception 'bad_code'; end if;
    elsif op<>'status' then raise exception 'not_linked'; end if;
    return coalesce((select case when profile=profile_ref then
        jsonb_build_object('state','waiting','check',upper(left(request_id::text,8)))
      else jsonb_build_object('state','other_profile') end
      from foxy_private.pairings where device=device_id and device_session=sid), jsonb_build_object('state','unlinked'));
  end if;
  if mine.device_session is distinct from sid or not foxy_private.signed_in(mine) then
    if op<>'status' then raise exception 'invalid_device'; end if;
    return jsonb_build_object('state','relink');
  end if;
  if mine.profile is distinct from profile_ref then
    if op<>'status' then raise exception 'wrong_profile'; end if;
    return jsonb_build_object('state','other_profile');
  end if;
  if op='unlink' then
    if target_ref is null or mine.binding is distinct from target_ref then raise exception 'stale_request'; end if;
    update foxy_private.identities set device=null,device_session=null,profile=null,binding=null where account=mine.account;
    return jsonb_build_object('state','unlinked');
  end if;
  if op='pair' then raise exception 'busy'; end if;

  -- Finite leases. A late poll cannot reopen an expired room or renew an expired invitation.
  delete from foxy_private.lobbies l where mine.foxy_id in (l.host,l.guest)
    and exists(select from foxy_private.identities p where p.foxy_id in (l.host,l.guest)
      and not foxy_private.signed_in(p));
  delete from foxy_private.lobbies where (mine.foxy_id in (host,guest) or (op='invite' and target_ref in (host,guest)))
    and (expires<=stamp or host_until<=stamp);
  update foxy_private.lobbies set guest=null,accepted=false,invite_id=null,guest_until=null
    where (mine.foxy_id in (host,guest) or (op='invite' and target_ref in (host,guest))) and guest_until<=stamp;
  select * into r from foxy_private.lobbies where mine.foxy_id in (host,guest) for update;
  if op='create' then
    if r.room_id is not null then raise exception 'busy'; end if;
    insert into foxy_private.lobbies(host,expires,host_until)
      values(mine.foxy_id,stamp+interval '1 hour',stamp+interval '90 seconds') returning * into r;
  elsif op<>'status' then
    if room_ref is null or r.room_id is distinct from room_ref then raise exception 'stale_request'; end if;
    if op in ('close','invite','revoke') and r.host<>mine.foxy_id then raise exception 'not_host'; end if;
    if op='close' then
      delete from foxy_private.lobbies where room_id=room_ref;
    elsif op='invite' then
      if r.guest is not null or exists(select from foxy_private.lobbies where target_ref in (host,guest))
        then raise exception 'busy'; end if;
      if mine.last_invite>stamp-interval '10 seconds' then raise exception 'rate_limit'; end if;
      if not exists(select from foxy_private.identities d join public.foxy_links l on
          (l.sender,l.recipient) in ((device_id,d.device),(d.device,device_id))
          where d.device=other_device and d.foxy_id=target_ref and l.accepted
            and foxy_private.signed_in(d) for share of d,l)
        then raise exception 'not_available'; end if;
      update foxy_private.identities set last_invite=stamp where account=mine.account;
      update foxy_private.lobbies set guest=target_ref,invite_id=gen_random_uuid(),guest_until=stamp+interval '60 seconds'
        where room_id=room_ref;
    else
      if target_ref is null or r.invite_id is distinct from target_ref
        or (op<>'revoke' and r.guest is distinct from mine.foxy_id)
        or (op in ('accept','decline') and r.accepted) or (op='leave' and not r.accepted)
        then raise exception 'stale_request'; end if;
      if op='accept' then
        if r.guest_until<=clock_timestamp() or r.host_until<=clock_timestamp() or r.expires<=clock_timestamp()
          or not exists(select from foxy_private.identities h join public.foxy_links l on
             (l.sender,l.recipient) in ((device_id,h.device),(h.device,device_id))
             where h.foxy_id=r.host and l.accepted and foxy_private.signed_in(h))
          then raise exception 'stale_request'; end if;
        update foxy_private.lobbies set accepted=true,guest_until=stamp+interval '90 seconds' where room_id=room_ref;
      else
        update foxy_private.lobbies set guest=null,accepted=false,invite_id=null,guest_until=null where room_id=room_ref;
      end if;
    end if;
  end if;
  update foxy_private.lobbies set host_until=stamp+interval '90 seconds'
    where host=mine.foxy_id and host_until<stamp+interval '60 seconds';
  update foxy_private.lobbies set guest_until=stamp+interval '90 seconds'
    where guest=mine.foxy_id and accepted and guest_until<stamp+interval '60 seconds';
  select * into r from foxy_private.lobbies where mine.foxy_id in (host,guest);
  select coalesce(jsonb_agg(jsonb_build_object('id',i.foxy_id,'tag',p.tag) order by p.tag),'[]'::jsonb)
    into contacts from public.foxy_links l join public.foxy_players p
      on p.owner=case when l.sender=device_id then l.recipient else l.sender end
    join foxy_private.identities i on i.device=p.owner
    where l.accepted and device_id in (l.sender,l.recipient) and foxy_private.signed_in(i);
  return jsonb_build_object('state','linked','authenticated',true,'id',mine.foxy_id,'binding',mine.binding,'contacts',contacts,
    'room',case when r.room_id is not null then jsonb_build_object(
      'id',r.room_id,'host',r.host,'guest',r.guest,'accepted',r.accepted,'invitation',r.invite_id,
      'expires',r.expires,'invite_until',case when not r.accepted then r.guest_until end) end);
end $$;

revoke all on function foxy_private.hub_device(text,uuid), foxy_private.lobby(text,uuid,uuid,uuid,text) from public,anon;
grant execute on function foxy_private.hub_device(text,uuid), foxy_private.lobby(text,uuid,uuid,uuid,text) to authenticated;
create or replace function public.foxy_hub_device(op text, expected uuid default null)
returns jsonb language sql security invoker set search_path=''
return foxy_private.hub_device(op,expected);
create or replace function public.foxy_lobby(op text,profile_ref uuid,room_ref uuid default null,target_ref uuid default null,pair_code text default null)
returns jsonb language sql security invoker set search_path=''
return foxy_private.lobby(op,profile_ref,room_ref,target_ref,pair_code);
revoke all on function public.foxy_hub_device(text,uuid), public.foxy_lobby(text,uuid,uuid,uuid,text) from public,anon;
grant execute on function public.foxy_hub_device(text,uuid), public.foxy_lobby(text,uuid,uuid,uuid,text) to authenticated;
commit;
