use super::{
    download,
    install::{allowed, Game},
};
use anyhow::{ensure, Context, Result};
use reqwest::Client;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime},
};
use tokio::process::Command;

pub(super) fn command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    cmd
}

#[derive(PartialEq, Eq)]
struct RuntimeStamp {
    exe: (u64, SystemTime),
    jvm: Option<(u64, SystemTime)>,
    release: Option<(u64, SystemTime)>,
}

static PROBES: Mutex<BTreeMap<PathBuf, (RuntimeStamp, u64)>> = Mutex::new(BTreeMap::new());

fn stamp(exe: &Path) -> Option<RuntimeStamp> {
    fn file(path: &Path) -> Option<(u64, SystemTime)> {
        let meta = path.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        Some((meta.len(), meta.modified().ok()?))
    }
    let bin = exe.parent()?;
    Some(RuntimeStamp {
        exe: file(exe)?,
        jvm: file(&bin.join("server/jvm.dll"))
            .or_else(|| file(&bin.parent()?.join("jre/bin/server/jvm.dll"))),
        release: file(&bin.parent()?.join("release")),
    })
}

async fn probe(exe: &Path) -> Option<u64> {
    let current = stamp(exe)?;
    if let Ok(mut cache) = PROBES.lock() {
        if let Some((saved, version)) = cache.get(exe) {
            if saved == &current {
                return Some(*version);
            }
            cache.remove(exe);
        }
    }
    let mut cmd = command(exe);
    cmd.kill_on_drop(true)
        .args(["-XshowSettings:properties", "-version"]);
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut output = Vec::new();
    let status = tokio::time::timeout(Duration::from_secs(8), async {
        child
            .stderr
            .take()?
            .take(65537)
            .read_to_end(&mut output)
            .await
            .ok()?;
        if output.len() > 65536 {
            return None;
        }
        child.wait().await.ok()
    })
    .await
    .ok()??;
    let props = String::from_utf8_lossy(&output);
    if !status.success() || !props.contains("sun.arch.data.model = 64") {
        return None;
    }
    let spec = props
        .lines()
        .find_map(|line| line.trim().strip_prefix("java.specification.version = "))?;
    let version = spec.strip_prefix("1.").unwrap_or(spec).parse().ok()?;
    if stamp(exe)? != current {
        return None;
    }
    if let Ok(mut cache) = PROBES.lock() {
        if cache.len() >= 128 {
            cache.clear();
        }
        cache.insert(exe.to_owned(), (current, version));
    }
    Some(version)
}

async fn compatible(exe: &Path, major: u64) -> bool {
    probe(exe).await == Some(major)
}

fn candidates(root: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(entries) = fs::read_dir(root.join("runtime")) {
        candidates.extend(
            entries
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().parse::<u64>().is_ok())
                .map(|e| e.path().join("bin/java.exe")),
        );
    }
    if let Some(home) = env::var_os("JAVA_HOME") {
        candidates.push(PathBuf::from(home).join("bin/java.exe"));
    }
    if let Some(path) = env::var_os("PATH") {
        candidates.extend(
            env::split_paths(&path)
                .filter(|p| p.is_absolute())
                .map(|p| p.join("java.exe")),
        );
    }
    if let Some(pf) = env::var_os("ProgramFiles") {
        for vendor in [
            "Java",
            "Eclipse Adoptium",
            "Microsoft",
            "Amazon Corretto",
            "BellSoft",
            "Zulu",
        ] {
            if let Ok(entries) = fs::read_dir(Path::new(&pf).join(vendor)) {
                candidates.extend(entries.flatten().map(|e| e.path().join("bin/java.exe")));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|p| {
        p.is_absolute()
            && !p.to_string_lossy().starts_with(r"\\")
            && p.is_file()
            && seen.insert(p.to_string_lossy().to_lowercase())
    });
    candidates
}

fn passive_version(exe: &Path) -> Option<u64> {
    let path = exe.parent()?.parent()?.join("release");
    if path.metadata().ok()?.len() > 65536 {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let version = text
        .lines()
        .find_map(|l| l.strip_prefix("JAVA_VERSION="))?
        .trim_matches('"');
    version
        .strip_prefix("1.")
        .unwrap_or(version)
        .split(['.', '-', '+', '_'])
        .next()?
        .parse()
        .ok()
}

fn trust_file(root: &Path, major: u64) -> PathBuf {
    root.join("runtime").join(format!("trusted-{major}.json"))
}

fn fingerprint(exe: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut sum = Sha256::new();
    let bin = exe.parent().context("Java bin")?;
    let home = bin.parent().context("Java home")?;
    let mut jvm = bin.join("server/jvm.dll");
    if !jvm.try_exists()? {
        jvm = home.join("jre/bin/server/jvm.dll");
    }
    for file in [exe.to_owned(), jvm, home.join("release")] {
        crate::profiles::library::check(&file)?;
        let mut f = fs::File::open(file)?;
        let len = f.metadata()?.len();
        ensure!(len <= 128 << 20, "Oversized Java component");
        sum.update(len.to_le_bytes());
        ensure!(
            std::io::copy(&mut std::io::Read::take(&mut f, len + 1), &mut sum)? == len,
            "Java changed"
        );
    }
    Ok(format!("{:x}", sum.finalize()))
}

fn remember(root: &Path, major: u64, exe: &Path, digest: String) -> Result<()> {
    fs::create_dir_all(root.join("runtime"))?;
    let bytes = serde_json::to_vec(&(exe, digest))?;
    crate::recovery::save(&trust_file(root, major), &bytes)
}

fn trusted(root: &Path, major: u64) -> Option<PathBuf> {
    let (path, digest): (PathBuf, String) =
        crate::recovery::load(&trust_file(root, major), |b| Ok(serde_json::from_slice(b)?))
            .ok()??;
    if !path.is_absolute()
        || path.to_string_lossy().starts_with(r"\\")
        || path.file_name()? != "java.exe"
    {
        return None;
    }
    (fingerprint(&path).ok()? == digest).then_some(path)
}

pub(super) async fn installed(root: &Path) -> Vec<(u64, PathBuf, bool, bool)> {
    let base = root.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut result = Vec::new();
        let mut selected = BTreeMap::new();
        for path in candidates(&base) {
            if let Some(major) = passive_version(&path) {
                let chosen = selected
                    .entry(major)
                    .or_insert_with(|| trusted(&base, major))
                    .as_ref()
                    == Some(&path);
                result.push((
                    major,
                    path.clone(),
                    path.starts_with(base.join("runtime")),
                    chosen,
                ));
            }
        }
        result.sort();
        result
    })
    .await
    .unwrap_or_default()
}

pub(super) async fn approve(root: &Path, path: PathBuf) -> Result<()> {
    ensure!(candidates(root).contains(&path), "Unknown Java");
    let major = passive_version(&path).context("Missing Java version")?;
    let before = fingerprint(&path)?;
    let answer = rfd::AsyncMessageDialog::new()
        .set_title("FoxyLauncher · Java")
        .set_description(format!(
            "Разрешить запуск Java {major}? / Trust this Java runtime?\n{}",
            path.display()
        ))
        .set_buttons(rfd::MessageButtons::YesNo)
        .show()
        .await;
    ensure!(answer == rfd::MessageDialogResult::Yes, "Cancelled");
    ensure!(
        fingerprint(&path)? == before && compatible(&path, major).await,
        "Java changed or incompatible"
    );
    remember(root, major, &path, before)
}

pub(super) async fn locate(root: &Path, major: u64) -> Option<PathBuf> {
    let base = root.to_owned();
    let path = tokio::task::spawn_blocking(move || trusted(&base, major))
        .await
        .ok()??;
    compatible(&path, major).await.then_some(path)
}

pub(super) async fn find(http: &Client, root: &Path, major: u64) -> Result<PathBuf> {
    match locate(root, major).await {
        Some(exe) => Ok(exe),
        None => install(http, root, major).await,
    }
}

pub(super) async fn install(http: &Client, root: &Path, major: u64) -> Result<PathBuf> {
    let runtime = root.join("runtime");
    let target = runtime.join(major.to_string());
    let exe = target.join("bin/java.exe");
    if trusted(root, major).as_ref() == Some(&exe) && compatible(&exe, major).await {
        return Ok(exe);
    }
    let url = format!("https://api.adoptium.net/v3/assets/latest/{major}/hotspot?architecture=x64&image_type=jre&os=windows");
    let data = http
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let package = &data[0]["binary"]["package"];
    let hash = package["checksum"].as_str().context("Temurin SHA-256")?;
    ensure!(
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid Temurin checksum"
    );
    let zip = runtime.join(format!("temurin-{major}.zip"));
    download::fetch(
        http,
        package["link"].as_str().context("Temurin URL")?,
        hash,
        &zip,
    )
    .await?;
    let (_temp, home) = tokio::task::spawn_blocking(move || -> Result<_> {
        let temp = tempfile::tempdir_in(&runtime)?;
        crate::profiles::library::extract(&zip, temp.path(), |_| true, 2_u64 << 30)?;
        let home = fs::read_dir(temp.path())?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.join("bin/java.exe").is_file())
            .context("Missing java.exe")?;
        Ok((temp, home))
    })
    .await??;
    ensure!(
        compatible(&home.join("bin/java.exe"), major).await,
        "Incompatible Java {major}"
    );
    let digest = fingerprint(&home.join("bin/java.exe"))?;
    replace_runtime(&home, &target, || remember(root, major, &exe, digest))?;
    Ok(exe)
}

fn replace_runtime(home: &Path, target: &Path, commit: impl FnOnce() -> Result<()>) -> Result<()> {
    crate::profiles::library::check(target)?;
    let backup = target.with_file_name(format!("previous-{}", uuid::Uuid::new_v4()));
    let old = target.try_exists()?;
    if old {
        fs::rename(target, &backup)?;
    }
    let result = fs::rename(home, target)
        .map_err(anyhow::Error::from)
        .and_then(|()| commit());
    if let Err(error) = result {
        if !home.try_exists()? && target.try_exists()? {
            fs::rename(target, home)?;
        }
        if old {
            fs::rename(&backup, target)
                .with_context(|| format!("Restore Java from {}", backup.display()))?;
        }
        return Err(error);
    }
    Ok(())
}

pub(super) fn offline_uuid(name: &str) -> String {
    use md5::Digest;
    use uuid::Builder;
    // Java UUID.nameUUIDFromBytes hashes the raw bytes without a namespace.
    Builder::from_md5_bytes(md5::Md5::digest(format!("OfflinePlayer:{name}")).into())
        .into_uuid()
        .simple()
        .to_string()
}

pub(super) fn required(meta: &Value) -> u64 {
    match meta["javaVersion"]["majorVersion"].as_u64() {
        Some(16) => 17,
        Some(n) if n >= 17 => n,
        _ => 8,
    }
}

#[cfg(test)]
pub(super) fn launch(
    java: &Path,
    game: &Game,
    root: &Path,
    prefs: &crate::Preferences,
) -> Result<Command> {
    launch_with_agent(java, game, root, prefs, None)
}
pub(super) fn launch_with_agent(
    java: &Path,
    game: &Game,
    root: &Path,
    prefs: &crate::Preferences,
    agent: Option<&[String]>,
) -> Result<Command> {
    let mut cmd = command(java);
    if let Some(args) = agent {
        cmd.args(args);
    }
    let name = &prefs.nickname;
    let id = &super::loaders::id(prefs);
    let dir = super::mods::directory(root, prefs)?;
    fs::create_dir_all(&dir)?;
    cmd.current_dir(&dir)
        .kill_on_drop(true)
        .args(shlex::split(&prefs.jvm).context("Invalid JVM options")?)
        .arg(format!("-Xmx{}M", prefs.memory));
    let meta = &game.meta;
    let cp = env::join_paths(&game.classpath)?
        .into_string()
        .map_err(|_| anyhow::anyhow!("Invalid classpath"))?;
    let assets = root.join("assets");
    let game_assets = if meta["map_to_resources"] == true {
        dir.join("resources")
    } else {
        assets.join("virtual").join(&game.index)
    };
    let uuid = offline_uuid(name);
    let expand = |s: &str| {
        s.replace("${auth_player_name}", name)
            .replace("${auth_uuid}", &uuid)
            .replace("${auth_access_token}", "0")
            .replace("${auth_session}", "0")
            .replace("${user_type}", "legacy")
            .replace("${user_properties}", "{}")
            .replace("${clientid}", "0")
            .replace("${auth_xuid}", "0")
            .replace("${version_name}", id)
            .replace(
                "${version_type}",
                meta["type"].as_str().unwrap_or("release"),
            )
            .replace("${launcher_name}", "FoxyLauncher")
            .replace("${launcher_version}", env!("CARGO_PKG_VERSION"))
            .replace("${assets_index_name}", &game.index)
            .replace("${assets_root}", &assets.to_string_lossy())
            .replace("${game_assets}", &game_assets.to_string_lossy())
            .replace("${game_directory}", &dir.to_string_lossy())
            .replace("${natives_directory}", &game.natives.to_string_lossy())
            .replace(
                "${library_directory}",
                &root.join("libraries").to_string_lossy(),
            )
            .replace("${classpath_separator}", ";")
            .replace("${classpath}", &cp)
    };
    let args = |key: &str| {
        let mut list = Vec::new();
        if let Some(items) = meta["arguments"][key].as_array() {
            for arg in items.iter().filter(|v| allowed(v)) {
                if let Some(s) = arg.as_str().or_else(|| arg["value"].as_str()) {
                    list.push(expand(s))
                } else if let Some(values) = arg["value"].as_array() {
                    list.extend(values.iter().filter_map(Value::as_str).map(expand))
                }
            }
        }
        list
    };
    let mut jvm = args("jvm");
    // A loader may supply its own heap limit after the active instance's -Xmx.
    jvm.retain(|arg| !arg.starts_with("-Xmx") && !arg.starts_with("-XX:MaxHeapSize="));
    // BootstrapLauncher must not load the vanilla client as a second module.
    // The profile ID used by ${version_name} can differ from the client on disk.
    if let Some(client) = game
        .classpath
        .last()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
    {
        let profile_jar = format!("{id}.jar");
        for arg in &mut jvm {
            if let Some(list) = arg.strip_prefix("-DignoreList=") {
                if list
                    .split(',')
                    .any(|s| s == profile_jar || s == "client-extra")
                    && !list.split(',').any(|s| s == client)
                    && !client.contains(',')
                {
                    arg.push(',');
                    arg.push_str(client);
                }
            }
        }
    }
    if !jvm.iter().any(|v| v == "-cp" || v == "-classpath") {
        cmd.arg(format!("-Djava.library.path={}", game.natives.display()))
            .arg("-cp")
            .arg(&cp);
    }
    cmd.args(jvm);
    cmd.arg(meta["mainClass"].as_str().context("mainClass")?);
    if let Some(legacy) = meta["minecraftArguments"].as_str() {
        cmd.args(legacy.split_whitespace().map(expand));
    }
    cmd.args(args("game"));
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    #[ignore = "requires FOXY_TEST_JAVA pointing to a 64-bit Java runtime"]
    async fn effective_heap_matches_selected_instance() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let prefs = crate::Preferences {
            memory: 8192,
            instance: uuid::Uuid::new_v4().to_string(),
            jvm: "-Xms32M -XX:+PrintFlagsFinal".into(),
            ..Default::default()
        };
        std::fs::create_dir_all(tmp.path().join("instances").join(&prefs.instance))?;
        let game = super::Game {
            meta: serde_json::json!({
                "mainClass": "-version",
                "arguments":{"jvm":["-Xmx2048M", "-XX:MaxHeapSize=2G"]}
            }),
            classpath: vec![tmp.path().join("client.jar")],
            natives: tmp.path().join("natives"),
            index: "1".into(),
        };
        let exe = std::path::PathBuf::from(std::env::var_os("FOXY_TEST_JAVA").expect("Java path"));
        let output = super::launch(&exe, &game, tmp.path(), &prefs)?
            .output()
            .await?;
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let heap = stdout
            .lines()
            .find(|line| line.split_whitespace().nth(1) == Some("MaxHeapSize"))
            .expect("Java did not report MaxHeapSize");
        println!("{heap}");
        assert_eq!(heap.split_whitespace().nth(3), Some("8589934592"));
        Ok(())
    }

    #[test]
    fn ignore_list_includes_actual_client_once_and_keeps_profile_id() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        for (loader, version, build, client) in [
            ("neoforge", "1.21.1", "21.1.269", "1.21.1.jar"),
            ("forge", "1.20.1", "47.3.0", "1.20.1.jar"),
            ("local", "1.21.4", "custom-profile", "custom-client.jar"),
        ] {
            let prefs: crate::Preferences = serde_json::from_value(serde_json::json!({
                "nickname":"FoxPlayer", "version":version, "loader":loader, "build":build,
                "language":"ru", "festive":true, "arms":"classic"
            }))?;
            let id = super::super::loaders::id(&prefs);
            let original = "-DignoreList=client-extra,${version_name}.jar";
            for list in [original.to_owned(), format!("{original},{client}")] {
                let game = super::Game {
                    meta: serde_json::json!({
                        "mainClass":"cpw.mods.bootstraplauncher.BootstrapLauncher",
                        "arguments":{"jvm":[list,"-Dlabel=${version_name}"],"game":["--version","${version_name}"]}
                    }),
                    classpath: vec![root.path().join("lib.jar"), root.path().join(client)],
                    natives: root.path().join("natives"),
                    index: "1".into(),
                };
                let cmd =
                    super::launch(std::path::Path::new("java.exe"), &game, root.path(), &prefs)?;
                let args: Vec<_> = cmd
                    .as_std()
                    .get_args()
                    .map(|s| s.to_string_lossy().into_owned())
                    .collect();
                assert!(args.contains(&format!("-DignoreList=client-extra,{id}.jar,{client}")));
                assert!(args.contains(&format!("-Dlabel={id}")));
                assert_eq!(args.last(), Some(&id));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn matching_portable_runtime_is_preferred_and_revalidated() -> anyhow::Result<()> {
        use std::fs;
        let root = tempfile::tempdir()?;
        let home = root.path().join("runtime/21");
        let exe = home.join("bin/java.exe");
        let jvm = home.join("bin/server/jvm.dll");
        fs::create_dir_all(home.join("bin/server"))?;
        assert!(super::stamp(&exe).is_none());
        fs::write(&exe, b"test")?;
        fs::write(&jvm, b"test")?;
        fs::write(home.join("release"), b"JAVA_VERSION=\"21.0.1\"")?;
        assert_eq!(super::passive_version(&exe), Some(21));
        assert!(super::locate(root.path(), 21).await.is_none());
        super::remember(root.path(), 21, &exe, super::fingerprint(&exe)?)?;
        let old = super::stamp(&exe).unwrap();
        super::PROBES.lock().unwrap().insert(exe.clone(), (old, 21));
        assert_eq!(super::locate(root.path(), 21).await, Some(exe.clone()));
        let (old, _) = super::PROBES.lock().unwrap().remove(&exe).unwrap();
        fs::write(&jvm, b"new jvm")?;
        let after_jvm = super::stamp(&exe).unwrap();
        assert!(old != after_jvm);
        assert!(super::trusted(root.path(), 21).is_none());
        fs::write(&exe, b"new exe")?;
        let after_exe = super::stamp(&exe).unwrap();
        assert!(after_jvm != after_exe);
        fs::write(home.join("release"), b"21.0.1")?;
        assert!(super::stamp(&exe).unwrap() != after_exe);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "May download and run the verified Windows Temurin JRE"]
    async fn java_21_probe() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let client = super::download::client()?;
        let exe = super::find(&client, root.path(), 21).await?;
        assert!(super::compatible(&exe, 21).await);
        assert_eq!(exe, super::find(&client, root.path(), 21).await?);
        Ok(())
    }

    #[test]
    fn replacement_failure_restores_prior_runtime() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let old = root.path().join("21");
        let new = root.path().join("new");
        std::fs::create_dir(&old)?;
        std::fs::write(old.join("marker"), b"old")?;
        assert!(super::replace_runtime(&new, &old, || Ok(())).is_err());
        std::fs::create_dir(&new)?;
        assert!(super::replace_runtime(&new, &old, || anyhow::bail!("trust save failed")).is_err());
        assert_eq!(std::fs::read(old.join("marker"))?, b"old");
        Ok(())
    }

    #[test]
    fn steve_uuid() {
        assert_eq!(
            super::offline_uuid("Steve"),
            "5627dd98e6be3c21b8a8e92344183641"
        );
    }
}
