// Trusted account service only. No OAuth, local token discovery, or credential IPC.
// A provider must already hold an explicitly authorized Minecraft session for the
// exact Hub binding. Offline profile data alone cannot populate this interface.
import { sign } from "node:crypto";

const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
export const validId = value => typeof value === "string" && uuid.test(value) &&
  value !== "00000000-0000-0000-0000-000000000000";

async function read(path,token,signal) {
  const response=await fetch("https://api.minecraftservices.com/"+path,{
    headers:{Authorization:"Bearer "+token},redirect:"error",cache:"no-store",signal
  });
  if (response.status!==200 || !response.body) throw Error("no_evidence");
  const parts=[];
  let length=0;
  for await (const chunk of response.body) {
    length+=chunk.length;
    if (length>65536) throw Error("oversize");
    parts.push(chunk);
  }
  return JSON.parse(Buffer.concat(parts).toString("utf8"));
}

// Verify the session's profile and multiplayer permission. Only the UUID leaves this boundary.
export function rightsVerifier(sessionFor) {
  return async member=>{
    if (!sessionFor || ![member.foxy_id,member.binding,member.profile].every(validId))return null;
    const control=new AbortController();
    const timer=setTimeout(()=>control.abort(),3500);
    try {
      const account=await sessionFor(member.foxy_id,member.binding,member.profile,control.signal);
      if (!account || account.foxy_id!==member.foxy_id || account.binding!==member.binding ||
          account.profile!==member.profile || !validId(account.minecraft_id) ||
          !Number.isSafeInteger(account.expiresAt) || account.expiresAt<Date.now()+15000 ||
          typeof account.accessToken!=="string" || !account.accessToken || account.accessToken==="0") return null;
      const get=path=>read(path,account.accessToken,control.signal);
      const [profile,attributes]=await Promise.all([
        get("minecraft/profile"),get("player/attributes")
      ]);
      if (control.signal.aborted || account.expiresAt<Date.now()+10000 ||
          profile?.id!==account.minecraft_id.replaceAll("-","") ||
          attributes?.privileges?.multiplayerServer?.enabled!==true)return null;
      return account.minecraft_id;
    } catch {
      return null;
    } finally {
      clearTimeout(timer);
      control.abort();
    }
  };
}

// Sign just the current connection lease. No credentials, addresses or display
// names go to Fabric. The nonce comes from the server-side connection object.
export function signLease(key,session,slot,challenge,until) {
  const member=session[slot];
  if (key?.asymmetricKeyType!=="ed25519" || session.scope!=="game" ||
      !["host","guest"].includes(slot) || !member || !Number.isSafeInteger(until) ||
      until<=Date.now() || until>Date.now()+10000) throw Error("no_lease");
  const ids=[session.room,session.invitation,member.foxy_id,member.binding,member.profile,member.minecraft_id,challenge];
  if(!ids.every(validId))throw Error("bad_identity");
  const body=["foxy-connect/1.21.1",slot,...ids,until].join("\n");
  return {body,signature:sign(null,Buffer.from(body,"ascii"),key).toString("base64")};
}
