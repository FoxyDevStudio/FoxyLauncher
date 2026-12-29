use super::check;
use crate::Store;
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};
use tauri::State;
use zip::ZipArchive;

fn names(ids: &[String]) -> HashSet<String> {
    let mut names = HashSet::new();
    for id in ids {
        let Some(name) = id.strip_prefix("minecraft:") else {
            continue;
        };
        if name.is_empty()
            || name.len() > 128
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            continue;
        }
        if name == "grass_block" {
            names.extend(["grass_block_side", "grass_block_top", "dirt"].map(String::from));
            continue;
        }
        if name == "basalt" {
            names.extend(["basalt_side", "basalt_top"].map(String::from));
            continue;
        }
        names.insert(name.to_owned());
        if name.ends_with("_log") || name.ends_with("_stem") || name.ends_with("_pillar") {
            names.insert(format!("{name}_top"));
        }
    }
    names
}

fn read_png(jar: &mut ZipArchive<fs::File>, name: &str) -> Result<String> {
    let path = match name {
        "chest" => "entity/chest/normal".to_owned(),
        "trapped_chest" => "entity/chest/trapped".to_owned(),
        "item_redstone" | "item_repeater" | "item_comparator" | "item_hopper" => {
            format!("item/{}", &name[5..])
        }
        _ => format!("block/{name}"),
    };
    let entry = jar.by_name(&format!("assets/minecraft/textures/{path}.png"))?;
    ensure!(entry.size() <= 65536, "Oversized block texture");
    let mut bytes = Vec::new();
    entry.take(65537).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 65536 && bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "Invalid PNG"
    );
    let reader = png::Decoder::new(bytes.as_slice()).read_info()?;
    let info = reader.info();
    ensure!(
        if matches!(name, "chest" | "trapped_chest") {
            info.width == 64 && info.height == 64
        } else {
            info.width == 16 && (16..=2048).contains(&info.height) && info.height % 16 == 0
        },
        "Unexpected texture size"
    );
    Ok(STANDARD.encode(bytes))
}

#[derive(Default)]
struct TextureCache {
    jars: Vec<(PathBuf, SystemTime, u64)>,
    values: HashMap<String, Option<String>>,
    bytes: usize,
}

static TEXTURES: Mutex<Option<TextureCache>> = Mutex::new(None);

#[cfg(test)]
fn load(versions: &Path, ids: &[String]) -> Result<HashMap<String, String>> {
    load_for_version(versions, ids, "")
}

fn load_for_version(
    versions: &Path,
    ids: &[String],
    preferred: &str,
) -> Result<HashMap<String, String>> {
    let mut textures = HashMap::new();
    let mut pending = names(ids);
    if pending.is_empty() || !versions.is_dir() {
        return Ok(textures);
    }
    check(versions)?;
    let mut jars = Vec::new();
    for dir in fs::read_dir(versions)?.flatten() {
        let path = dir.path();
        if !path.is_dir() || check(&path).is_err() {
            continue;
        }
        let mut version = dir.file_name();
        version.push(".jar");
        for file in [path.join("client.jar"), path.join(version)] {
            if let Ok(info) = file.metadata() {
                if info.is_file() && check(&file).is_ok() {
                    jars.push((file, info.modified()?, info.len()));
                }
            }
        }
    }
    jars.sort_by_key(|(path, modified, _)| {
        let selected = path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|s| s == preferred);
        (!selected, std::cmp::Reverse(*modified))
    });
    if let Ok(mut guard) = TEXTURES.lock() {
        let cache = guard.get_or_insert_with(TextureCache::default);
        if cache.jars != jars {
            *cache = TextureCache {
                jars: jars.clone(),
                ..Default::default()
            };
        }
        pending.retain(|name| match cache.values.get(name) {
            Some(Some(value)) => {
                textures.insert(name.clone(), value.clone());
                false
            }
            Some(None) => false,
            None => true,
        });
    }
    if pending.is_empty() || jars.is_empty() {
        return Ok(textures);
    }
    let requested = pending.clone();
    let mut complete = true;
    for (file, _, _) in &jars {
        let Ok(file) = fs::File::open(file) else {
            complete = false;
            continue;
        };
        let Ok(mut jar) = ZipArchive::new(file) else {
            complete = false;
            continue;
        };
        pending.retain(|name| {
            let Ok(encoded) = read_png(&mut jar, name) else {
                return true;
            };
            textures.insert(name.clone(), encoded);
            false
        });
        if pending.is_empty() {
            break;
        }
    }
    // Keep small, validated PNGs and known misses. Never hold the lock during ZIP I/O.
    if let Ok(mut guard) = TEXTURES.lock() {
        if let Some(cache) = guard.as_mut().filter(|c| c.jars == jars) {
            for name in requested {
                let value = textures.get(&name);
                if (!complete && value.is_none()) || cache.values.contains_key(&name) {
                    continue;
                }
                let bytes = value.map_or(0, String::len);
                if cache.bytes + bytes > 8 * 1024 * 1024 || cache.values.len() >= 4096 {
                    cache.values.clear();
                    cache.bytes = 0;
                }
                cache.bytes += bytes;
                cache.values.insert(name, value.cloned());
            }
        }
    }
    Ok(textures)
}

#[tauri::command]
pub(crate) async fn get_block_textures(
    store: State<'_, Store>,
    block_ids: Vec<String>,
) -> crate::Result<HashMap<String, String>> {
    if block_ids.len() > 4096 {
        return Err("Too many block IDs".into());
    }
    let versions = store.minecraft.join("versions");
    let preferred = store.lock()?.profile.prefs.version.clone();
    tokio::task::spawn_blocking(move || load_for_version(&versions, &block_ids, &preferred))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn changing_active_version_selects_the_right_texture() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        for (version, value) in [("old", 0), ("new", 255)] {
            let folder = tmp.path().join(version);
            fs::create_dir(&folder)?;
            let mut zip = zip::ZipWriter::new(fs::File::create(folder.join("client.jar"))?);
            zip.start_file(
                "assets/minecraft/textures/block/stone.png",
                zip::write::SimpleFileOptions::default(),
            )?;
            png::Encoder::new(&mut zip, 16, 16)
                .write_header()?
                .write_image_data(&[value; 256])?;
            zip.finish()?;
        }
        let read = |version| load_for_version(tmp.path(), &["minecraft:stone".into()], version);
        let old = read("old")?;
        let new = read("new")?;
        assert_ne!(old["stone"], new["stone"]);
        assert_eq!(old, read("old")?);
        Ok(())
    }

    #[test]
    fn missing_and_local_jars() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ids = [
            "minecraft:grass_block",
            "minecraft:glass",
            "other:glass",
            "minecraft:../invalid",
        ]
        .map(String::from);
        assert!(load(dir.path(), &ids)?.is_empty());
        assert!(!names(&ids).contains("../invalid"));
        let version = dir.path().join("test");
        fs::create_dir(&version)?;
        fs::write(version.join("client.jar"), b"broken")?;
        let mut zip = zip::ZipWriter::new(fs::File::create(version.join("test.jar"))?);
        let mut png = Vec::new();
        png::Encoder::new(&mut png, 16, 16)
            .write_header()?
            .write_image_data(&[42; 256])?;
        for name in [
            "grass_block_side",
            "grass_block_top",
            "dirt",
            "glass",
            "unused",
        ] {
            zip.start_file(
                format!("assets/minecraft/textures/block/{name}.png"),
                zip::write::SimpleFileOptions::default(),
            )?;
            zip.write_all(&png)?;
        }
        zip.finish()?;
        let result = load(dir.path(), &ids)?;
        assert_eq!(result.len(), 4);
        assert_eq!(STANDARD.decode(&result["grass_block_top"])?, png);
        assert_eq!(load(dir.path(), &ids)?, result);
        fs::write(version.join("test.jar"), b"replaced")?;
        assert!(load(dir.path(), &ids)?.is_empty());
        Ok(())
    }

    #[test]
    #[ignore = "Requires a local vanilla client"]
    fn local_client() -> Result<()> {
        let root = crate::minecraft_dir(std::path::Path::new(&std::env::var("APPDATA")?))?
            .join("versions");
        let ids = [
            "oak_planks",
            "glass",
            "stone_bricks",
            "blue_wool",
            "grass_block",
            "cobblestone",
            "chest",
            "trapped_chest",
            "item_repeater",
            "redstone_dust_line0",
            "magma",
        ]
        .map(|name| format!("minecraft:{name}"));
        let result = load(&root, &ids)?;
        for name in [
            "oak_planks",
            "glass",
            "stone_bricks",
            "blue_wool",
            "grass_block_top",
            "grass_block_side",
            "dirt",
            "cobblestone",
            "chest",
            "trapped_chest",
            "item_repeater",
            "redstone_dust_line0",
            "magma",
        ] {
            assert!(result.contains_key(name), "{name}");
        }
        Ok(())
    }
}
