use crate::{Preferences, Store};
use anyhow::{ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs, path::Path, sync::Mutex, time::Duration};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use uuid::Uuid;
pub(crate) mod connect;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Game {
    pub version: String,
    pub loader: String,
    pub build: String,
    pub pack: String,
    pub instance: String,
    pub address: String,
    #[serde(default)]
    pub server_name: String,
}
impl Game {
    pub fn new(store: &Store, p: &Preferences) -> Self {
        Self {
            version: p.version.clone(),
            loader: p.loader.clone(),
            build: p.build.clone(),
            pack: p.pack.clone(),
            instance: crate::profiles::instance_name(&store.minecraft, &p.instance),
            address: String::new(),
            server_name: String::new(),
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Friend {
    tag: String,
    friend_id: String,
    relation: String,
    status: String,
    game: Option<Game>,
    invite: Option<String>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Cache {
    #[serde(skip)]
    revision: u64,
    friend_id: String,
    digits: u16,
    registered: Option<bool>,
    share_activity: bool,
    project: String,
    #[serde(rename = "refresh", skip_serializing)]
    legacy_refresh: String,
    people: Vec<Friend>,
    // Supabase keeps an invite visible for five minutes, even after Quick Play.
    handled: std::collections::HashMap<String, String>,
}

impl Cache {
    fn begin_sync(&mut self) -> u64 {
        self.revision += 1;
        self.revision
    }

    fn accept_reply(&mut self, revision: u64, mutation: bool) -> bool {
        if mutation {
            // Invalidate polls started while the mutation was in flight.
            self.revision += 1;
        }
        mutation || self.revision == revision
    }

    fn acknowledge(&mut self, id: &str, sent: &str) {
        if let Some(friend) = self
            .people
            .iter_mut()
            .find(|p| p.friend_id == id && p.invite.as_deref() == Some(sent))
        {
            self.handled.insert(id.to_owned(), sent.to_owned());
            friend.invite = None;
        }
    }

    fn filter_invites(&mut self, people: &mut [Friend]) {
        self.handled
            .retain(|id, _| people.iter().any(|p| &p.friend_id == id));
        for friend in people {
            if let Some(sent) = self.handled.get(&friend.friend_id) {
                if friend.invite.as_ref() == Some(sent) {
                    friend.invite = None;
                }
            }
        }
    }
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE", default)]
struct Config {
    supabase_url: String,
    supabase_anon_key: String,
}

#[derive(Default)]
pub(crate) struct Live {
    pub game: Option<Game>,
    pub server: Option<Game>,
    pub hosting: bool,
    pub exiting: bool,
    pub private_stop: Option<tokio::sync::oneshot::Sender<()>>,
    pub stop: Option<tokio::sync::oneshot::Sender<()>>,
    pub error: String,
    pub port: u16,
}
fn public_presence(mut game: Game) -> Game {
    game.address.clear();
    game.server_name.clear();
    game
}

pub(crate) struct Social {
    http: reqwest::Client,
    actions: AsyncMutex<()>,
    config: Config,
    cache: AsyncMutex<Cache>,
    pub live: Mutex<Live>,
    wake: Notify,
    session: AsyncMutex<(String, i64, Option<tauri::async_runtime::JoinHandle<()>>)>,
}
impl Social {
    pub fn changed(&self, app: &AppHandle) {
        self.wake.notify_one();
        let _ = app.emit("social:changed", ());
    }
    pub fn update(&self, app: &AppHandle, f: impl FnOnce(&mut Live)) {
        if let Ok(mut s) = self.live.lock() {
            f(&mut s);
        }
        self.changed(app);
    }
    pub async fn acknowledge(&self, app: &AppHandle, id: &str, sent: &str) {
        let mut cache = self.cache.lock().await;
        cache.acknowledge(id, sent);
        if let Err(err) = save(&app.state::<Store>().folder, &cache) {
            let _ = app.emit("game:log", format!("Invite cache: {err}"));
        }
        drop(cache);
        self.changed(app);
    }
}
fn load_cache(dir: &Path, project: &str) -> Result<Cache> {
    let path = dir.join("friends.json");
    // Only save() may seed the backup, after migration removes legacy refresh tokens.
    if let Some(cache) = crate::recovery::recover(
        &path,
        |bytes| {
            let mut cache: Cache = serde_json::from_slice(bytes)?;
            Uuid::parse_str(&cache.friend_id)?;
            cache.registered.get_or_insert(!cache.project.is_empty());
            ensure!(cache.digits < 10000, "Invalid friend code");
            Ok(cache)
        },
        Some(protected::quarantine),
    )? {
        return Ok(cache);
    }
    let id = Uuid::new_v4();
    Ok(Cache {
        friend_id: id.to_string(),
        registered: Some(false),
        digits: (id.as_u128() % 10000) as u16,
        // A missing cache is not a project switch. DPAPI binds the session to its project.
        project: project.to_owned(),
        ..Cache::default()
    })
}

fn save(path: &Path, cache: &Cache) -> Result<()> {
    let mut disk = Cache {
        friend_id: cache.friend_id.clone(),
        digits: cache.digits,
        registered: cache.registered,
        share_activity: cache.share_activity,
        project: cache.project.clone(),
        people: cache.people.clone(),
        handled: cache.handled.clone(),
        ..Cache::default()
    };
    offline(&mut disk);
    crate::recovery::save_if_changed(&path.join("friends.json"), &serde_json::to_vec(&disk)?)
}
fn code(c: &Cache, store: &Store) -> crate::Result<String> {
    Ok(format!(
        "{}#{:04}",
        store.lock()?.profile.prefs.nickname,
        c.digits
    ))
}
fn offline(c: &mut Cache) {
    for p in &mut c.people {
        p.status = "offline".into();
        p.game = None;
        p.invite = None;
    }
}
#[cfg(windows)]
mod protected {
    use anyhow::{ensure, Context, Result};
    use std::{ffi::c_void, fs, io::Write, path::Path, ptr};

    #[repr(C)]
    struct Blob {
        size: u32,
        data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            input: *const Blob,
            description: *const u16,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
        fn CryptUnprotectData(
            input: *const Blob,
            description: *mut *mut u16,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    const UI_FORBIDDEN: u32 = 1;
    const FILE: &str = "friends-session.dpapi";

    fn blob(bytes: &[u8]) -> Result<Blob> {
        Ok(Blob {
            size: u32::try_from(bytes.len())?,
            data: bytes.as_ptr().cast_mut(),
        })
    }

    fn transform(bytes: &[u8], project: &str, encrypt: bool) -> Result<Vec<u8>> {
        ensure!(
            !bytes.is_empty()
                && (bytes.len() <= 64 * 1024 || (encrypt && project == "friends-quarantine")),
            "Invalid social credential length"
        );
        let input = blob(bytes)?;
        let binding = format!("FoxyLauncher.SupabaseRefresh.v1:{project}");
        let entropy = blob(binding.as_bytes())?;
        let mut output = Blob {
            size: 0,
            data: ptr::null_mut(),
        };
        // DPAPI only reads the provided blobs. Output is allocated by the OS and
        // freed by LocalFree after copying; user scope is the default.
        unsafe {
            let result = if encrypt {
                CryptProtectData(
                    &input,
                    ptr::null(),
                    &entropy,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    UI_FORBIDDEN,
                    &mut output,
                )
            } else {
                CryptUnprotectData(
                    &input,
                    ptr::null_mut(),
                    &entropy,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    UI_FORBIDDEN,
                    &mut output,
                )
            };
            if result == 0 {
                return Err(std::io::Error::last_os_error())
                    .context("Windows social credential storage");
            }
            ensure!(!output.data.is_null(), "Missing Windows social credential");
            let decoded = std::slice::from_raw_parts(output.data, output.size as usize).to_vec();
            if !encrypt {
                for i in 0..output.size as usize {
                    ptr::write_volatile(output.data.add(i), 0);
                }
            }
            LocalFree(output.data.cast());
            Ok(decoded)
        }
    }

    pub(super) fn store(dir: &Path, project: &str, token: &str) -> Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.write_all(&transform(token.as_bytes(), project, true)?)?;
        temp.as_file().sync_all()?;
        temp.persist(dir.join(FILE))?;
        Ok(())
    }

    pub(super) fn quarantine(raw: &[u8]) -> Result<Vec<u8>> {
        if raw.is_empty() {
            return Ok(b"empty".to_vec());
        }
        transform(raw, "friends-quarantine", true)
    }

    pub(super) fn load(dir: &Path, project: &str) -> Result<Option<String>> {
        let path = dir.join(FILE);
        match fs::metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
            Ok(meta) => ensure!(
                meta.is_file() && meta.len() <= 64 * 1024,
                "Invalid social credential file"
            ),
        }
        Ok(Some(String::from_utf8(transform(
            &fs::read(path)?,
            project,
            false,
        )?)?))
    }

    pub(super) fn migrate(
        dir: &Path,
        old_project: &str,
        new_project: &str,
        legacy: &str,
    ) -> Result<()> {
        if !new_project.is_empty() && old_project != new_project {
            match fs::remove_file(dir.join(FILE)) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        } else if !legacy.is_empty()
            && super::valid_project(old_project)
            && !dir.join(FILE).try_exists()?
        {
            store(dir, old_project, legacy)?;
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod protected {
    use anyhow::Result;
    use std::path::Path;
    pub(super) fn quarantine(raw: &[u8]) -> Result<Vec<u8>> {
        Ok(format!("Invalid friends cache ({} bytes)", raw.len()).into_bytes())
    }
    pub(super) fn store(_: &Path, _: &str, _: &str) -> Result<()> {
        anyhow::bail!("Windows social credential storage is unavailable")
    }
    pub(super) fn load(_: &Path, _: &str) -> Result<Option<String>> {
        anyhow::bail!("Windows social credential storage is unavailable")
    }
    pub(super) fn migrate(_: &Path, _: &str, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
}

// This checks key type, not authentication. Supabase verifies a legacy JWT's signature.
fn public_project_key(key: &str) -> bool {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    if key.len() > 4096
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return false;
    }
    if let Some(suffix) = key.strip_prefix("sb_publishable_") {
        return !suffix.is_empty() && !suffix.contains('.');
    }
    let mut parts = key.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if header.is_empty() || signature.is_empty() {
        return false;
    }
    URL_SAFE_NO_PAD
        .decode(payload)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|claims| claims["role"].as_str() == Some("anon"))
}

fn valid_project(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| {
        u.path() == "/"
            && u.host().is_some()
            && u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none()
            && u.scheme() == "https"
    })
}
pub fn start(app: AppHandle) -> Result<()> {
    let store = app.state::<Store>();
    let dir = &store.folder;
    let mut config: Config = fs::read(dir.join("supabase.json"))
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default();
    // Only a public project key may be bundled. An explicit config overrides the pair.
    if !dir.join("supabase.json").exists()
        && std::env::var_os("SUPABASE_URL").is_none()
        && std::env::var_os("SUPABASE_ANON_KEY").is_none()
    {
        if let (Some(url), Some(key)) = (
            option_env!("FOXY_PROJECT_URL"),
            option_env!("FOXY_PUBLISHABLE_KEY"),
        ) {
            if key.starts_with("sb_publishable_") && url.starts_with("https://") {
                config.supabase_url = url.into();
                config.supabase_anon_key = key.into();
            }
        }
    }

    config.supabase_url = std::env::var("SUPABASE_URL")
        .unwrap_or(config.supabase_url)
        .trim_end_matches('/')
        .into();
    config.supabase_anon_key =
        std::env::var("SUPABASE_ANON_KEY").unwrap_or(config.supabase_anon_key);
    let configured_project =
        if valid_project(&config.supabase_url) && public_project_key(&config.supabase_anon_key) {
            config.supabase_url.as_str()
        } else {
            ""
        };
    let cached = (|| -> Result<Cache> {
        let mut cache = load_cache(dir, configured_project)?;
        offline(&mut cache);
        protected::migrate(
            dir,
            &cache.project,
            configured_project,
            &cache.legacy_refresh,
        )?;
        cache.legacy_refresh.clear();
        if !configured_project.is_empty() && cache.project != configured_project {
            cache.project = configured_project.to_owned();
            cache.registered = Some(false);
            cache.share_activity = false;
            cache.people.clear();
            cache.handled.clear();
        }
        save(dir, &cache)?;
        Ok(cache)
    })();
    let unavailable = cached.is_err();
    let cache = match cached {
        Ok(c) => c,
        Err(_) => {
            config = Config::default();
            Cache::default()
        }
    };
    app.manage(Social {
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(12))
            .build()?,
        actions: AsyncMutex::new(()),
        config,
        cache: AsyncMutex::new(cache),
        live: Mutex::new(Live {
            error: if unavailable {
                "cache_unavailable".into()
            } else {
                String::new()
            },
            ..Live::default()
        }),
        wake: Notify::new(),
        session: AsyncMutex::default(),
    });
    if unavailable {
        return Ok(());
    }
    tauri::async_runtime::spawn(async move {
        let social = app.state::<Social>();
        loop {
            let revision = social.cache.lock().await.begin_sync();
            if let Err(e) = sync(&app, "sync", "", revision).await {
                let mut cache = social.cache.lock().await;
                if cache.revision == revision {
                    offline(&mut cache);
                    if let Ok(mut l) = social.live.lock() {
                        l.error = e.to_string();
                    }
                }
            }
            let _ = app.emit("social:changed", ());
            let _ = tokio::time::timeout(Duration::from_secs(30), social.wake.notified()).await;
        }
    });
    Ok(())
}

async fn realtime(app: AppHandle, url: String, jwt: String) -> Result<()> {
    use tokio_tungstenite::tungstenite::Message;
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await?;
    let join = json!({"topic":"realtime:public:foxy_signal","event":"phx_join","ref":"1","payload":{
 "access_token":jwt,"config":{"broadcast":{"self":false},"presence":{"key":""},"postgres_changes":[{"event":"*","schema":"public","table":"foxy_signal"}]}}});
    ws.send(Message::Text(join.to_string().into())).await?;
    let mut tick = tokio::time::interval(Duration::from_secs(24));
    tick.tick().await;
    let mut pending = false;
    loop {
        tokio::select! {
        msg=ws.next()=>{
        let Some(msg)=msg else{break};
        if let Message::Text(data)=msg?{
        let v:Value=serde_json::from_str(&data)?;
        if v["event"]=="postgres_changes"{app.state::<Social>().wake.notify_one();}
        if v["event"]=="phx_reply"{
            ensure!(v["payload"]["status"]=="ok","Realtime");
            if v["ref"]=="1"{app.state::<Social>().wake.notify_one();}
            if v["ref"]=="2"{pending=false;}
        }
        if v["event"]=="phx_error"||v["event"]=="phx_close"{break}
        }
        }
        _=tick.tick()=>{
        if pending{break}
        pending=true;
        ws.send(Message::Text(json!({"topic":"phoenix","event":"heartbeat","payload":{},"ref":"2"}).to_string().into())).await?;
        }
        }
    }
    Ok(())
}

fn tag_taken(body: &Value) -> bool {
    body["code"] == "PT409" && body["message"] == "tag_taken"
}

fn auth_request(
    registered: Option<bool>,
    refresh: Option<String>,
) -> Result<(&'static str, Value)> {
    match refresh {
        Some(token) if !token.is_empty() => Ok((
            "token?grant_type=refresh_token",
            json!({"refresh_token":token}),
        )),
        None if registered == Some(false) => Ok(("signup", json!({}))),
        _ => anyhow::bail!("identity_lost"),
    }
}

#[derive(Deserialize)]
struct Roster {
    friend_id: Uuid,
    people: Vec<Friend>,
}

async fn sync(app: &AppHandle, action: &str, target: &str, revision: u64) -> Result<()> {
    let s = app.state::<Social>();
    let store = app.state::<Store>();
    let url = &s.config.supabase_url;
    let key = &s.config.supabase_anon_key;
    ensure!(!url.is_empty() && !key.is_empty(), "local");
    ensure!(
        valid_project(url) && public_project_key(key),
        "Supabase config"
    );
    let http = &s.http;
    let mutation = action != "sync";
    let mut session = s.session.lock().await;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    if session.1 <= now + 60 {
        let (route, data) = auth_request(
            s.cache.lock().await.registered,
            protected::load(&store.folder, url)?,
        )?;
        let v: Value = http
            .post(format!("{url}/auth/v1/{route}"))
            .header("apikey", key)
            .json(&data)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let refresh = v["refresh_token"].as_str().context("Supabase Auth")?;
        protected::store(&store.folder, url, refresh)?;
        {
            let mut c = s.cache.lock().await;
            if c.registered != Some(true) {
                c.registered = Some(true);
                save(&store.folder, &c)?;
            }
        }
        session.0 = v["access_token"].as_str().context("Supabase JWT")?.into();
        session.1 = now + v["expires_in"].as_i64().unwrap_or(3600);
        if let Some(task) = session.2.take() {
            task.abort();
        }
    }
    if session.2.as_ref().is_none_or(|t| t.inner().is_finished()) {
        let endpoint = format!(
            "{}/realtime/v1/websocket?apikey={key}&vsn=1.0.0",
            url.replacen("https://", "wss://", 1)
        );
        let a = app.clone();
        let jwt = session.0.clone();
        session.2 = Some(tauri::async_runtime::spawn(async move {
            let _ = realtime(a, endpoint, jwt).await;
        }));
    }
    let token = session.0.clone();
    drop(session);
    let playing = {
        let l = s.live.lock().map_err(|_| anyhow::anyhow!("social lock"))?;
        l.game.clone().map(public_presence)
    };
    let body = {
        let c = s.cache.lock().await;
        let playing = playing.filter(|_| c.share_activity);
        json!({"fid":c.friend_id,"code":code(&c,&store).map_err(anyhow::Error::msg)?,"playing":playing,"action":action,"target":target})
    };
    let response = http
        .post(format!("{url}/rest/v1/rpc/foxy_sync_v2"))
        .header("apikey", key)
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await?;
    if response.status() == 401 {
        let mut session = s.session.lock().await;
        if session.0 == token {
            session.1 = 0;
        }
    }
    if response.status() == 409 && action == "sync" {
        ensure!(tag_taken(&response.json().await?), "Friend sync conflict");
        let mut c = s.cache.lock().await;
        if c.revision != revision {
            return Ok(());
        }
        c.digits = (c.digits + 1) % 10000;
        save(&store.folder, &c)?;
        anyhow::bail!("Friend tag taken");
    }
    let Roster {
        friend_id,
        mut people,
    } = response.error_for_status()?.json().await?;
    let mut cache = s.cache.lock().await;
    if !cache.accept_reply(revision, mutation) {
        return Ok(());
    }
    cache.friend_id = friend_id.to_string();
    cache.filter_invites(&mut people);
    for friend in &mut people {
        friend.game = friend.game.take().map(public_presence);
        friend.invite = None;
    }
    cache.people = people;
    save(&store.folder, &cache)?;
    if let Ok(mut l) = s.live.lock() {
        l.error.clear();
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn friends(
    app: AppHandle,
    action: Option<String>,
    target: Option<String>,
) -> crate::Result<Value> {
    let s = app.state::<Social>();
    let store = app.state::<Store>();
    if action.is_some() && s.cache.lock().await.friend_id.is_empty() {
        return Err("cache_unavailable".into());
    }
    if matches!(action.as_deref(), Some("activity" | "new_identity")) {
        let _action = s.actions.lock().await;
        let mut c = s.cache.lock().await;
        if action.as_deref() == Some("activity") {
            c.share_activity = target.as_deref() == Some("on");
        } else {
            if c.registered != Some(true)
                || protected::load(&store.folder, &c.project)
                    .map_err(|e| e.to_string())?
                    .is_some()
            {
                return Err("Existing session".into());
            }
            c.registered = Some(false);
            c.friend_id = Uuid::new_v4().to_string();
            c.people.clear();
            c.handled.clear();
            c.share_activity = false;
        }
        c.begin_sync();
        save(&store.folder, &c).map_err(|e| e.to_string())?;
        s.wake.notify_one();
    } else if action.as_deref() == Some("dismiss") {
        let (id, sent) = target
            .as_deref()
            .and_then(|t| t.split_once('|'))
            .ok_or("Invalid invite")?;
        s.acknowledge(&app, id, sent).await;
    } else if let Some(action) = action {
        if !matches!(
            action.as_str(),
            "sync" | "request" | "accept" | "reject" | "cancel" | "remove"
        ) {
            return Err("Unknown social action".into());
        }
        // Serialize user changes, but never wait for a background poll.
        let _action = if action == "sync" {
            None
        } else {
            Some(s.actions.lock().await)
        };
        let revision = s.cache.lock().await.begin_sync();
        sync(&app, &action, &target.unwrap_or_default(), revision)
            .await
            .map_err(|e| e.to_string())?;
    }
    let c = s.cache.lock().await;
    let l = s.live.lock().map_err(|_| "social lock")?;
    Ok(
        json!({"tag":code(&c,&store)?,"friend_id":c.friend_id,"people":c.people,"error":l.error,
            "hosting":l.hosting,"share_activity":c.share_activity,
            "local_ready":l.hosting && l.port != 0 && l.server.as_ref().is_some_and(|g| g.address.is_empty())}),
    )
}

pub(crate) fn defer_exit(app: &AppHandle) -> bool {
    let social = app.state::<Social>();
    let Ok(mut live) = social.live.lock() else {
        return false;
    };
    if live.exiting {
        return true;
    }
    if !live.hosting && live.private_stop.is_none() {
        return false;
    }
    live.exiting = true;
    if let Some(stop) = live.private_stop.take() {
        let _ = stop.send(());
    }
    if let Some(stop) = live.stop.take() {
        let _ = stop.send(());
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_server_has_no_publishable_address() {
        let game = public_presence(Game {
            address: "127.0.0.1:41017".into(),
            server_name: "private".into(),
            ..Game::default()
        });
        assert!(game.address.is_empty() && game.server_name.is_empty());
    }
    #[test]
    fn trusted_endpoints() {
        assert!(valid_project("https://project.supabase.co"));
        assert!(!valid_project("https://user@example.com"));
        assert!(!valid_project("https://example.com/path"));
        assert!(!valid_project("http://example.com"));
    }
    #[test]
    fn join_targets() {
        let mut data = Game::default();
        for value in [
            "example.invalid",
            "192.168.0.2:25565",
            "fox.ply.gg:12345",
            "127.0.0.1",
        ] {
            data.address = value.into();
            assert!(public_presence(data.clone()).address.is_empty());
        }
    }
    #[test]
    fn accepted_invite_stays_hidden_after_restore() -> Result<()> {
        let friend = Friend {
            tag: "Fox#0001".into(),
            friend_id: "1".into(),
            relation: "friend".into(),
            status: "in_game".into(),
            game: Some(Game::default()),
            invite: Some("first".into()),
        };
        let mut other = friend.clone();
        other.friend_id = "2".into();
        let mut people = vec![friend, other];
        let mut cache = Cache {
            people: people.clone(),
            ..Cache::default()
        };
        cache.acknowledge("1", "first");
        assert!(cache.people[0].invite.is_none());
        let mut restored: Cache = serde_json::from_slice(&serde_json::to_vec(&cache)?)?;
        offline(&mut restored);
        restored.filter_invites(&mut people);
        assert!(people[0].invite.is_none() && people[0].game.is_some());
        assert_eq!(people[1].invite.as_deref(), Some("first"));
        people[0].invite = Some("second".into());
        restored.filter_invites(&mut people);
        assert_eq!(people[0].invite.as_deref(), Some("second"));
        Ok(())
    }
    #[cfg(windows)]
    #[test]
    fn migrates_legacy_token_to_user_protected_storage() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let original = "https://test.invalid";
        let fixture = "synthetic-fixture-token";
        let cache: Cache = serde_json::from_value(json!({"refresh": fixture}))?;
        assert_eq!(cache.legacy_refresh, fixture);
        protected::migrate(dir.path(), original, original, &cache.legacy_refresh)?;
        assert_eq!(
            protected::load(dir.path(), original)?.as_deref(),
            Some(fixture)
        );
        assert!(protected::load(dir.path(), "https://other.invalid").is_err());
        save(dir.path(), &cache)?;
        let sanitized = fs::read_to_string(dir.path().join("friends.json"))?;
        assert!(!sanitized.contains("refresh") && !sanitized.contains(fixture));
        assert_eq!(
            fs::read_to_string(dir.path().join("friends.json.bak"))?,
            sanitized
        );
        Ok(())
    }

    #[test]
    fn only_public_supabase_keys_are_accepted() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let local_key = |role| {
            let payload = URL_SAFE_NO_PAD.encode(json!({"role": role}).to_string());
            format!("header.{payload}.signature")
        };
        assert!(public_project_key("sb_publishable_fixture"));
        assert!(public_project_key(&local_key("anon")));
        assert!(!public_project_key("sb_secret_fixture"));
        assert!(!public_project_key(&local_key("service_role")));
        assert!(!public_project_key("sb_publishable_"));
    }

    #[test]
    fn late_poll_cannot_overwrite_invitation() {
        let mut c = Cache::default();
        let slow_poll = c.begin_sync();
        let invitation = c.begin_sync();
        let second_poll = c.begin_sync();
        assert!(c.accept_reply(invitation, true));
        assert!(!c.accept_reply(slow_poll, false));
        assert!(!c.accept_reply(second_poll, false));
        let latest = c.begin_sync();
        assert!(c.accept_reply(latest, false));
    }

    #[test]
    fn existing_identity_cannot_be_reregistered_silently() -> Result<()> {
        assert!(auth_request(Some(true), None).is_err());
        assert!(auth_request(None, None).is_err());
        assert_eq!(auth_request(Some(false), None)?.0, "signup");
        assert_eq!(
            auth_request(Some(false), Some("synthetic".into()))?.0,
            "token?grant_type=refresh_token"
        );
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("friends.json");
        fs::write(
            &path,
            serde_json::to_vec(
                &json!({"friend_id":Uuid::new_v4(),"project":"https://test.invalid","digits":42}),
            )?,
        )?;
        assert_eq!(
            load_cache(dir.path(), "https://test.invalid")?.registered,
            Some(true)
        );
        Ok(())
    }

    #[test]
    fn quarantine_contains_no_plaintext_and_conflict_is_specific() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let marker = b"fixture_refresh_only";
        for name in ["friends.json", "friends.json.bak"] {
            fs::write(
                dir.path().join(name),
                br#"{"refresh":"fixture_refresh_only","#,
            )?;
        }
        let c = load_cache(dir.path(), "https://test.invalid")?;
        assert!(!c.share_activity);
        save(dir.path(), &c)?;
        for entry in fs::read_dir(dir.path())? {
            let bytes = fs::read(entry?.path())?;
            assert!(!bytes.windows(marker.len()).any(|w| w == marker));
        }
        assert!(tag_taken(&json!({"code":"PT409","message":"tag_taken"})));
        assert!(!tag_taken(&json!({"code":"23505","message":"tag_taken"})));
        assert!(!tag_taken(&json!({"code":"PT409","message":"other"})));
        Ok(())
    }

    #[test]
    fn damaged_cache_is_backed_up_and_rebuilt_once() -> Result<()> {
        for bytes in [&[0_u8; 169][..], b"", br#"{"people":["#] {
            let dir = tempfile::tempdir()?;
            let path = dir.path();
            fs::write(path.join("friends.json"), bytes)?;
            let project = "https://test.invalid";
            let cache = load_cache(path, project)?;
            assert_eq!(cache.project, project);
            assert!(cache.people.is_empty() && cache.digits < 10000);
            Uuid::parse_str(&cache.friend_id)?;
            let backup = fs::read_dir(path)?.next().context("missing backup")??;
            assert!(backup
                .file_name()
                .to_string_lossy()
                .starts_with("friends.corrupt-"));
            assert_ne!(fs::read(backup.path())?, bytes);
            save(path, &cache)?;
            assert_eq!(load_cache(path, project)?.friend_id, cache.friend_id);
            assert_eq!(fs::read_dir(path)?.count(), 3);
            fs::write(path.join("friends.json"), b"{}")?;
            assert_eq!(load_cache(path, project)?.friend_id, cache.friend_id);
        }
        Ok(())
    }

    #[test]
    fn unreadable_cache_is_not_replaced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("friends.json");
        fs::create_dir(&path)?;
        assert!(load_cache(dir.path(), "").is_err());
        assert!(path.is_dir());
        Ok(())
    }

    #[test]
    fn offline_keeps_contacts_only() -> Result<()> {
        let mut c = Cache {
            people: vec![Friend {
                tag: "Fox#0001".into(),
                friend_id: "1".into(),
                relation: "friend".into(),
                status: "in_game".into(),
                game: Some(Game::default()),
                invite: Some("now".into()),
            }],
            ..Cache::default()
        };
        let dir = tempfile::tempdir()?;
        save(dir.path(), &c)?;
        let path = dir.path().join("friends.json");
        let disk: Cache = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(disk.people[0].status, "offline");
        assert!(disk.people[0].invite.is_none() && disk.people[0].game.is_none());
        assert!(c.people[0].invite.is_some() && c.people[0].game.is_some());
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(past)?;
        let before = path.metadata()?.modified()?;
        c.people[0].status = "online".into();
        c.people[0].invite = None;
        save(dir.path(), &c)?;
        assert_eq!(path.metadata()?.modified()?, before);
        c.people[0].tag = "Fox#0002".into();
        save(dir.path(), &c)?;
        let changed: Cache = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(changed.people[0].tag, "Fox#0002");
        Ok(())
    }
}
