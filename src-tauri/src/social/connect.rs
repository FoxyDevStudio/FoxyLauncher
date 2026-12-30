pub(crate) mod peer;
mod transport;
use super::{public_project_key, valid_project, Social};
use crate::{profiles::active_profile_id, Store};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{State, Window};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Status {},
    Pair { code: String },
    Unlink { target: Uuid },
    Create {},
    Close { room: Uuid },
    Invite { room: Uuid, target: Uuid },
    Accept { room: Uuid, target: Uuid },
    Decline { room: Uuid, target: Uuid },
    Leave { room: Uuid, target: Uuid },
    Revoke { room: Uuid, target: Uuid },
}

impl Request {
    fn body(self, profile: Uuid) -> crate::Result<Value> {
        use Request::*;
        let mut pair_code = None;
        let (op, room, target) = match self {
            Status {} => ("status", None, None),
            Pair { code } => {
                if code.len() > 32 {
                    return Err("bad_code".into());
                }
                let code = code.replace([' ', '-'], "").to_ascii_uppercase();
                if code.len() != 20 || !code.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err("bad_code".into());
                }
                pair_code = Some(code);
                ("pair", None, None)
            }
            Unlink { target } => ("unlink", None, Some(target)),
            Create {} => ("create", None, None),
            Close { room } => ("close", Some(room), None),
            Invite { room, target } => ("invite", Some(room), Some(target)),
            Accept { room, target } => ("accept", Some(room), Some(target)),
            Decline { room, target } => ("decline", Some(room), Some(target)),
            Leave { room, target } => ("leave", Some(room), Some(target)),
            Revoke { room, target } => ("revoke", Some(room), Some(target)),
        };
        Ok(json!({"op":op, "profile_ref":profile, "room_ref":room,
                  "target_ref":target,"pair_code":pair_code}))
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Contact {
    id: Uuid,
    tag: String,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Room {
    id: Uuid,
    host: Uuid,
    guest: Option<Uuid>,
    accepted: bool,
    invitation: Option<Uuid>,
    expires: String,
    invite_until: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Lobby {
    Unlinked,
    Waiting {
        check: String,
    },
    OtherProfile,
    Relink,
    Linked {
        #[serde(default)]
        authenticated: bool,
        id: Uuid,
        binding: Uuid,
        contacts: Vec<Contact>,
        room: Option<Room>,
    },
}

fn server_error(bytes: &[u8]) -> String {
    let Ok(error) = serde_json::from_slice::<Value>(bytes) else {
        return "unavailable".into();
    };
    if error["code"] == "PGRST202" {
        return "not_configured".into();
    }
    match error["message"].as_str() {
        Some(
            msg @ ("not_available"
            | "busy"
            | "bad_code"
            | "rate_limit"
            | "stale_request"
            | "new_invite_required"
            | "wrong_profile"
            | "sync_first"
            | "not_linked"
            | "not_host"
            | "invalid_device"),
        ) => msg.into(),
        _ => "unavailable".into(),
    }
}

// The webview never chooses the endpoint, account, device credentials or local profile.
#[tauri::command]
pub(crate) async fn foxy_connect(
    window: Window,
    s: State<'_, Social>,
    store: State<'_, Store>,
    request: Request,
) -> crate::Result<Lobby> {
    if window.label() != "main" {
        return Err("invalid_device".into());
    }
    let profile = active_profile_id(&store.folder)?;
    let bytes = rpc(&s, "foxy_lobby", request.body(profile)?).await?;
    if active_profile_id(&store.folder)? != profile {
        return Err("wrong_profile".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "unavailable".into())
}

async fn rpc(s: &Social, method: &str, body: Value) -> crate::Result<Vec<u8>> {
    let url = &s.config.supabase_url;
    let key = &s.config.supabase_anon_key;
    if !valid_project(url) || !public_project_key(key) {
        return Err("not_configured".into());
    }
    let token = {
        let session = s.session.lock().await;
        if session.0.is_empty()
            || session.1 <= time::OffsetDateTime::now_utc().unix_timestamp() + 15
        {
            s.wake.notify_one();
            return Err("sync_first".into());
        }
        session.0.clone()
    };
    let mut res = s
        .http
        .post(format!("{url}/rest/v1/rpc/{method}"))
        .header("apikey", key)
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .map_err(|_| "unavailable")?;
    if res.status() == 401 {
        let mut session = s.session.lock().await;
        if session.0 == token {
            session.1 = 0;
            s.wake.notify_one();
        }
        return Err("sync_first".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|_| "unavailable")? {
        if chunk.len() > 65536 - bytes.len() {
            return Err("unavailable".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    if !res.status().is_success() {
        return Err(server_error(&bytes));
    }
    Ok(bytes)
}

#[derive(Clone, Copy)]
pub(crate) struct Invitation {
    room: Uuid,
    id: Uuid,
    profile: Uuid,
    pub(crate) hosting: Option<bool>,
}

impl Invitation {
    pub(crate) fn parse(target: &str, folder: &std::path::Path) -> crate::Result<Self> {
        let (hosting, target) = if let Some(ids) = target.strip_prefix("host:") {
            (Some(true), ids)
        } else if let Some(ids) = target.strip_prefix("guest:") {
            (Some(false), ids)
        } else {
            (None, target)
        };
        let (room, id) = target.split_once(':').ok_or("invalid invitation")?;
        Ok(Self {
            hosting,
            room: room.parse().map_err(|_| "invalid room")?,
            id: id.parse().map_err(|_| "invalid invitation")?,
            profile: active_profile_id(folder)?,
        })
    }

    async fn check(self, s: &Social, store: &Store) -> anyhow::Result<Uuid> {
        use anyhow::{ensure, Error};
        ensure!(
            active_profile_id(&store.folder).map_err(Error::msg)? == self.profile,
            "wrong_profile"
        );
        let body = Request::Status {}.body(self.profile).map_err(Error::msg)?;
        let bytes = rpc(s, "foxy_lobby", body).await.map_err(Error::msg)?;
        let lobby: Lobby = serde_json::from_slice(&bytes)?;
        let Lobby::Linked {
            authenticated: true,
            id,
            room: Some(r),
            ..
        } = lobby
        else {
            anyhow::bail!("Foxy Connect: invitation unavailable")
        };
        ensure!(
            r.id == self.room
                && r.accepted
                && r.invitation == Some(self.id)
                && (r.host == id || r.guest == Some(id))
                && self.hosting.is_none_or(|host| host == (r.host == id)),
            "Foxy Connect: invitation unavailable"
        );
        Ok(id)
    }

    pub(crate) async fn heartbeat(self, s: &Social, store: &Store) -> anyhow::Result<()> {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            self.check(s, store).await?;
        }
    }

    pub(crate) async fn open(
        self,
        app: &tauri::AppHandle,
        s: &Social,
        store: &Store,
        prefs: &crate::Preferences,
    ) -> anyhow::Result<peer::Channel> {
        if let Some(host) = self.hosting {
            let owner = self.check(s, store).await?;
            return tokio::select! {
                r=tokio::time::timeout(std::time::Duration::from_secs(480),peer::open(self,app,s,prefs,host,owner))=>Ok(peer::Channel::Peer(Box::new(r??))),
                r=self.heartbeat(s,store)=>{r?;anyhow::bail!("Invitation expired")},
            };
        }
        self.open_relay(s, store)
            .await
            .map(peer::Channel::Dedicated)
    }

    async fn open_relay(self, s: &Social, store: &Store) -> anyhow::Result<transport::Tunnel> {
        self.check(s, store).await?;
        let device = transport::Device::load(&store.folder)?;
        let payload = json!({"room_ref":self.room,"invitation_ref":self.id,
             "profile_ref":self.profile,"fingerprint":device.fingerprint});
        let data = rpc(s, "foxy_connect_login", payload)
            .await
            .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            serde_json::from_slice::<bool>(&data)?,
            "Foxy Connect: device rejected"
        );
        tokio::select! {
           tunnel=device.open(self.room,self.id)=>tunnel,
           result=self.heartbeat(s,store)=>{result?; anyhow::bail!("Invitation expired")},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_does_not_accept_authority_or_arbitrary_routes() {
        for invalid in [
            json!({"op":"create","profile_ref":Uuid::new_v4()}),
            json!({"op":"accept","room":Uuid::new_v4()}),
            json!({"op":"pair","code":"abc","token":"example"}),
            json!({"op":"approve","target":Uuid::new_v4()}),
            json!({"op":"status","url":"https://example.invalid"}),
        ] {
            assert!(serde_json::from_value::<Request>(invalid).is_err());
        }
        let profile = Uuid::new_v4();
        let room = Uuid::new_v4();
        let target = Uuid::new_v4();
        let data = Request::Accept { room, target }.body(profile).unwrap();
        assert_eq!(
            data,
            json!({"op":"accept","profile_ref":profile,"room_ref":room,"target_ref":target,"pair_code":null})
        );
    }

    #[test]
    fn validates_pairing_codes_before_sending() {
        let profile = Uuid::new_v4();
        for invalid in [
            "",
            "AAAAAAAAAAAAAAAAAAAZ",
            "abcd\n1234567890abcdef",
            &"1".repeat(33),
        ] {
            assert!(Request::Pair {
                code: invalid.into()
            }
            .body(profile)
            .is_err());
        }
        let data = Request::Pair {
            code: "aabb-ccdd eeff-0011-2233".into(),
        }
        .body(profile)
        .unwrap();
        assert_eq!(data["pair_code"], "AABBCCDDEEFF00112233");
    }

    #[test]
    fn foxy_sign_in_is_server_owned_and_session_ids_stay_private() {
        let mut row = json!({
            "state":"linked", "id":Uuid::new_v4(), "binding":Uuid::new_v4(),
            "contacts":[], "room":null, "device_session":Uuid::new_v4(), "pin":"private"
        });
        let old: Lobby = serde_json::from_value(row.clone()).unwrap();
        assert_eq!(serde_json::to_value(old).unwrap()["authenticated"], false);
        row["authenticated"] = json!(true);
        let current = serde_json::to_value(serde_json::from_value::<Lobby>(row).unwrap()).unwrap();
        assert_eq!(current["authenticated"], true);
        assert!(current.get("device_session").is_none() && current.get("pin").is_none());
        assert!(
            serde_json::from_value::<Request>(json!({"op":"accept", "room":Uuid::new_v4(),
            "target":Uuid::new_v4(), "authenticated":true}))
            .is_err()
        );
        let relink: Lobby = serde_json::from_value(json!({"state":"relink"})).unwrap();
        assert!(matches!(relink, Lobby::Relink));
    }

    #[test]
    fn accepts_only_typed_lobby_responses_and_drops_private_fields() {
        let id = Uuid::new_v4();
        let guest = Uuid::new_v4();
        let row = json!({
            "state":"linked","id":id,"binding":Uuid::new_v4(),
            "contacts":[{"id":guest,"tag":"Alex#1234","owner":Uuid::new_v4()}],
            "room":{"id":Uuid::new_v4(),"host":id,"guest":guest,"accepted":false,
                "invitation":Uuid::new_v4(),"expires":"2027-01-01T10:00:00Z",
                "invite_until":"2027-01-01T09:01:00Z","address":"private"}
        });
        let data: Lobby = serde_json::from_value(row.clone()).unwrap();
        let public = serde_json::to_value(data).unwrap();
        assert_eq!(public["room"]["guest"], guest.to_string());
        assert_eq!(public["contacts"][0]["tag"], "Alex#1234");
        assert!(public["room"].get("address").is_none());
        assert!(public["contacts"][0].get("owner").is_none());
        let mut bad = row;
        bad["room"]["invitation"] = json!("wrong");
        assert!(serde_json::from_value::<Lobby>(bad).is_err());
    }

    #[test]
    fn ipc_projects_public_fields_and_sanitizes_errors() {
        let data: Lobby = serde_json::from_value(
            json!({"state":"waiting","check":"12345678","code":"sensitive"}),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(data).unwrap(),
            json!({"state":"waiting","check":"12345678"})
        );
        assert_eq!(server_error(br#"{"message":"bad_code"}"#), "bad_code");
        assert_eq!(
            server_error(br#"{"message":"postgres private detail"}"#),
            "unavailable"
        );
        assert_eq!(server_error(br#"{"code":"PGRST202"}"#), "not_configured");
    }
}
