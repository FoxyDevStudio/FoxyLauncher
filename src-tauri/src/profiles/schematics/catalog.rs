mod sources;

use super::{change, check, filename, materials};
use crate::{game::mods::litematica::needs_litematica, Store};
use anyhow::{ensure, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use std::{
    collections::{HashSet, VecDeque},
    fs,
    io::{Cursor, Read, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tauri::State;
use zip::ZipArchive;

pub(crate) const MAX_FILE: u64 = 32 * 1024 * 1024;

#[derive(Clone, Serialize)]
pub(crate) struct Build {
    title: String,
    author: String,
    preview: String,
    url: String,
    filename: String,
    files: Vec<String>,
    hash: String,
}

#[derive(Serialize)]
pub(crate) struct Page {
    hits: Vec<Build>,
    has_more: bool,
}

#[derive(Serialize)]
pub(crate) struct Installation {
    needs_litematica: bool,
    renamed: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct InstalledFile {
    member: String,
    pub name: String,
    pub sha256: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Receipt {
    pub url: String,
    pub hash: String,
    pub files: Vec<InstalledFile>,
}

const INDEX: &str = ".foxy-catalog.json";

pub(super) fn receipts(dir: &Path) -> Result<Vec<Receipt>> {
    Ok(
        crate::recovery::load(&dir.join(INDEX), |bytes| Ok(serde_json::from_slice(bytes)?))?
            .unwrap_or_default(),
    )
}

struct CachedDownload {
    created: Instant,
    url: String,
    hash: String,
    bytes: Arc<tokio::sync::OnceCell<Arc<Vec<u8>>>>,
}

// Only server-provided URLs and digests from a recent search may reach the downloader.
#[derive(Default)]
pub(crate) struct Catalog {
    recent: Mutex<VecDeque<Build>>,
    downloads: Mutex<VecDeque<CachedDownload>>,
    search: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl Catalog {
    fn find(&self, url: &str, hash: &str) -> crate::Result<Build> {
        self.recent
            .lock()
            .map_err(|e| e.to_string())?
            .iter()
            .rev()
            .find(|b| b.url == url && b.hash == hash)
            .cloned()
            .ok_or_else(|| "catalog_expired".into())
    }

    async fn data(&self, build: &Build) -> Result<Arc<Vec<u8>>> {
        let cell = {
            let mut downloads = self
                .downloads
                .lock()
                .map_err(|_| anyhow::anyhow!("Catalog lock"))?;
            downloads.retain(|d| d.created.elapsed() < Duration::from_secs(300));
            if let Some(d) = downloads
                .iter()
                .find(|d| d.url == build.url && d.hash == build.hash)
            {
                d.bytes.clone()
            } else {
                // At most two verified payloads (64 MiB total), shared between preview and install.
                if downloads.len() >= 2 {
                    downloads.pop_front();
                }
                let bytes = Arc::new(tokio::sync::OnceCell::new());
                downloads.push_back(CachedDownload {
                    created: Instant::now(),
                    url: build.url.clone(),
                    hash: build.hash.clone(),
                    bytes: bytes.clone(),
                });
                bytes
            }
        };
        let data = cell
            .get_or_try_init(|| async { download(&client()?, build).await.map(Arc::new) })
            .await?;
        Ok(data.clone())
    }
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent("FoxyLauncher/0.1 (schematics catalog)")
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()?)
}

async fn download(http: &Client, build: &Build) -> Result<Vec<u8>> {
    let mut response = http.get(&build.url).send().await?.error_for_status()?;
    ensure!(
        response.status().is_success() && response.content_length().unwrap_or_default() <= MAX_FILE,
        "Invalid download"
    );
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            data.len() + chunk.len() <= MAX_FILE as usize,
            "Schematic is too large"
        );
        data.extend_from_slice(&chunk);
    }
    let digest = if build.hash.len() == 64 {
        format!("{:x}", Sha256::digest(&data))
    } else {
        format!("{:x}", Sha512::digest(&data))
    };
    ensure!(digest == build.hash, "Schematic checksum mismatch");
    Ok(data)
}

fn nbt(data: &[u8]) -> Result<()> {
    let mut decoded = Vec::new();
    let data = if data.starts_with(&[0x1f, 0x8b]) {
        flate2::read::GzDecoder::new(data)
            .take(4 * MAX_FILE + 1)
            .read_to_end(&mut decoded)?;
        ensure!(decoded.len() as u64 <= 4 * MAX_FILE, "NBT too large");
        decoded.as_slice()
    } else {
        data
    };
    ensure!(data.first() == Some(&10), "Invalid NBT header");
    fastnbt::from_bytes::<serde::de::IgnoredAny>(data)?;
    Ok(())
}

// Flatten only supported regular files. Never pass an archive path to the filesystem.
fn unpack(data: &[u8], mut emit: impl FnMut(&str, &[u8]) -> Result<()>) -> Result<Vec<String>> {
    let mut archive = ZipArchive::new(Cursor::new(data))?;
    ensure!(archive.len() <= 1024, "Too many ZIP entries");
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    let mut total = 0;
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        let raw = crate::archive::entry_name(&entry)?;
        if !entry.is_file() {
            continue;
        }
        let name = raw.rsplit('/').next().context("Missing name")?;
        if filename(name).is_err() {
            continue;
        }
        let (stem, ext) = name.rsplit_once('.').context("Missing extension")?;
        let mut output = name.to_owned();
        let mut index = 1;
        while !seen.insert(output.to_lowercase()) {
            index += 1;
            output = format!("{stem}-{index}.{ext}");
        }
        let mut bytes = Vec::new();
        ensure!(entry.size() <= MAX_FILE, "ZIP entry too large");
        entry.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
        total += bytes.len() as u64;
        ensure!(
            bytes.len() as u64 <= MAX_FILE && total <= 4 * MAX_FILE,
            "ZIP too large"
        );
        nbt(&bytes)?;
        emit(&output, &bytes)?;
        names.push(output);
    }
    ensure!(!names.is_empty(), "No schematics in ZIP");
    Ok(names)
}

pub(crate) fn save(dir: &Path, source: &str, data: &[u8]) -> Result<()> {
    save_files(dir, source, data, false).map(|_| ())
}

fn save_files(dir: &Path, source: &str, data: &[u8], rename: bool) -> Result<Vec<InstalledFile>> {
    let mut staged = Vec::new();
    let mut written = Vec::new();
    let mut reserved = HashSet::new();
    let mut stage = |name: &str, bytes: &[u8]| -> Result<()> {
        let (stem, ext) = filename(name)?
            .rsplit_once('.')
            .context("Missing extension")?;
        let mut output = name.to_owned();
        for suffix in 2..=10_000 {
            let dest = crate::archive::destination(dir, filename(&output)?)?;
            check(&dest)?;
            if !reserved.contains(&output.to_lowercase()) {
                if !dest.try_exists()? {
                    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
                    temp.write_all(bytes)?;
                    staged.push((temp, dest));
                    break;
                }
                if dest.is_file()
                    && dest.metadata()?.len() == bytes.len() as u64
                    && fs::read(&dest)? == bytes
                {
                    break;
                }
            }
            ensure!(rename && suffix < 10_000, "schematic_exists");
            output = format!("{stem}-{suffix}.{ext}");
        }
        reserved.insert(output.to_lowercase());
        written.push(InstalledFile {
            member: name.into(),
            name: output,
            sha256: format!("{:x}", Sha256::digest(bytes)),
        });
        Ok(())
    };
    if source.to_ascii_lowercase().ends_with(".zip") {
        unpack(data, &mut stage)?;
    } else {
        nbt(data)?;
        stage(source, data)?;
    }
    for (file, dest) in staged {
        file.persist_noclobber(&dest)?;
        super::invalidate(&dest);
    }
    Ok(written)
}

fn record_install(dir: &Path, build: &Build, data: &[u8], rename: bool) -> Result<Vec<String>> {
    let mut index = receipts(dir)?;
    let files = save_files(dir, &build.filename, data, rename)?;
    let renamed = files
        .iter()
        .filter(|f| f.name != f.member)
        .map(|f| f.name.clone())
        .collect();
    index.retain(|r| r.url != build.url || r.hash != build.hash);
    index.push(Receipt {
        url: build.url.clone(),
        hash: build.hash.clone(),
        files,
    });
    crate::recovery::save(&dir.join(INDEX), &serde_json::to_vec(&index)?)?;
    Ok(renamed)
}

#[tauri::command]
pub(crate) async fn search_schematics_catalog(
    catalog: State<'_, Catalog>,
    query: String,
    category: String,
    page: u32,
) -> crate::Result<Page> {
    let (tx, cancelled) = tokio::sync::oneshot::channel();
    *catalog.search.lock().map_err(|e| e.to_string())? = Some(tx);
    let result = tokio::select! {
        biased;
        _ = cancelled => return Err("search_cancelled".into()),
        result = sources::search(&query, &category, page) => result.map_err(|e| format!("{e:#}"))?,
    };
    let mut recent = catalog.recent.lock().map_err(|e| e.to_string())?;
    for hit in &result.hits {
        recent.push_back(hit.clone());
    }
    while recent.len() > 256 {
        recent.pop_front();
    }
    Ok(result)
}

#[tauri::command]
pub(crate) fn cancel_schematic_search(catalog: State<'_, Catalog>) -> crate::Result<()> {
    catalog.search.lock().map_err(|e| e.to_string())?.take();
    Ok(())
}

#[tauri::command]
pub(crate) async fn catalog_members(
    catalog: State<'_, Catalog>,
    url: String,
    hash: String,
) -> crate::Result<Vec<String>> {
    let build = catalog.find(&url, &hash)?;
    if !build.files.is_empty() {
        return Ok(build.files);
    }
    let data = catalog.data(&build).await.map_err(|_| "preview_download")?;
    let files = tokio::task::spawn_blocking(move || unpack(&data, |_, _| Ok(())))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    if let Some(item) = catalog
        .recent
        .lock()
        .map_err(|e| e.to_string())?
        .iter_mut()
        .rev()
        .find(|b| b.url == url && b.hash == hash)
    {
        item.files.clone_from(&files);
    }
    Ok(files)
}

#[tauri::command]
pub(crate) async fn preview_catalog_schematic(
    catalog: State<'_, Catalog>,
    url: String,
    hash: String,
    member: String,
) -> crate::Result<materials::Materials> {
    let build = catalog.find(&url, &hash)?;
    if !build.files.contains(&member) {
        return Err("catalog_expired".into());
    }
    let data = catalog.data(&build).await.map_err(|_| "preview_download")?;
    tokio::task::spawn_blocking(move || preview(&build.filename, &member, &data))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn preview(file: &str, member: &str, data: &[u8]) -> Result<materials::Materials> {
    let path = Path::new(member);
    if !file.to_ascii_lowercase().ends_with(".zip") {
        return materials::read(path, data);
    }
    let mut result = None;
    unpack(data, |name, bytes| {
        if name == member {
            result = Some(materials::read(path, bytes)?);
        }
        Ok(())
    })?;
    result.context("Missing schematic in archive")
}

#[tauri::command]
pub(crate) async fn install_catalog_schematic(
    store: State<'_, Store>,
    catalog: State<'_, Catalog>,
    url: String,
    hash: String,
    rename: bool,
    instance_id: String,
) -> crate::Result<Installation> {
    let prefs = store.lock()?.profile.prefs.clone();
    if prefs.instance.is_empty() || prefs.instance != instance_id {
        return Err("Profile changed".into());
    }
    let build = catalog.find(&url, &hash)?;
    let data = catalog.data(&build).await.map_err(|e| format!("{e:#}"))?;
    change(&store, instance_id, move |root, dir| {
        let needs_litematica = needs_litematica(root, &prefs)?;
        let renamed = record_install(dir, &build, &data, rename)?;
        Ok(Installation {
            needs_litematica,
            renamed,
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::{write::SimpleFileOptions, ZipWriter};

    fn archive(names: &[&str]) -> Result<Vec<u8>> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for name in names {
            zip.start_file(*name, SimpleFileOptions::default())?;
            zip.write_all(&[10, 0, 0, 0])?;
        }
        Ok(zip.finish()?.into_inner())
    }

    fn example(name: &str, bytes: &[u8]) -> Build {
        Build {
            url: format!("https://example.invalid/{name}"),
            filename: name.into(),
            title: "Test".into(),
            author: String::new(),
            preview: String::new(),
            files: Vec::new(),
            hash: format!("{:x}", Sha256::digest(bytes)),
        }
    }

    #[test]
    fn catalog_tracks_members_and_preserves_local_changes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let data = archive(&["house.schem", "tree.nbt"])?;
        let build = example("town.zip", &data);
        let original = dir.join("house.schem");
        fs::write(&original, b"local")?;
        assert!(record_install(dir, &build, &data, false).is_err());
        assert!(super::super::scan(dir)?.installed.is_empty());
        assert_eq!(record_install(dir, &build, &data, true)?, ["house-2.schem"]);
        assert_eq!(fs::read(&original)?, b"local");
        record_install(dir, &build, &data, true)?;
        let listed = super::super::scan(dir)?;
        assert_eq!(listed.items.len(), 3);
        assert_eq!(listed.installed, [(build.url.clone(), build.hash.clone())]);
        let receipt = receipts(dir)?.remove(0);
        assert_eq!(receipt.files[0].member, "house.schem");
        let saved = dir.join("house-2.schem");
        let timestamp = saved.metadata()?.modified()?;
        let mut changed = fs::read(&saved)?;
        changed[0] ^= 1;
        fs::write(&saved, changed)?;
        fs::File::options()
            .write(true)
            .open(&saved)?
            .set_modified(timestamp)?;
        assert!(super::super::scan(dir)?.installed.is_empty());
        assert_eq!(record_install(dir, &build, &data, true)?, ["house-3.schem"]);
        fs::remove_file(dir.join("tree.nbt"))?;
        assert!(super::super::scan(dir)?.installed.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn stale_catalog_version_is_rejected_and_payload_is_shared() -> Result<()> {
        let catalog = Catalog::default();
        let data = Arc::new(archive(&["a.schem"])?);
        let build = example("p.zip", &data);
        catalog.recent.lock().unwrap().push_back(build.clone());
        assert!(catalog.find(&build.url, "stale-version").is_err());
        assert!(catalog.find("unlisted", &build.hash).is_err());
        let bytes = Arc::new(tokio::sync::OnceCell::new());
        bytes.set(data.clone())?;
        catalog.downloads.lock().unwrap().push_back(CachedDownload {
            created: Instant::now(),
            url: build.url.clone(),
            hash: build.hash.clone(),
            bytes,
        });
        assert!(Arc::ptr_eq(&catalog.data(&build).await?, &data));
        Ok(())
    }

    #[test]
    fn preview_in_memory() -> Result<()> {
        let nbt = fastnbt::nbt!({"Width":1i16,"Height":1i16,"Length":1i16,
            "Palette":{"minecraft:glass":0},"BlockData":fastnbt::ByteArray::new(vec![0])});
        let bytes = fastnbt::to_bytes(&nbt)?;
        let direct = preview("house.schem", "house.schem", &bytes)?;
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("town/house.schem", SimpleFileOptions::default())?;
        zip.write_all(&bytes)?;
        let data = zip.finish()?.into_inner();
        let archived = preview("town.zip", "house.schem", &data)?;
        assert_eq!(
            serde_json::to_value(direct)?,
            serde_json::to_value(archived)?
        );
        assert!(preview("town.zip", "missing.schem", &data).is_err());
        Ok(())
    }

    #[test]
    fn catalog_archive() -> Result<()> {
        let data = archive(&[
            "a/x.schem",
            "b/x.schem",
            "test.litematic",
            "house.SCHEMATIC",
            "c/tree.nbt",
            "tool.jar",
        ])?;
        assert!(unpack(&archive(&["good.schem", "../bad.nbt"])?, |_, _| Ok(())).is_err());
        let names = unpack(&data, |_, _| Ok(()))?;
        assert_eq!(
            names,
            [
                "x.schem",
                "x-2.schem",
                "test.litematic",
                "house.SCHEMATIC",
                "tree.nbt"
            ]
        );
        assert!(unpack(
            &archive(&["pack.mcmeta", "assets/icon.png"])?,
            |_, _| Ok(())
        )
        .is_err());
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("tree.nbt"), b"keep me")?;
        assert!(save(dir.path(), "builds.zip", &data).is_err());
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        assert_eq!(fs::read(dir.path().join("tree.nbt"))?, b"keep me");
        let dir = tempfile::tempdir()?;
        save(dir.path(), "builds.zip", &data)?;
        assert_eq!(super::super::scan(dir.path())?.items.len(), 5);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "Queries public schematic indexes and installs one build into a temporary folder"]
    async fn catalog_live() -> Result<()> {
        let page = sources::search("ферма железа", "farms", 0).await?;
        println!("Iron farms: {}", page.hits.len());
        let build = page.hits.first().context("No iron farms found")?;
        let data = download(&client()?, build).await?;
        let dir = tempfile::tempdir()?;
        save(dir.path(), &build.filename, &data)?;
        let rows = super::super::scan(dir.path())?.items;
        assert!(rows[0].metadata.is_some());
        println!(
            "Installed {} by {} ({} bytes)",
            build.title, build.author, rows[0].size
        );
        let first = sources::search("", "all", 0).await?;
        let second = sources::search("", "all", 1).await?;
        assert!(first.has_more && !first.hits.is_empty() && !second.hits.is_empty());
        assert_ne!(first.hits[0].url, second.hits[0].url);
        for (term, category) in [
            ("дом", "houses"),
            ("", "redstone"),
            ("", "decor"),
            ("замок", "all"),
            ("сортировщик", "all"),
        ] {
            let results = sources::search(term, category, 0).await?;
            println!("{term}/{category}: {}", results.hits.len());
            assert!(!results.hits.is_empty());
        }
        Ok(())
    }
}
