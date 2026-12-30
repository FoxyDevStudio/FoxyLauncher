-- Apply after foxy-connect.sql. Only the two participants can exchange ephemeral
-- endpoint IDs. No game ports, arbitrary IP addresses or secrets are exchanged.
begin;
create table foxy_private.peer_routes (
  room uuid references foxy_private.lobbies(room_id) on delete cascade,
  participant uuid not null,
  node text not null,
  relay text not null,
  nickname text not null,
  loader text not null,
  primary key (room,participant)
);
alter table foxy_private.peer_routes enable row level security;
revoke all on foxy_private.peer_routes from public, anon, authenticated;

create function foxy_private.reset_peer_routes()
returns trigger language plpgsql security definer set search_path='' as $$
begin
  delete from foxy_private.peer_routes where room=old.room_id;
  return new;
end $$;
revoke all on function foxy_private.reset_peer_routes() from public, anon, authenticated;
create trigger reset_peer_routes after update of invite_id on foxy_private.lobbies
 for each row when (new.invite_id is distinct from old.invite_id)
 execute function foxy_private.reset_peer_routes();

create function foxy_private.peer_route(room_ref uuid, invitation_ref uuid, profile_ref uuid,
  node_id text, via text, player_name text, game_loader text)
returns jsonb language plpgsql security definer set search_path='' as $$
declare
  mine foxy_private.identities;
  r foxy_private.lobbies;
  other_id uuid;
  peer foxy_private.peer_routes;
begin
  if node_id is null or node_id !~ '^[0-9a-f]{64}$'
    or via is null or length(via)>180 or via !~ '^https://[a-z0-9.-]+/?$'
    or player_name is null or player_name !~ '^[a-zA-Z0-9_]{3,16}$'
    or game_loader is null or game_loader not in ('vanilla','fabric','neoforge')
    then raise exception 'invalid_route'; end if;
  select * into mine from foxy_private.identities i where i.device=auth.uid()
    and i.device_session=nullif(auth.jwt()->>'session_id','')::uuid
    and i.profile=profile_ref for share;
  if not found or not foxy_private.signed_in(mine) or not exists(
    select from public.foxy_players where owner=mine.device and split_part(tag,'#',1)=player_name)
    then raise exception 'invalid_device'; end if;
  select * into r from foxy_private.lobbies where room_id=room_ref and invite_id=invitation_ref
    and accepted and mine.foxy_id in (host,guest) for update;
  if not found or least(r.expires,r.host_until,r.guest_until)<=clock_timestamp()
    then raise exception 'stale_request'; end if;
  other_id:=case when mine.foxy_id=r.host then r.guest else r.host end;
  if not exists(select from foxy_private.identities i join public.foxy_links l on
    (l.sender,l.recipient) in ((mine.device,i.device),(i.device,mine.device))
    where i.foxy_id=other_id and l.accepted and foxy_private.signed_in(i))
    then raise exception 'not_available'; end if;
  insert into foxy_private.peer_routes values(room_ref,mine.foxy_id,node_id,via,player_name,game_loader)
    on conflict do nothing;
  if not exists(select from foxy_private.peer_routes where room=room_ref and participant=mine.foxy_id
    and node=node_id and relay=via and nickname=player_name and loader=game_loader)
    then raise exception 'new_invite_required'; end if;
  select * into peer from foxy_private.peer_routes where room=room_ref and participant=other_id;
  if not found then return '{}'::jsonb; end if;
  return jsonb_build_object('node',peer.node,'relay',peer.relay,'nickname',peer.nickname,
    'loader',peer.loader,'id',other_id,'host',mine.foxy_id=r.host);
end $$;
revoke all on function foxy_private.peer_route(uuid,uuid,uuid,text,text,text,text) from public,anon;
grant execute on function foxy_private.peer_route(uuid,uuid,uuid,text,text,text,text) to authenticated;
create function public.foxy_peer_route(room_ref uuid, invitation_ref uuid, profile_ref uuid,
  node_id text, via text, player_name text, game_loader text)
returns jsonb language sql security invoker set search_path=''
return foxy_private.peer_route(room_ref,invitation_ref,profile_ref,node_id,via,player_name,game_loader);
revoke all on function public.foxy_peer_route(uuid,uuid,uuid,text,text,text,text) from public,anon;
grant execute on function public.foxy_peer_route(uuid,uuid,uuid,text,text,text,text) to authenticated;
notify pgrst, 'reload schema';
commit;
