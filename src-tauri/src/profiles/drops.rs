use super::{
    library::{check, instance_child},
    packs,
};
use crate::{
    archive,
    game::{download, mods},
    Store,
};
use anyhow::{ensure, Context, Result};
use sha1::{Digest, Sha1};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};
use std::{sync::Mutex, time::Instant};
use tauri::{AppHandle, Manager, State};
use tokio::task::spawn_blocking;

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum Preview {
    External,
    Mod,
    Schematic,
    Unsupported,
    Pack { name: String },
    Skin { bytes: Vec<u8> },
    Zip { target: &'static str },
}

fn source(path: &Path) -> Result<(&str, String)> {
    check(path)?;
    ensure!(path.is_absolute() && path.is_file(), "Invalid file");
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("Invalid name")?;
    mods::safe_path(name)?;
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .context("Missing extension")?
        .to_ascii_lowercase();
    Ok((name, ext))
}

fn inspect(path: &Path) -> Result<Preview> {
    if path.is_dir() {
        check(path)?;
        ensure!(path.is_absolute(), "Invalid folder");
        return Ok(
            if path.join("mmc-pack.json").is_file() || path.join("instance.cfg").is_file() {
                Preview::External
            } else {
                Preview::Unsupported
            },
        );
    }
    if path.extension().is_none() {
        return Ok(Preview::Unsupported);
    }
    match source(path)?.1.as_str() {
        "jar" => Ok(Preview::Mod),
        "litematic" | "schem" | "schematic" | "nbt" => Ok(Preview::Schematic),
        "png" => {
            let mut bytes = Vec::new();
            fs::File::open(path)?
                .take(1048577)
                .read_to_end(&mut bytes)?;
            crate::validate_skin_size(&bytes, true).map_err(anyhow::Error::msg)?;
            Ok(Preview::Skin { bytes })
        }
        "zip" => Ok(match archive::check_zip(path)? {
            archive::ZipKind::External(_) => Preview::External,
            archive::ZipKind::Content(target) => Preview::Zip { target },
        }),
        "mrpack" | "foxpack" => {
            let mut zip = zip::ZipArchive::new(fs::File::open(path)?)?;
            let mr = zip.index_for_name("modrinth.index.json").is_some();
            let file = zip.by_name(if mr {
                "modrinth.index.json"
            } else {
                "instance.json"
            })?;
            let limit = 8 * 1024 * 1024;
            ensure!(file.size() <= limit, "Oversized metadata");
            let data: serde_json::Value = serde_json::from_reader(file.take(limit))?;
            let name = data["name"].as_str().context("Missing name")?;
            let name = if mr {
                name.trim().chars().take(48).collect()
            } else {
                name.to_owned()
            };
            ensure!(
                !name.trim().is_empty() && name.chars().count() <= 48,
                "Invalid name"
            );
            Ok(Preview::Pack { name })
        }
        _ => Ok(Preview::Unsupported),
    }
}

struct Grant {
    instance: String,
    action: &'static str,
    issued: Instant,
    size: u64,
    modified: std::time::SystemTime,
}

#[derive(Default)]
pub(crate) struct Grants(Mutex<BTreeMap<PathBuf, Grant>>);

impl Grants {
    pub(super) fn issue(&self, path: &Path, instance: &str, action: &'static str) {
        let Ok(meta) = path.symlink_metadata() else {
            return;
        };
        let Ok(modified) = meta.modified() else {
            return;
        };
        if let Ok(mut grants) = self.0.lock() {
            grants.retain(|_, g| g.issued.elapsed() < Duration::from_secs(180));
            if grants.len() < 512 {
                grants.insert(
                    path.to_owned(),
                    Grant {
                        instance: instance.to_owned(),
                        action,
                        issued: Instant::now(),
                        size: meta.len(),
                        modified,
                    },
                );
            }
        }
    }

    pub(super) fn take(
        &self,
        window: &str,
        path: &Path,
        instance: &str,
        action: &str,
    ) -> crate::Result<()> {
        if window != "main" {
            return Err("Wrong window".into());
        }
        let grant = self
            .0
            .lock()
            .map_err(|_| "Drop lock")?
            .remove(path)
            .ok_or("Select the file again")?;
        if grant.instance != instance
            || grant.issued.elapsed() >= Duration::from_secs(180)
            || !(grant.action == action
                || (grant.action == "zip" && matches!(action, "shader" | "resourcepack")))
            || !path
                .symlink_metadata()
                .is_ok_and(|m| m.len() == grant.size && m.modified().ok() == Some(grant.modified))
        {
            return Err("Selection expired or changed".into());
        }
        Ok(())
    }
}

pub(crate) fn dropped(app: &AppHandle, window: &str, paths: &[PathBuf]) {
    if window != "main" {
        return;
    }
    let Some(store) = app.try_state::<Store>() else {
        return;
    };
    let Ok(state) = store.lock() else { return };
    let instance = state.profile.prefs.instance.clone();
    drop(state);
    let grants = app.state::<Grants>();
    for path in paths.iter().take(128) {
        grants.issue(path, &instance, "inspect");
    }
}

#[tauri::command]
pub(crate) async fn inspect_drop(
    window: tauri::Window,
    store: State<'_, Store>,
    grants: State<'_, Grants>,
    path: PathBuf,
) -> crate::Result<Preview> {
    let instance = store.lock()?.profile.prefs.instance.clone();
    grants.take(window.label(), &path, &instance, "inspect")?;
    let file = path.clone();
    let preview = spawn_blocking(move || inspect(&file))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let action = match &preview {
        Preview::Pack { .. } => "pack",
        Preview::External => "external",
        Preview::Schematic => "schematic",
        Preview::Mod => "mod",
        Preview::Zip { target: "unknown" } => "zip",
        Preview::Zip { target } => target,
        _ => return Ok(preview),
    };
    grants.issue(&path, &instance, action);
    Ok(preview)
}

fn copy_content(
    root: &Path,
    instance: &str,
    path: &Path,
    target: &str,
    identify: bool,
) -> Result<Option<String>> {
    let (name, ext) = source(path)?;
    let folder = match (ext.as_str(), target) {
        ("jar", "mod") => "mods",
        ("zip", "shader") => "shaderpacks",
        ("zip", "resourcepack") => "resourcepacks",
        _ => anyhow::bail!("Invalid destination"),
    };
    let dir = instance_child(root, instance, folder)?;
    fs::create_dir_all(&dir)?;
    let dest = dir.join(name);
    check(&dest)?;
    ensure!(
        !dest.try_exists()?
            && !(target == "mod" && dir.join(format!("{name}.disabled")).try_exists()?),
        "File already exists"
    );
    let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
    super::library::copy_local(path, &mut temp, 2_u64 << 30)?;
    let hash = if target == "mod" {
        let jar = zip::ZipArchive::new(fs::File::open(temp.path())?)?;
        ensure!(!jar.is_empty(), "Empty JAR");
        if identify {
            let mut hash = Sha1::new();
            io::copy(&mut fs::File::open(temp.path())?, &mut hash)?;
            Some(format!("{:x}", hash.finalize()))
        } else {
            None
        }
    } else {
        ensure!(
            matches!(archive::check_zip(temp.path())?, archive::ZipKind::Content(kind) if kind == "unknown" || kind == target),
            "ZIP contents changed"
        );
        None
    };
    temp.persist_noclobber(dest)?;
    Ok(hash)
}

async fn metadata(hash: String) -> Option<String> {
    let client = download::client().ok()?;
    let hashes = BTreeMap::from([(String::new(), hash.clone())]);
    let found = tokio::time::timeout(
        Duration::from_secs(4),
        mods::compat::lookup(&client, &hashes),
    )
    .await
    .ok()?
    .ok()?;
    Some(found.get(&hash)?["name"].as_str()?.to_owned())
}

#[tauri::command]
pub(crate) async fn install_drop(
    window: tauri::Window,
    store: State<'_, Store>,
    path: PathBuf,
    instance: String,
    target: String,
    pack_name: Option<String>,
    identify: Option<bool>,
) -> crate::Result<Option<String>> {
    window
        .state::<Grants>()
        .take(window.label(), &path, &instance, &target)?;
    {
        let mut state = store.lock()?;
        if state.busy
            || state.profile.prefs.instance != instance
            || (target != "pack" && instance.is_empty())
        {
            return Err("Profile busy or changed".into());
        }
        state.busy = true;
    }
    let result: Result<Option<String>> = async {
        if target == "pack" {
            ensure!(
                matches!(source(&path)?.1.as_str(), "mrpack" | "foxpack") && pack_name.is_some(),
                "Invalid pack"
            );
            packs::import_confirmed(window.app_handle(), &store, path, pack_name).await?;
            return Ok(None);
        }
        let root = store.minecraft.clone();
        let hash = spawn_blocking(move || {
            copy_content(&root, &instance, &path, &target, identify == Some(true))
        })
        .await??;
        Ok(hash)
    }
    .await;
    store.lock()?.busy = false;
    match result.map_err(|e| format!("{e:#}"))? {
        Some(hash) => Ok(metadata(hash).await),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn local_jar_install_never_returns_a_lookup_hash() -> Result<()> {
        let d = tempfile::tempdir()?;
        let jar = d.path().join("synthetic.jar");
        let mut zip = zip::ZipWriter::new(fs::File::create(&jar)?);
        zip.start_file("fixture.txt", zip::write::SimpleFileOptions::default())?;
        zip.finish()?;
        for consent in [false, true] {
            let id = uuid::Uuid::new_v4().to_string();
            fs::create_dir_all(d.path().join("instances").join(&id))?;
            let hash = copy_content(d.path(), &id, &jar, "mod", consent)?;
            assert_eq!(hash.is_some(), consent);
        }
        Ok(())
    }

    #[test]
    fn drop_is_scoped_expires_and_cannot_be_replayed() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let p = file.path();
        let g = Grants::default();
        assert!(g.take("main", p, "a", "mod").is_err());
        g.issue(p, "a", "mod");
        assert!(g.take("other", p, "a", "mod").is_err());
        assert!(g.take("main", p, "b", "mod").is_err());
        g.issue(p, "a", "mod");
        assert!(g.take("main", p, "a", "pack").is_err());
        g.issue(p, "a", "mod");
        g.0.lock().unwrap().get_mut(p).unwrap().issued -= Duration::from_secs(181);
        assert!(g.take("main", p, "a", "mod").is_err());
        g.issue(p, "a", "mod");
        assert!(g.take("main", p, "a", "mod").is_ok());
        assert!(g.take("main", p, "a", "mod").is_err());
        g.issue(p, "a", "mod");
        fs::write(p, b"changed")?;
        assert!(g.take("main", p, "a", "mod").is_err());
        Ok(())
    }

    #[test]
    fn routing_and_archive_safety() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.ZIP");
        fs::write(dir.path().join("instance.cfg"), "name=Forest")?;
        assert!(matches!(inspect(dir.path())?, Preview::External));
        for (entries, expected) in [
            (vec!["pack.mcmeta", "mmc-pack.json"], "external"),
            (vec!["One/instance.cfg", "shaders/main.fsh"], "external"),
            (vec!["One/Two/mmc-pack.json", "pack.mcmeta"], "resourcepack"),
            (vec!["instance.cfg", "../outside"], "reject"),
            (vec!["One/mmc-pack.json", "One/run.exe"], "reject"),
            (vec!["One/mmc-pack.json", "Two/instance.cfg"], "reject"),
            (vec!["shaders/main.fsh"], "shader"),
            (vec!["pack.mcmeta"], "resourcepack"),
            (vec!["shaders/main.fsh", "pack.mcmeta"], "unknown"),
            (vec!["readme.txt"], "unknown"),
            (vec!["pack.mcmeta", "../outside"], "reject"),
            (vec!["shaders/main.fsh", "run.EXE"], "reject"),
        ] {
            let mut zip = zip::ZipWriter::new(fs::File::create(&path)?);
            for name in entries {
                zip.start_file(name, zip::write::SimpleFileOptions::default())?;
                zip.write_all(b"test")?;
            }
            zip.finish()?;
            if expected == "reject" {
                assert!(inspect(&path).is_err());
            } else if expected == "external" {
                assert!(matches!(inspect(&path)?, Preview::External));
            } else {
                assert!(matches!(inspect(&path)?, Preview::Zip{target} if target==expected));
            }
        }
        Ok(())
    }
}
