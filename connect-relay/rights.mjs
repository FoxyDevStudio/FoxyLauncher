// Trusted account service only. No OAuth, local token discovery, or credential IPC.
// Foxy ID, device binding and profile are the whole entitlement for the game scope.
// Offline profiles need no Microsoft session or purchase lookup.
import { sign } from "node:crypto";

const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
export const validId = value => typeof value === "string" && uuid.test(value) &&
  value !== "00000000-0000-0000-0000-000000000000";

// Resolve the game UUID (offline UUID for an offline profile) from the trusted
// account service. Identity comes from Foxy ID, binding and profile only.
export function rightsVerifier(sessionFor) {
  return async member=>{
    if (!sessionFor || ![member.foxy_id,member.binding,member.profile].every(validId))return null;
    try {
      const account=await sessionFor(member.foxy_id,member.binding,member.profile);
      if (!account || account.foxy_id!==member.foxy_id || account.binding!==member.binding ||
          account.profile!==member.profile || !validId(account.minecraft_id)) return null;
      return account.minecraft_id;
    } catch {
      return null;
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
