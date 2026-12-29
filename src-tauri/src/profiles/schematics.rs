pub(crate) mod catalog;
pub(crate) mod materials;
pub(crate) mod textures;

use super::library::{check, instance_child};
use crate::{game::mods::safe_path, Store};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};
use tauri::State;
use tokio::task::spawn_blocking;

const EXTENSIONS: [&str; 4] = ["litematic", "schem", "schematic", "nbt"];

#[derive(Serialize)]
pub(crate) struct Schematic {
    filename: String,
    size: u64,
    modified: u64,
    metadata: Option<Metadata>,
}

#[derive(Serialize)]
pub(crate) struct Listing {
    items: Vec<Schematic>,
    installed: Vec<(String, String)>,
}

#[derive(Clone)]
struct Cached {
    modified: SystemTime,
    size: u64,
    metadata: Option<Metadata>,
    digest: Option<String>,
}

// Only presentation data is cached. Import, preview and installation validate the source again.
static METADATA: Mutex<BTreeMap<PathBuf, Cached>> = Mutex::new(BTreeMap::new());

fn invalidate(path: &Path) {
    if let Ok(mut cache) = METADATA.lock() {
        cache.remove(path);
    }
}

fn inspect(path: &Path, info: &fs::Metadata, tracked: bool) -> Result<Cached> {
    let modified = info.modified()?;
    // A copied file can retain both the size and timestamp of the original.
    // Only files referenced by installation receipts need a fresh checksum.
    let digest = if tracked && info.len() <= catalog::MAX_FILE {
        file_digest(path, info.len()).ok()
    } else {
        None
    };
    if let Ok(cache) = METADATA.lock() {
        if let Some(item) = cache.get(path) {
            if item.size == info.len() && item.modified == modified && item.digest == digest {
                return Ok(item.clone());
            }
        }
    }
    let mut item = Cached {
        size: info.len(),
        modified,
        metadata: None,
        digest,
    };
    if path
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("litematic"))
    {
        item.metadata = metadata(path).ok();
    }
    if item.metadata.as_ref().is_some_and(|m| {
        m.name.as_ref().map_or(0, String::len) + m.author.as_ref().map_or(0, String::len) > 4096
    }) {
        return Ok(item);
    }
    if let Ok(mut cache) = METADATA.lock() {
        if cache.len() >= 2048 {
            cache.clear();
        }
        cache.insert(path.to_owned(), item.clone());
    }
    Ok(item)
}

fn file_digest(path: &Path, size: u64) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut file = fs::File::open(path)?.take(size + 1);
    let mut hash = Sha256::new();
    anyhow::ensure!(
        std::io::copy(&mut file, &mut hash)? == size,
        "Schematic changed"
    );
    Ok(format!("{:x}", hash.finalize()))
}

#[derive(Deserialize)]
struct Document {
    #[serde(rename = "Metadata")]
    metadata: Metadata,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all(deserialize = "PascalCase"))]
struct Metadata {
    name: Option<String>,
    author: Option<String>,
    enclosing_size: Option<Dimensions>,
    total_blocks: Option<i64>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Dimensions {
    #[serde(alias = "X")]
    x: i32,
    #[serde(alias = "Y")]
    y: i32,
    #[serde(alias = "Z")]
    z: i32,
}

fn metadata(path: &Path) -> Result<Metadata> {
    let mut bytes = Vec::new();
    flate2::read::GzDecoder::new(fs::File::open(path)?)
        .take(16 * 1024 * 1024)
        .read_to_end(&mut bytes)?;
    Ok(fastnbt::from_bytes::<Document>(&bytes)?.metadata)
}

fn filename(name: &str) -> Result<&str> {
    ensure!(!name.contains(['/', '\\']), "Invalid schematic name");
    let ext = safe_path(name)?
        .extension()
        .and_then(|s| s.to_str())
        .context("Missing extension")?;
    ensure!(
        EXTENSIONS.iter().any(|s| ext.eq_ignore_ascii_case(s)),
        "Unsupported schematic: {name}"
    );
    Ok(name)
}

pub(crate) fn folder(root: &Path, id: &str) -> Result<PathBuf> {
    let dir = instance_child(root, id, "schematics")?;
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn scan(dir: &Path) -> Result<Listing> {
    let receipts = catalog::receipts(dir)?;
    let tracked: HashSet<_> = receipts
        .iter()
        .flat_map(|r| r.files.iter().map(|f| &f.name))
        .collect();
    let mut digests = BTreeMap::new();
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if filename(&name).is_err() {
            continue;
        }
        let Ok(info) = entry.metadata() else { continue };
        if !info.is_file() || check(&entry.path()).is_err() {
            continue;
        }
        let item = inspect(&entry.path(), &info, tracked.contains(&name))?;
        if let Some(digest) = item.digest {
            digests.insert(name.clone(), digest);
        }
        files.push(Schematic {
            filename: name,
            size: info.len(),
            modified: info
                .modified()?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            metadata: item.metadata,
        });
    }
    files.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then(a.filename.cmp(&b.filename))
    });
    let installed = receipts
        .into_iter()
        .filter(|r| {
            !r.files.is_empty()
                && r.files
                    .iter()
                    .all(|f| digests.get(&f.name) == Some(&f.sha256))
        })
        .map(|r| (r.url, r.hash))
        .collect();
    Ok(Listing {
        items: files,
        installed,
    })
}

fn regular_file(path: &Path) -> Result<()> {
    check(path)?;
    ensure!(path.is_file(), "Expected a regular schematic file");
    Ok(())
}

fn copy_file(source: &Path, dir: &Path) -> Result<bool> {
    let Some(name) = source.file_name().and_then(|s| s.to_str()) else {
        return Ok(false);
    };
    if !source.is_absolute() || filename(name).is_err() {
        return Ok(false);
    }
    let dest = dir.join(name);
    regular_file(source)?;
    if dest.try_exists()? {
        return Ok(false);
    }
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    super::library::copy_local(source, &mut temp, 512 << 20)?;
    temp.persist_noclobber(&dest)?;
    invalidate(&dest);
    Ok(true)
}

#[tauri::command]
pub(crate) async fn list_schematics(
    store: State<'_, Store>,
    instance_id: String,
) -> crate::Result<Listing> {
    let root = store.minecraft.clone();
    spawn_blocking(move || scan(&folder(&root, &instance_id)?))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

async fn change<T: Send + 'static>(
    store: &Store,
    id: String,
    action: impl FnOnce(&Path, &Path) -> Result<T> + Send + 'static,
) -> crate::Result<T> {
    {
        let mut state = store.lock()?;
        if state.busy || state.profile.prefs.instance != id {
            return Err("Profile busy or changed".into());
        }
        state.busy = true;
    }
    let root = store.minecraft.clone();
    let result = spawn_blocking(move || action(&root, &folder(&root, &id)?)).await;
    store.lock()?.busy = false;
    result
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub(crate) async fn import_schematic(
    window: tauri::Window,
    grants: State<'_, super::drops::Grants>,
    store: State<'_, Store>,
    instance_id: String,
    file_paths: Option<Vec<PathBuf>>,
) -> crate::Result<(usize, usize)> {
    if let Some(paths) = &file_paths {
        if store.lock()?.profile.prefs.instance != instance_id {
            return Err("Profile changed".into());
        }
        for path in paths {
            grants.take(window.label(), path, &instance_id, "schematic")?;
        }
    }
    change(&store, instance_id, move |_, dir| {
        let paths = file_paths
            .or_else(|| {
                rfd::FileDialog::new()
                    .add_filter("Litematica", &EXTENSIONS)
                    .pick_files()
            })
            .unwrap_or_default();
        ensure!(paths.len() <= 1024, "Too many schematics");
        let mut total = 0_u64;
        for path in &paths {
            total = total.saturating_add(path.symlink_metadata()?.len());
            ensure!(total <= 4_u64 << 30, "Schematic import too large");
        }
        super::library::ensure_disk_headroom(dir, total)?;
        let mut imported = 0;
        for path in &paths {
            if copy_file(path, dir)? {
                imported += 1;
            }
        }
        Ok((imported, paths.len() - imported))
    })
    .await
}

#[tauri::command]
pub(crate) async fn copy_schematic_to_instance(
    store: State<'_, Store>,
    from_id: String,
    to_id: String,
    filename: String,
) -> crate::Result<bool> {
    change(&store, from_id, move |root, dir| {
        let dest = folder(root, &to_id)?;
        ensure!(dir != dest, "Select another instance");
        copy_file(&dir.join(self::filename(&filename)?), &dest)
    })
    .await
}

#[tauri::command]
pub(crate) async fn delete_schematic(
    store: State<'_, Store>,
    instance_id: String,
    filename: String,
) -> crate::Result<()> {
    change(&store, instance_id, move |_, dir| {
        let path = dir.join(self::filename(&filename)?);
        regular_file(&path)?;
        fs::remove_file(&path)?;
        invalidate(&path);
        Ok(())
    })
    .await
}

#[tauri::command]
pub(crate) fn open_schematics_folder(
    store: State<'_, Store>,
    instance_id: String,
) -> crate::Result<()> {
    let dir = folder(&store.minecraft, &instance_id).map_err(|e| e.to_string())?;
    let root = std::env::var_os("SystemRoot").ok_or("Missing Windows root")?;
    std::process::Command::new(PathBuf::from(root).join("explorer.exe"))
        .arg(dir)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;
    use uuid::Uuid;

    #[test]
    fn schematic_metadata_and_fallback() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let nbt = serde_json::json!({
            "Metadata": {
                "Name":"Лисья нора", "Author":"Fox",
                "EnclosingSize":{"x":12, "y":5, "z":8}, "TotalBlocks":127,
            },
            "Regions": {"base":{"Position":{"x":0,"y":0,"z":0}}}
        });
        let mut writer = GzEncoder::new(
            fs::File::create(dir.join("fox.LITEMATIC"))?,
            Compression::fast(),
        );
        writer.write_all(&fastnbt::to_bytes(&nbt)?)?;
        writer.finish()?;
        for name in [
            "bad.litematic",
            "a.schem",
            "b.SCHEMATIC",
            "c.nbt",
            "bogus.nbt.jar",
        ] {
            fs::write(dir.join(name), b"bad")?;
        }
        fs::create_dir(dir.join("folder.nbt"))?;
        let rows = scan(dir)?.items;
        assert_eq!(rows.len(), 5);
        assert!(rows.iter().all(|row| row.modified > 0));
        let bad = rows
            .iter()
            .find(|row| row.filename == "bad.litematic")
            .unwrap();
        assert!(bad.metadata.is_none());
        assert_eq!(bad.size, 3);
        let row = rows.iter().find(|r| r.filename == "fox.LITEMATIC").unwrap();
        let payload = serde_json::to_value(row)?;
        assert_eq!(payload["metadata"]["enclosing_size"]["z"], 8);
        let data = row.metadata.as_ref().unwrap();
        assert_eq!(data.name.as_deref(), Some("Лисья нора"));
        assert_eq!(data.author.as_deref(), Some("Fox"));
        let dims = data.enclosing_size.as_ref().unwrap();
        assert_eq!((dims.x, dims.y, dims.z), (12, 5, 8));
        assert_eq!(data.total_blocks, Some(127));
        let path = dir.join("fox.LITEMATIC");
        let again = scan(dir)?;
        assert!(again
            .items
            .iter()
            .any(|r| r.filename == "fox.LITEMATIC" && r.metadata.is_some()));
        fs::write(&path, b"changed")?;
        let changed = scan(dir)?;
        assert!(changed
            .items
            .iter()
            .any(|r| r.filename == "fox.LITEMATIC" && r.metadata.is_none()));
        invalidate(&path);
        assert!(!METADATA.lock().unwrap().contains_key(&path));
        Ok(())
    }

    #[test]
    fn schematic_isolation_and_conflicts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let a = Uuid::new_v4().to_string();
        let b = Uuid::new_v4().to_string();
        for id in [&a, &b] {
            fs::create_dir_all(root.join("instances").join(id))?;
        }
        let from = folder(root, &a)?;
        let to = folder(root, &b)?;
        let path = root.join("build.schem");
        fs::write(&path, b"first")?;
        assert!(copy_file(&path, &from)?);
        assert!(scan(&to)?.items.is_empty());
        assert!(copy_file(&from.join("build.schem"), &to)?);
        fs::write(&path, b"second")?;
        assert!(!copy_file(&path, &to)?);
        assert_eq!(fs::read(to.join("build.schem"))?, b"first");
        assert!(folder(root, "..").is_err());
        for bad in [
            "../one.schem",
            r"..\one.nbt",
            "x:one.litematic",
            "con.nbt",
            "one.jar",
        ] {
            assert!(filename(bad).is_err());
        }
        Ok(())
    }
}
