-- Apply after foxy-connect.sql. Only the trusted admission service may read this.
-- The sole client RPC binds the calling device's own certificate to an invitation.
begin;
alter table foxy_private.lobbies add column if not exists host_pin text;
alter table foxy_private.lobbies add column if not exists guest_pin text;
create or replace function foxy_private.clear_relay_logins()
returns trigger language plpgsql set search_path='' as $$
begin
  new.host_pin:=null;
  new.guest_pin:=null;
  return new;
end $$;
revoke all on function foxy_private.clear_relay_logins() from public,anon,authenticated;
drop trigger if exists foxy_clear_relay_logins on foxy_private.lobbies;
create trigger foxy_clear_relay_logins before update of invite_id on foxy_private.lobbies
 for each row when (new.invite_id is distinct from old.invite_id)
 execute function foxy_private.clear_relay_logins();

create or replace function foxy_private.connect_login(room_ref uuid, invitation_ref uuid, profile_ref uuid, fingerprint text)
returns boolean language plpgsql security definer set search_path='' as $$
declare
  mine foxy_private.identities;
  r foxy_private.lobbies;
  sid uuid:=nullif(auth.jwt()->>'session_id','')::uuid;
begin
  if sid is null or fingerprint is null or length(fingerprint)<>95
     or fingerprint !~ '^([0-9A-F]{2}:){31}[0-9A-F]{2}$' then return false; end if;
  select * into mine from foxy_private.identities i
    where i.device=auth.uid() and i.device_session=sid and i.profile=profile_ref for share;
  if not found or not foxy_private.signed_in(mine) then return false; end if;
  select * into r from foxy_private.lobbies l
    where l.room_id=room_ref and l.invite_id=invitation_ref and l.accepted
      and mine.foxy_id in (l.host,l.guest) for update;
  if not found or least(r.expires,r.host_until,r.guest_until)<=clock_timestamp()
    or not exists(select from foxy_private.identities p join public.foxy_links l on
      (l.sender,l.recipient) in ((mine.device,p.device),(p.device,mine.device))
      where p.foxy_id in (r.host,r.guest) and p.foxy_id<>mine.foxy_id
        and foxy_private.signed_in(p) and l.accepted) then return false; end if;

  -- Retrying the same request is safe. A different certificate requires a fresh invitation.
  if mine.foxy_id=r.host then
    if r.host_pin is not null then return r.host_pin=fingerprint; end if;
    if r.guest_pin=fingerprint then return false; end if;
    update foxy_private.lobbies set host_pin=fingerprint where room_id=r.room_id;
  else
    if r.guest_pin is not null then return r.guest_pin=fingerprint; end if;
    if r.host_pin=fingerprint then return false; end if;
    update foxy_private.lobbies set guest_pin=fingerprint where room_id=r.room_id;
  end if;
  return true;
end $$;
revoke all on function foxy_private.connect_login(uuid,uuid,uuid,text) from public,anon;
grant execute on function foxy_private.connect_login(uuid,uuid,uuid,text) to authenticated;
create or replace function public.foxy_connect_login(room_ref uuid, invitation_ref uuid, profile_ref uuid, fingerprint text)
returns boolean language sql security invoker set search_path=''
return foxy_private.connect_login(room_ref,invitation_ref,profile_ref,fingerprint);
revoke all on function public.foxy_connect_login(uuid,uuid,uuid,text) from public,anon;
grant execute on function public.foxy_connect_login(uuid,uuid,uuid,text) to authenticated;

create or replace function foxy_private.relay_members(room_ref uuid, invitation_ref uuid)
returns table(slot text, foxy_id uuid, binding uuid, profile uuid, lease_ms integer)
language sql security definer stable set search_path=''
as $$
  select case when i.foxy_id = r.host then 'host' else 'guest' end,
         i.foxy_id, i.binding, i.profile,
         least(10000, floor(1000 * extract(epoch from
           least(r.expires,r.host_until,r.guest_until,hs.not_after,gs.not_after) - statement_timestamp())))::integer
  from foxy_private.lobbies r
  join foxy_private.identities h on h.foxy_id = r.host
  join foxy_private.identities g on g.foxy_id = r.guest
  join auth.sessions hs on hs.id=h.device_session
  join auth.sessions gs on gs.id=g.device_session
  join foxy_private.identities i on i.foxy_id in (r.host,r.guest)
  where r.room_id = room_ref and r.invite_id = invitation_ref and r.accepted
    and r.expires > statement_timestamp() and r.host_until > statement_timestamp()
    and r.guest_until > statement_timestamp()
    and foxy_private.signed_in(h) and foxy_private.signed_in(g)
    and r.host_pin is not null and r.guest_pin is not null and r.host_pin<>r.guest_pin
    and exists (select from public.foxy_links l
      where l.accepted and (l.sender,l.recipient) in ((h.device,g.device),(g.device,h.device)))
  order by i.foxy_id
$$;
revoke all on function foxy_private.relay_members(uuid,uuid) from public,anon,authenticated;
create or replace function foxy_private.authenticated_members(room_ref uuid, invitation_ref uuid)
returns table(slot text, foxy_id uuid, binding uuid, profile uuid, lease_ms integer, pin text)
language sql security definer stable set search_path='' as $$
  select m.*,case when m.slot='host' then r.host_pin else r.guest_pin end
  from foxy_private.relay_members(room_ref,invitation_ref) m
  join foxy_private.lobbies r on r.room_id=room_ref and r.invite_id=invitation_ref
$$;
revoke all on function foxy_private.authenticated_members(uuid,uuid) from public,anon,authenticated;
-- The authorization service alone may consume a specific accepted invitation.
-- One claim survives a relay restart. A fresh invitation in the same room
-- supersedes the previous claim. Closing the lobby also removes its claim.
create table if not exists foxy_private.relay_claims (
  room uuid primary key references foxy_private.lobbies(room_id) on delete cascade,
  invitation uuid not null
);
alter table foxy_private.relay_claims enable row level security;
revoke all on foxy_private.relay_claims from public,anon,authenticated;
create or replace function foxy_private.claim_relay(room_ref uuid, invitation_ref uuid)
returns boolean language plpgsql security definer set search_path=''
as $$
begin
  perform 1 from foxy_private.lobbies where room_id=room_ref
    and invite_id=invitation_ref and accepted for update;
  if not found or (select count(*) from foxy_private.relay_members(room_ref,invitation_ref))<>2
    then return false; end if;
  insert into foxy_private.relay_claims as c(room,invitation)
    values(room_ref, invitation_ref)
    on conflict (room) do update set invitation=excluded.invitation
    where c.invitation<>excluded.invitation;
  return found;
end $$;
revoke all on function foxy_private.claim_relay(uuid,uuid) from public,anon,authenticated;
commit;
