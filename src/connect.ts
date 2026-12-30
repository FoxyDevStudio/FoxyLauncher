import { invoke } from "@tauri-apps/api/core";

type Room = {
  id: string; host: string; guest: string|null; invitation: string|null;
  accepted: boolean; expires: string; invite_until: string|null;
};
type Linked = { state:"linked"; authenticated:boolean; id:string; binding:string; contacts:{id:string;tag:string}[]; room:Room|null };
type Lobby = { state:"unlinked"|"other_profile"|"relink" } | {state:"waiting";check:string} | Linked;
type UI = { t:(ru:string,en:string)=>string; escape:(s:string)=>string; name:()=>string; launch:(target:string)=>Promise<void> };

let ui:UI;
let current:Lobby|undefined;
let opened=false, pending=false, revision=0;
let error="", draft="";
let timer:number|undefined;

const root=()=>document.getElementById("foxy-connect");
const t=(ru:string,en:string)=>ui.t(ru,en);
const esc=(text:string)=>ui.escape(text);
const button=(op:string,label:string,target="")=>
  `<button data-connect="${op}" data-target="${esc(target)}" ${pending?"disabled":""}>${esc(label)}</button>`;
const time=(value:string)=>esc(new Date(value).toLocaleTimeString([], {hour:"2-digit",minute:"2-digit",second:"2-digit"}));

function roomContent({id,contacts,room,authenticated}:Linked){
  if(!room) return `<div class="peer">${button("create",t("Создать приватную сессию","Create private session"))}</div>`;
  const hosting=room.host===id;
  const partner=contacts.find(c=>c.id===(hosting?room.guest:room.host));
  const until=room.invite_until || room.expires;
  const info=`<small>${room.invite_until?t("Приглашение до","Invitation expires"):t("Сессия до","Session expires")} ${time(until)}</small>`;
  if(hosting){
    const guest=room.guest && room.invitation
      ? `<div class="peer"><strong>${esc(partner?.tag??room.guest)} · ${room.accepted?t("В сессии","In session"):t("Ожидаем ответ","Invited")}</strong>
          ${button("revoke",room.accepted?t("Исключить","Remove guest"):t("Отозвать","Revoke"),room.invitation)}</div>`
      : contacts.map(c=>`<div class="peer"><div><strong>${esc(c.tag)}</strong><small>Foxy ID · ${esc(c.id)}</small></div>${button("invite",t("Пригласить","Invite"),c.id)}</div>`).join("")
        || `<small>${t("Пока нет друзей с привязанным Foxy ID.","No friends with a linked Foxy ID yet.")}</small>`;
    return `<div class="peer"><strong>${t("Вы организатор","You are hosting")}</strong>${button("close",t("Закрыть сессию","Close session"))}</div>${guest}${info}`;
  }
  if(!room.invitation || room.guest!==id) return "";
  if(!partner) return `<div class="peer"><small>${t("Организатор недоступен","Host unavailable")}</small>
    ${room.accepted?button("leave",t("Выйти","Leave"),room.invitation)
      :button("decline",t("Отклонить","Decline"),room.invitation)}</div>`;
  return `<div class="peer"><strong>${esc(partner.tag)} · ${room.accepted?t("Вы в сессии","In session"):t("Приглашает в сессию","Invites you")}</strong>
    ${room.accepted?button("leave",t("Выйти","Leave"),room.invitation)
      :button("accept",authenticated?t("Войти по Foxy ID","Join with Foxy ID"):t("Принять","Accept"),room.invitation)+button("decline",t("Отклонить","Decline"),room.invitation)}</div><small>Foxy ID · ${esc(partner.id)}</small>${info}`;
}

function content(){
  if(!current) return "";
  if(current.state==="linked"){
    const login=current.authenticated?t("Вход через Foxy ID","Signed in with Foxy ID"):"Foxy ID";
    const {room,id,contacts}=current;
    const partner=room?.host===id?room.guest:room?.host;
    return `<div class="peer"><small>${login} · ${esc(current.id)}</small>${button("unlink",t("Отвязать","Unlink"),current.binding)}</div>
      ${roomContent(current)}
      ${current.authenticated && room?.accepted && room.invitation && contacts.some(c=>c.id===partner)
        ? `<div class="peer">${button("play",room.host===id?t("Запустить мир на моём ПК","Host world on my PC"):t("Войти в мир друга","Join friend's world"))}</div>
            <small>${t("Выберите одинаковую сборку 1.21.1 (Vanilla, Fabric или NeoForge). Мир хранится у организатора. При повторном входе нужно новое приглашение.","Select the same 1.21.1 pack (Vanilla, Fabric or NeoForge). The host keeps the save. Reconnecting requires a new invite.")}</small>
            <details><summary>${t("Выделенный сервер","Dedicated server")}</summary>${button("dedicated",t("Войти с сертификатом","Join with certificate"))}</details>`
        : `<small>${t("Приватное лобби для двух друзей. Оставьте раздел открытым до запуска игры.",
            "Private lobby for two friends. Keep this panel open until launch.")}</small>`}`;
  }
  if(current.state==="relink")return `<small>${t("Сессия устройства изменилась. В Hub откройте Foxy ID, отвяжите устройство и подтвердите новую привязку.",
    "Device session changed. Open Foxy ID in the Hub, unlink this device, then approve a new link.")}</small>`;
  if(current.state==="other_profile") return `<small>${t("К Foxy ID привязан другой профиль. Выберите его или отвяжите устройство через Hub.",
    "Another profile is linked. Switch to it or unlink this device in the Hub.")}</small>`;
  if(current.state==="waiting") return `<strong>${esc(current.check)}</strong>
    <small>${t("Сверьте эти 8 символов и код друга в Hub. Подтвердите привязку только при совпадении.",
      "Check these 8 characters and your friend tag in the Hub. Only approve if both match.")}</small>`;
  return `<small>${t("Откройте foxy-web-alpha.vercel.app → Аккаунт → Foxy ID и получите одноразовый код для этого профиля.",
    "Open foxy-web-alpha.vercel.app → Account → Foxy ID and get a single-use code for this profile.")}</small>
    <div class="peer"><input id="foxy-pair" autocomplete="off" spellcheck="false" maxlength="32"
      aria-label="${t("Код привязки","Pairing code")}" placeholder="XXXX-XXXX-XXXX-XXXX-XXXX" value="${esc(draft)}" ${pending?"disabled":""}>
      ${button("pair",t("Привязать","Link device"))}</div>`;
}

function message(code:string){
  switch(code){
    case "not_configured": return t("Foxy Connect пока не подключён к серверу.","Foxy Connect is not configured on this server.");
    case "sync_first": return t("Дождитесь синхронизации друзей.","Wait for friends to sync.");
    case "invalid_device": return t("Сессия Foxy ID недоступна. Проверьте привязку в Hub.","Foxy ID session unavailable. Check the device in the Hub.");
    case "bad_code": return t("Код неверный или истёк. Проверьте его в Hub.","Invalid or expired code. Check the Hub.");
    case "busy": return t("Участник уже занят. Обновите список.","Participant already busy. Refresh the list.");
    case "rate_limit": return t("Подождите 10 секунд перед новым приглашением.","Wait 10 seconds before inviting again.");
    case "stale_request": case "not_available": case "not_host": case "not_linked": case "wrong_profile":
      return t("Данные изменились. Обновите статус.","State changed. Refresh the status.");
    default: return t("Нет связи с Foxy Connect.","Foxy Connect is unavailable.");
  }
}

function panel(){
  const title=`<div class="peer"><strong>Foxy Connect · ${esc(ui.name())}</strong>${button("toggle",opened?t("Свернуть","Collapse"):"Foxy ID")}</div>`;
  if(!opened) return title;
  const status=error?message(error):pending?t("Проверяем…","Checking…"):"";
  return title+content()+`<div class="peer"><small role="status">${status}</small>${button("status",t("Обновить","Refresh"))}</div>`;
}

function redraw(){
  const node=root();
  if(node) node.innerHTML=panel();
}

function schedule(delay:number){
  window.clearTimeout(timer);
  if(!opened || pending || document.hidden || current?.state==="unlinked")return;
  if(error && !["unavailable","sync_first"].includes(error))return;
  timer=window.setTimeout(()=>{if(root())void send("status","",true)},delay);
}

async function send(op:string,target="",poll=false){
  if(pending || !opened) return;
  // A user action takes precedence over an in-flight status poll.
  const turn=++revision;
  const request:Record<string,string>={op};
  if(op==="pair"){ request.code=draft; draft=""; }
  if(target)request.target=target;
  if(current?.state==="linked" && current.room && !["status","unlink"].includes(op)) request.room=current.room.id;
  pending=!poll;
  if(!poll){ error=""; redraw(); }
  try {
    const next=await invoke<Lobby>("foxy_connect",{request});
    if(turn!==revision)return;
    const changed=JSON.stringify(current)!==JSON.stringify(next) || error;
    current=next;
    error="";
    pending=false;
    if(!poll || changed)redraw();
  } catch(e){
    if(turn!==revision)return;
    error=String(e);
    current=error==="bad_code"?{state:"unlinked"}:undefined;
    pending=false;
    redraw();
  } finally {
    if(turn===revision)schedule(10000);
  }
}

export function resetConnect(){
  revision++;
  opened=pending=false;
  draft=error="";
  current=undefined;
  window.clearTimeout(timer);
  redraw();
}

export function connectPanel(){
  if(opened && !root())schedule(0);
  return `<section id="foxy-connect">${panel()}</section>`;
}

export function initConnect(callbacks:UI){
  ui=callbacks;
  document.addEventListener("input",e=>{
    if(e.target instanceof HTMLInputElement && e.target.id==="foxy-pair")draft=e.target.value;
  });
  document.addEventListener("visibilitychange",()=>schedule(0));
  document.addEventListener("click",e=>{
    const b=(e.target as Element).closest<HTMLButtonElement>("#foxy-connect button[data-connect]");
    if(!b || b.disabled)return;
    const op=b.dataset.connect!;
    if(op==="play" || op==="dedicated"){
      if(current?.state!=="linked" || !current.authenticated)return;
      const room=current.room;
      if(!room?.accepted || !room.invitation)return;
      const host=room.host===current.id;
      if(op==="play" && !confirm(host
        ?t("Запустить сервер на этом ПК для приглашённого друга и принять Minecraft EULA (https://aka.ms/MinecraftEULA)? Друг может видеть ваш IP. При необходимости используется ретранслятор iroh.","Start a server on this PC for your invited friend and accept the Minecraft EULA (https://aka.ms/MinecraftEULA)? Your friend may see your IP. An iroh relay may be used.")
        :t("Подключиться к ПК друга? Друг может видеть ваш IP. При необходимости используется ретранслятор iroh.","Connect to your friend's PC? They may see your IP. An iroh relay may be used.")))return;
      const mode=op==="dedicated"?"":host?"host:":"guest:";
      void ui.launch(`connect:${mode}${room.id}:${room.invitation}`);
      return;
    }
    if(op==="toggle"){
      if(opened){resetConnect();return;}
      opened=true;
      void send("status");
      return;
    }
    if(op==="unlink" && !confirm(t("Отвязать профиль и завершить сессию? Foxy ID останется в Hub.",
      "Unlink this profile and end your session? Foxy ID will remain in the Hub.")))return;
    void send(op,b.dataset.target);
  });
}
