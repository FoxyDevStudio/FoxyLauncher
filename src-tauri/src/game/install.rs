use super::{
    download::{self, File},
    java, valid_id,
};
use crate::profiles::library;
use anyhow::{ensure, Context, Result};
use reqwest::Client;
use serde_json::Value;
use std::{
    collections::HashSet,
    fs,
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};

const MANIFEST: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
const MANIFEST_TTL: Duration = Duration::from_secs(15 * 60);

fn manifest_fresh(path: &Path) -> bool {
    path.metadata()
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|age| age < MANIFEST_TTL))
}

pub(super) async fn versions(root: &Path, refresh: bool) -> Result<Vec<Value>> {
    let path = root.join("version_manifest_v2.json");
    let cached = crate::recovery::load(&path, |bytes| {
        let data: Value = serde_json::from_slice(bytes)?;
        ensure!(data["versions"].is_array(), "Invalid version manifest");
        Ok(data)
    })?;
    let mut data = match cached {
        Some(data) if !refresh || manifest_fresh(&path) => data,
        cached => {
            let online: Result<Value> = async {
                let data = download::client()?
                    .get(MANIFEST)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?;
                ensure!(data["versions"].is_array(), "Invalid version manifest");
                fs::create_dir_all(root)?;
                crate::recovery::save_if_changed(&path, &serde_json::to_vec(&data)?)?;
                // Extend the TTL across restarts even when both copies are unchanged.
                if !manifest_fresh(&path) {
                    fs::File::options()
                        .write(true)
                        .open(&path)?
                        .set_modified(SystemTime::now())?;
                }
                Ok(data)
            }
            .await;
            online.or_else(|e| cached.ok_or(e))?
        }
    };
    let mut entries = std::mem::take(
        data["versions"]
            .as_array_mut()
            .context("Missing versions")?,
    );
    entries.retain(|v| v["id"].as_str().is_some_and(valid_id));
    Ok(entries)
}

pub(super) fn allowed(item: &Value) -> bool {
    let Some(rules) = item["rules"].as_array() else {
        return true;
    };
    let mut allow = false;
    for rule in rules {
        let os = &rule["os"];
        if os["name"].as_str().is_some_and(|s| s != "windows")
            || os["arch"]
                .as_str()
                .is_some_and(|s| !matches!(s, "amd64" | "x86_64" | "x64"))
            || os["version"]
                .as_str()
                .is_some_and(|s| !s.starts_with("^10"))
            || rule["features"]
                .as_object()
                .is_some_and(|f| f.values().any(|v| v == true))
        {
            continue;
        }
        allow = rule["action"] == "allow";
    }
    allow
}

pub(super) fn relative(name: &str) -> Result<&Path> {
    let path = Path::new(name);
    ensure!(
        !name.is_empty()
            && !name.contains(':')
            && path.components().all(|c| matches!(c, Component::Normal(_))),
        "Unsafe path: {name}"
    );
    Ok(path)
}

fn extract(jars: Vec<PathBuf>, dest: &Path) -> Result<()> {
    library::check(dest)?;
    fs::create_dir_all(dest)?;
    let mut remaining = 1024_u64 << 20;
    for jar in jars {
        let mut zip = zip::ZipArchive::new(fs::File::open(jar)?)?;
        ensure!(zip.len() <= 65536, "Too many native entries");
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i)?;
            let name = crate::archive::entry_name(&entry)?;
            let path = Path::new(&name);
            if entry.is_dir() {
                continue;
            }
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
            {
                let target = crate::archive::destination(
                    dest,
                    path.file_name()
                        .and_then(|v| v.to_str())
                        .context("DLL name")?,
                )?;
                let size = entry.size();
                remaining = remaining
                    .checked_sub(size)
                    .context("Native extraction limit")?;
                library::check(&target)?;
                library::ensure_disk_headroom(dest, size)?;
                let mut temp = tempfile::NamedTempFile::new_in(dest)?;
                library::copy_limited(&mut entry, &mut temp, size, 256 << 20)?;
                temp.persist(target)?;
            }
        }
    }
    Ok(())
}

pub(super) struct Game {
    pub meta: Value,
    pub classpath: Vec<PathBuf>,
    pub natives: PathBuf,
    pub index: String,
}

#[cfg(test)]
async fn prepare(
    progress: impl Fn(u8) -> Result<()>,
    http: &Client,
    root: &Path,
    id: &str,
    game_dir: &Path,
) -> Result<Game> {
    Ok(prepare_profile(progress, http, root, id, game_dir, false)
        .await?
        .0)
}

pub(super) async fn prepare_profile(
    progress: impl Fn(u8) -> Result<()>,
    http: &Client,
    root: &Path,
    id: &str,
    game_dir: &Path,
    local: bool,
) -> Result<(Game, Option<PathBuf>)> {
    let dir = root.join("versions").join(id);
    let path = dir.join(format!("{id}.json"));
    if !local {
        let versions = versions(root, false).await?;
        let entry = versions
            .into_iter()
            .find(|v| v["id"] == id)
            .context("Unknown version")?;
        let version: File = serde_json::from_value(entry)?;
        download::fetch(http, &version.url, &version.sha1, &path).await?;
    }
    let meta: Value = serde_json::from_slice(&fs::read(path)?)?;
    ensure!(meta["id"] == id, "Wrong version");
    let major = java::required(&meta);
    // Only probe existing runtimes in parallel. Installation waits for valid game files.
    tokio::try_join!(
        prepare_files(progress, http, root, id, game_dir, local, meta),
        async { Ok(java::locate(root, major).await) },
    )
}

async fn prepare_files(
    progress: impl Fn(u8) -> Result<()>,
    http: &Client,
    root: &Path,
    id: &str,
    game_dir: &Path,
    local: bool,
    mut meta: Value,
) -> Result<Game> {
    let dir = root.join("versions").join(id);
    let index = meta["assetIndex"]["id"]
        .as_str()
        .or_else(|| meta["assets"].as_str())
        .context("assetIndex")?
        .to_owned();
    ensure!(
        valid_id(&index) || index == "legacy" || index == "pre-1.6",
        "Invalid asset index"
    );
    let path = root.join(format!("assets/indexes/{index}.json"));
    if !local || meta["assetIndex"]["url"].is_string() {
        let assets: File = serde_json::from_value(meta["assetIndex"].clone())?;
        download::fetch(http, &assets.url, &assets.sha1, &path).await?;
    }
    let tree: Value = serde_json::from_slice(&fs::read(path)?)?;
    let virtual_assets = root.join("assets/virtual").join(&index);
    let resources = game_dir.join("resources");
    if tree["map_to_resources"] == true && tree["virtual"] != true {
        meta["map_to_resources"] = Value::Bool(true);
    }
    let jar = dir.join(format!("{id}.jar"));
    let client = if local && jar.is_file() {
        jar
    } else {
        dir.join("client.jar")
    };
    let mut files = if local && client.is_file() {
        vec![]
    } else {
        vec![(
            serde_json::from_value::<File>(meta["downloads"]["client"].clone())?,
            client.clone(),
        )]
    };
    let mut classpath = Vec::new();
    let mut jars = Vec::new();
    let mut seen = HashSet::new();
    for lib in meta["libraries"]
        .as_array()
        .context("libraries")?
        .iter()
        .filter(|v| allowed(v))
    {
        let dl = &lib["downloads"];
        let classifier = lib["natives"]["windows"]
            .as_str()
            .unwrap_or_default()
            .replace("${arch}", "64");
        for (artifact, legacy) in [
            (&dl["artifact"], false),
            (&dl["classifiers"][&classifier], true),
        ] {
            if artifact.is_null() || (local && artifact["url"].as_str().is_none_or(str::is_empty)) {
                continue;
            }
            let file: File = serde_json::from_value(artifact.clone())?;
            if file.path.contains("natives-windows-arm64")
                || file.path.contains("natives-windows-x86.")
            {
                continue;
            }
            let path = root.join("libraries").join(relative(&file.path)?);
            if !seen.insert(path.clone()) {
                continue;
            }
            if legacy || file.path.contains("natives-windows") {
                jars.push(path.clone())
            }
            if !legacy {
                classpath.push(path.clone())
            }
            files.push((file, path));
        }
    }
    classpath.push(client);
    let mut links = Vec::new();
    for (name, obj) in tree["objects"].as_object().context("asset objects")? {
        let hash = obj["hash"].as_str().context("asset hash")?;
        ensure!(
            hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid SHA-1"
        );
        let key = format!("{}/{hash}", &hash[..2]);
        let path = root.join("assets/objects").join(&key);
        for (flag, folder) in [
            ("virtual", &virtual_assets),
            ("map_to_resources", &resources),
        ] {
            if tree[flag] == true {
                links.push((path.clone(), folder.join(relative(name)?), hash.to_string()));
            }
        }
        if seen.insert(path.clone()) {
            files.push((
                File {
                    url: format!("https://resources.download.minecraft.net/{key}"),
                    sha1: hash.into(),
                    path: String::new(),
                    size: obj["size"].as_u64().unwrap_or(1),
                },
                path,
            ));
        }
    }
    download::batch(progress, http, files).await?;
    let natives = dir.join("natives");
    let dest = natives.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        extract(jars, &dest)?;
        for (src, dst, hash) in links {
            legacy_asset(&src, &dst, &hash)?;
        }
        Ok(())
    })
    .await??;
    Ok(Game {
        meta,
        classpath,
        natives,
        index,
    })
}

fn legacy_asset(src: &Path, dst: &Path, hash: &str) -> Result<()> {
    use sha1::{Digest, Sha1};
    fn matches(path: &Path, hash: &str, size: u64) -> Result<bool> {
        let mut digest = Sha1::new();
        let f = fs::File::open(path)?;
        if f.metadata()?.len() != size {
            return Ok(false);
        }
        library::copy_limited(f, &mut digest, size, 2_u64 << 30)?;
        Ok(format!("{:x}", digest.finalize()) == hash)
    }
    for file in [src, dst] {
        for path in file.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            library::check(path)?;
        }
    }
    let size = src.metadata()?.len();
    if dst.is_file() && matches(dst, hash, size)? {
        return Ok(());
    }
    let parent = dst.parent().context("Asset folder")?;
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    library::copy_local(src, &mut tmp, 2_u64 << 30)?;
    ensure!(matches(tmp.path(), hash, size)?, "Asset digest mismatch");
    tmp.persist(dst)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn legacy_asset_replaces_only_verified_data() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("asset");
        let dst = dir.path().join("legacy/target");
        std::fs::write(&src, b"abc")?;
        let hash = "a9993e364706816aba3e25717850c26c9cd0d89d";
        super::legacy_asset(&src, &dst, hash)?;
        std::fs::write(&src, b"def")?;
        assert!(super::legacy_asset(&src, &dst, "other").is_err());
        assert_eq!(std::fs::read(dst)?, b"abc");
        Ok(())
    }
    use super::*;
    use serde_json::json;
    #[tokio::test]
    #[ignore = "Downloads Mojang files into a temporary directory"]
    async fn era_install() -> Result<()> {
        verify_eras(&[
            ("1.0", 8),
            ("1.6.4", 8),
            ("1.12.2", 8),
            ("1.13.2", 8),
            ("1.17.1", 17),
            ("1.20.5", 21),
        ])
        .await
    }
    #[tokio::test]
    #[ignore = "Downloads additional Mojang versions into a temporary directory"]
    async fn other_eras() -> Result<()> {
        verify_eras(&[
            ("a1.2.6", 8),
            ("b1.7.3", 8),
            ("1.14 Pre-Release 4", 8),
            ("26.1", 25),
        ])
        .await
    }
    async fn verify_eras(cases: &[(&str, u64)]) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("Shared cache");
        let http = download::client()?;
        for &(id, major) in cases {
            let dir = temp.path().join(format!("Game {id}"));
            let game = prepare(|_| Ok(()), &http, &root, id, &dir)
                .await
                .with_context(|| format!("Preparing {id}"))?;
            assert_eq!(super::super::java::required(&game.meta), major);
            let prefs = crate::Preferences {
                game_dir: dir.to_string_lossy().into_owned(),
                version: id.into(),
                ..Default::default()
            };
            let cmd = super::super::java::launch(Path::new("java.exe"), &game, &root, &prefs)?;
            let args = cmd
                .as_std()
                .get_args()
                .map(|a| a.to_string_lossy())
                .collect::<Vec<_>>();
            assert!(args.iter().all(|a| !a.contains("${")));
            assert!(args.iter().any(|a| a == &dir.to_string_lossy()));
            if id == "1.0" || id == "1.6.4" {
                let assets = if id == "1.0" {
                    dir.join("resources")
                } else {
                    root.join("assets/virtual").join("legacy")
                };
                assert!(assets.is_dir(), "Missing assets {}", assets.display());
                assert!(
                    args.iter().any(|a| Path::new(a.as_ref()) == assets),
                    "{args:?}"
                );
            }
            println!("{id} Java {major} OK");
        }
        Ok(())
    }
    #[tokio::test]
    #[ignore = "Downloads Mojang files into a temporary directory"]
    async fn mojang_install() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("FoxyLauncher Test");
        let http = download::client()?;
        let id = "1.21.1";
        let game = prepare(
            |p| {
                if p % 10 == 0 {
                    println!("{p}%");
                }
                Ok(())
            },
            &http,
            &root,
            id,
            &root,
        )
        .await?;
        assert_eq!(game.meta["javaVersion"]["majorVersion"], 21);
        assert!(game.natives.join("lwjgl.dll").is_file());
        assert!(game.classpath.iter().all(|p| p.is_file()));
        let cmd = super::super::java::launch(
            Path::new("java.exe"),
            &game,
            &root,
            &crate::Preferences {
                nickname: "Steve".into(),
                version: id.into(),
                ..Default::default()
            },
        )?;
        let args = cmd
            .as_std()
            .get_args()
            .map(|s| s.to_string_lossy())
            .collect::<Vec<_>>();
        assert!(args.iter().all(|s| !s.contains("${")));
        assert!(args.iter().any(|s| s == "-cp"));
        assert!(args.windows(2).any(|p| p == ["--accessToken", "0"]));
        assert!(args.windows(2).any(|p| p == ["--username", "Steve"]));
        assert!(args.iter().any(|s| s == &root.to_string_lossy()));
        Ok(())
    }

    #[tokio::test]
    async fn fresh_manifest_skips_refresh_until_ttl() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("version_manifest_v2.json");
        fs::write(
            &path,
            br#"{"versions":[{"id":"1.21.1"},{"id":"../invalid"}]}"#,
        )?;
        assert!(manifest_fresh(&path));
        let list = versions(temp.path(), true).await?;
        assert_eq!(list, vec![json!({"id":"1.21.1"})]);
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(SystemTime::now() - MANIFEST_TTL - Duration::from_secs(1))?;
        assert!(!manifest_fresh(&path));
        assert_eq!(versions(temp.path(), false).await?, list);
        assert!(!manifest_fresh(&path));
        Ok(())
    }
    #[tokio::test]
    async fn restores_versions_without_network() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("version_manifest_v2.json");
        let valid = br#"{"versions":[{"id":"1.21.1"}]}"#;
        fs::write(&path, valid)?;
        assert_eq!(versions(root.path(), false).await?.len(), 1);
        fs::write(&path, b"{}")?;
        assert_eq!(versions(root.path(), false).await?[0]["id"], "1.21.1");
        assert_eq!(fs::read(path)?, valid);
        Ok(())
    }

    #[test]
    fn windows_rules() {
        assert!(allowed(
            &json!({"rules":[{"action":"allow"},{"action":"disallow","os":{"name":"osx"}}]})
        ));
        assert!(!allowed(
            &json!({"rules":[{"action":"allow"},{"action":"disallow","os":{"name":"windows"}}]})
        ));
        assert!(!allowed(
            &json!({"rules":[{"action":"allow","features":{"is_demo_user":true}}]})
        ));
        assert!(relative("../escape").is_err());
    }
}
