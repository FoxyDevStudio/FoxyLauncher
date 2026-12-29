-- Run once in Supabase SQL Editor. Enable Auth > Anonymous Sign-Ins.
create table public.foxy_players (
 owner uuid primary key references auth.users on delete cascade,
 friend_id uuid unique not null,
 tag text not null check (tag ~ '^[A-Za-z0-9_]{3,16}#[0-9]{4}$'),
 game jsonb, seen timestamptz not null default now(), last_request timestamptz
);
create unique index foxy_tag on public.foxy_players(lower(tag));
create table public.foxy_links (
 sender uuid references public.foxy_players on delete cascade,
 recipient uuid references public.foxy_players on delete cascade,
 accepted boolean not null default false,
 check(sender <> recipient), primary key(sender,recipient)
);
create index foxy_incoming on public.foxy_links(recipient);
create unique index foxy_pair on public.foxy_links(least(sender,recipient),greatest(sender,recipient));
create table public.foxy_invites (
 sender uuid references public.foxy_players on delete cascade,
 recipient uuid references public.foxy_players on delete cascade,
 sent timestamptz not null, address text not null, primary key(sender,recipient)
);
create index foxy_invites_recipient on public.foxy_invites(recipient);
create table public.foxy_signal (recipient uuid primary key references auth.users on delete cascade, changed timestamptz);
alter table public.foxy_players enable row level security;
alter table public.foxy_links enable row level security;
alter table public.foxy_invites enable row level security;
alter table public.foxy_signal enable row level security;
revoke all on public.foxy_players, public.foxy_links, public.foxy_invites, public.foxy_signal from public, anon, authenticated;
grant select on public.foxy_signal to authenticated;
create policy own_signal on public.foxy_signal for select to authenticated using (recipient = (select auth.uid()));
alter publication supabase_realtime add table public.foxy_signal;

-- Keep this schema out of the Data API. Clients have no schema lookup rights.
create schema if not exists foxy_private;
revoke all on schema foxy_private from public, anon, authenticated;

create or replace function foxy_private.foxy_sync(fid uuid, code text, playing jsonb, action text, target text)
returns jsonb language plpgsql security definer set search_path = '' as $$
declare
 me uuid := auth.uid();
 peer uuid;
 stamp timestamptz := now();
 canonical uuid;
 conflict_name text;
 notify_all boolean;
begin
 playing := nullif(playing, 'null'::jsonb);
 if me is null or fid is null or code is null or code !~ '^[A-Za-z0-9_]{3,16}#[0-9]{4}$'
    or action is null or action not in ('sync','request','accept','reject','cancel','remove')
    or (action='request' and (target is null or target !~ '^[A-Za-z0-9_]{3,16}#[0-9]{4}$'))
    or (playing is not null and (jsonb_typeof(playing) <> 'object' or octet_length(playing::text) > 2048 or exists (
        select from unnest(array['version','loader','build','pack','instance','address']) k
        where jsonb_typeof(playing->k) is distinct from 'string'
    ))) then raise exception 'invalid'; end if;

 -- Allowlisted keys only. In particular never relay a visited server's address.
 if playing is not null then
    playing := jsonb_build_object('version',playing->>'version','loader',playing->>'loader',
      'build',playing->>'build','pack',playing->>'pack','instance',playing->>'instance',
      'address','');
 end if;
 if action <> 'sync' then
   if action='request' then
     select owner into peer from public.foxy_players where lower(tag)=lower(target);
   else
     select owner into peer from public.foxy_players where friend_id=target::uuid;
   end if;
   if peer is null or peer=me then raise exception 'unknown player'; end if;
 end if;
 -- Serialize all links sharing either endpoint, including different senders.
 perform pg_advisory_xact_lock(hashtextextended(least(me,peer)::text,0));
 if peer is not null then
   perform pg_advisory_xact_lock(hashtextextended(greatest(me,peer)::text,0));
   if not exists (select from public.foxy_players where owner=peer and
       (case when action='request' then lower(tag)=lower(target) else friend_id=target::uuid end))
   then raise exception 'unknown player'; end if;
 end if;
 select p.tag <> code or p.game is distinct from playing or p.seen < stamp - interval '75 seconds'
 into notify_all from public.foxy_players p where p.owner=me;
 begin
   insert into public.foxy_players(owner,friend_id,tag,game) values(me,gen_random_uuid(),code,playing)
   on conflict(owner) do update set tag=excluded.tag, game=excluded.game, seen=stamp
   returning friend_id into canonical;
 exception when unique_violation then
   get stacked diagnostics conflict_name = constraint_name;
   if conflict_name = 'foxy_tag' then raise sqlstate 'PT409' using message='tag_taken'; end if;
   raise;
 end;

 if action <> 'sync' then
   if action='request' then
     if exists (select from public.foxy_players p
         where p.owner=me and p.last_request > stamp - interval '10 seconds')
       or (select count(*) from public.foxy_links l where me in (l.sender,l.recipient)) >= 100
       or (select count(*) from public.foxy_links l where peer in (l.sender,l.recipient)) >= 100
        or (select count(*) from public.foxy_links l
            where l.sender=me and not l.accepted) >= 20
        or (select count(*) from public.foxy_links l
            where l.recipient=peer and not l.accepted) >= 20 then
       raise exception 'request limit reached';
     end if;
     insert into public.foxy_links(sender,recipient) values(me,peer);
     update public.foxy_players p set last_request=stamp where p.owner=me;
   elsif action='accept' then
     if (select count(*) from public.foxy_links l where l.accepted and me in (l.sender,l.recipient)) >= 100
        or (select count(*) from public.foxy_links l where l.accepted and peer in (l.sender,l.recipient)) >= 100
     then raise exception 'friend limit reached'; end if;
     update public.foxy_links l set accepted=true where l.sender=peer and l.recipient=me and not l.accepted;
     if not found then raise exception 'missing request'; end if;
   elsif action='reject' then
     delete from public.foxy_links l where l.sender=peer and l.recipient=me and not l.accepted;
     if not found then raise exception 'missing request'; end if;
   elsif action='cancel' then
     delete from public.foxy_links l where l.sender=me and l.recipient=peer and not l.accepted;
     if not found then raise exception 'missing outgoing request'; end if;
   elsif action='remove' then
     delete from public.foxy_links l where l.accepted and (l.sender,l.recipient) in ((me,peer),(peer,me));
     if not found then raise exception 'friend not found'; end if;
     delete from public.foxy_invites i where (i.sender,i.recipient) in ((me,peer),(peer,me));
   else raise exception 'invalid action';
   end if;
 end if;
 insert into public.foxy_signal
 select id,stamp from (
   select peer as id where peer is not null
   union select case when l.sender=me then l.recipient else l.sender end
   from public.foxy_links l where notify_all and l.accepted and me in (l.sender,l.recipient)
 ) recipients order by id on conflict(recipient) do update set changed=excluded.changed;

 return jsonb_build_object('friend_id',canonical,'people',coalesce((select jsonb_agg(jsonb_build_object(
   'tag',p.tag,'friend_id',p.friend_id,
   'relation',case when l.accepted then 'friend' when l.sender=me then 'out' else 'in' end,
   'status',case when not l.accepted or p.seen < stamp - interval '75 seconds' then 'offline'
                 when p.game is null then 'online' else 'in_game' end,
   'game',case when l.accepted and p.seen >= stamp - interval '75 seconds' and p.game is not null then
     jsonb_build_object('version',p.game->>'version','loader',p.game->>'loader',
       'build',p.game->>'build','pack',p.game->>'pack','instance',p.game->>'instance',
       'address','') end, 'invite',null
 ) order by p.tag) from public.foxy_links l
 join public.foxy_players p on p.owner=case when l.sender=me then l.recipient else l.sender end
 where me in (l.sender,l.recipient)), '[]'::jsonb));
end $$;
revoke all on function foxy_private.foxy_sync(uuid,text,jsonb,text,text) from public,anon;
grant execute on function foxy_private.foxy_sync(uuid,text,jsonb,text,text) to authenticated;

-- SQL RETURN binds the private function at definition time, without granting USAGE.
create or replace function public.foxy_sync(fid uuid, code text, playing jsonb, action text, target text)
returns jsonb language sql security invoker set search_path = ''
return foxy_private.foxy_sync(fid, code, playing, action, target)->'people';
create or replace function public.foxy_sync_v2(fid uuid, code text, playing jsonb, action text, target text)
returns jsonb language sql security invoker set search_path = ''
return foxy_private.foxy_sync(fid, code, playing, action, target);
revoke all on function public.foxy_sync_v2(uuid,text,jsonb,text,text) from public,anon;
grant execute on function public.foxy_sync_v2(uuid,text,jsonb,text,text) to authenticated;
revoke all on function public.foxy_sync(uuid,text,jsonb,text,text) from public,anon;
grant execute on function public.foxy_sync(uuid,text,jsonb,text,text) to authenticated;
