//! One verified sibling copy per launcher-owned file. Never treat an I/O error as bad data.
use anyhow::{ensure, Context, Result};
use std::{
    fs,
    io::{ErrorKind, Read},
    path::Path,
    sync::Mutex,
};

// The largest supported local file is a 32 MiB background.
const LIMIT: u64 = 32 * 1024 * 1024;

// Prevent a concurrent reader from restoring stale data over a completed save.
static FILES: Mutex<()> = Mutex::new(());
static BACKGROUND: Mutex<()> = Mutex::new(());

fn file_mutex(path: &Path) -> &'static Mutex<()> {
    // Image validation can take tens of milliseconds. Serialize it only with other
    // reads and writes of the background, including restoration from its backup.
    if path.file_name().is_some_and(|name| {
        name.eq_ignore_ascii_case(std::ffi::OsStr::new(crate::background::FILE))
    }) {
        &BACKGROUND
    } else {
        &FILES
    }
}

fn lock(path: &Path) -> Result<std::sync::MutexGuard<'static, ()>> {
    file_mutex(path)
        .lock()
        .map_err(|_| anyhow::anyhow!("Storage lock"))
}

fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    crate::profiles::library::check(path)?;
    match fs::metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(meta) => ensure!(meta.is_file(), "Expected an ordinary file"),
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    // The original is moved intact if decoding fails, including oversized files.
    if bytes.len() as u64 > LIMIT {
        bytes.clear();
    }
    Ok(Some(bytes))
}

fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    crate::profiles::library::check(path)?;
    crate::atomic_file(path.parent().context("Missing parent")?, path, bytes)
        .map_err(anyhow::Error::msg)
}

fn mirror(path: &Path, bytes: &[u8]) {
    if let Err(e) = sync_backup(path, bytes) {
        eprintln!("Backup unavailable for {:?}: {e}", path.file_name());
    }
}

fn sync_backup(path: &Path, bytes: &[u8]) -> Result<()> {
    let backup = path.with_added_extension("bak");
    if read(&backup)?.as_deref() != Some(bytes) {
        replace(&backup, bytes)?;
    }
    Ok(())
}

pub(crate) fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    save_inner(path, bytes, false)
}

pub(crate) fn save_if_changed(path: &Path, bytes: &[u8]) -> Result<()> {
    save_inner(path, bytes, true)
}

fn save_inner(path: &Path, bytes: &[u8], compare: bool) -> Result<()> {
    ensure!(bytes.len() as u64 <= LIMIT, "Launcher file too large");
    let _guard = lock(path)?;
    if !compare || bytes.is_empty() || read(path)?.as_deref() != Some(bytes) {
        replace(path, bytes)?;
    }
    if compare {
        // Credential migration must also replace the previous plaintext mirror.
        return sync_backup(path, bytes);
    }
    // The primary is committed. Reporting failure now could make callers roll back related files.
    mirror(path, bytes);
    Ok(())
}

pub(crate) fn load<T>(path: &Path, decode: impl Fn(&[u8]) -> Result<T>) -> Result<Option<T>> {
    recover(path, decode, None)
}

type ProtectDamaged = fn(&[u8]) -> Result<Vec<u8>>;

pub(crate) fn recover<T>(
    path: &Path,
    decode: impl Fn(&[u8]) -> Result<T>,
    protect: Option<ProtectDamaged>,
) -> Result<Option<T>> {
    let _guard = lock(path)?;
    let primary = read(path)?;
    if let Some(bytes) = &primary {
        if let Ok(value) = decode(bytes) {
            if protect.is_none() {
                mirror(path, bytes);
            }
            return Ok(Some(value));
        }
    }

    let backup = path.with_added_extension("bak");
    let copy = read(&backup)?;
    let restored = copy.as_deref().and_then(|bytes| decode(bytes).ok());
    if let Some(raw) = primary {
        if let Some(seal) = protect {
            replace(path, &seal(&raw)?)?;
        }
        let damaged = path.with_extension(format!("corrupt-{}.bak", uuid::Uuid::new_v4()));
        fs::rename(path, damaged).context("Preserve damaged file")?;
    }
    if let Some(bytes) = copy {
        if let Some(value) = restored {
            if protect.is_none() {
                replace(path, &bytes)?;
            }
            return Ok(Some(value));
        }
        if let Some(seal) = protect {
            replace(&backup, &seal(&bytes)?)?;
        }
        fs::rename(
            &backup,
            backup.with_extension(format!("corrupt-{}.bak", uuid::Uuid::new_v4())),
        )?;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_decode_does_not_lock_other_files() {
        let image = file_mutex(Path::new(crate::background::FILE));
        assert!(std::ptr::eq(image, file_mutex(Path::new("CUSTOM.IMG"))));
        assert!(!std::ptr::eq(image, file_mutex(Path::new("profile.json"))));
    }

    #[test]
    fn unchanged_writes_still_repair_missing_or_damaged_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("friends.json");
        let backup = path.with_added_extension("bak");
        let data = br#"{"items":[]}"#;
        save_if_changed(&path, data)?;
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for file in [&path, &backup] {
            fs::File::options()
                .write(true)
                .open(file)?
                .set_modified(earlier)?;
        }
        let stamp = |p: &Path| fs::metadata(p)?.modified();
        let times = (stamp(&path)?, stamp(&backup)?);
        save_if_changed(&path, data)?;
        assert_eq!(times, (stamp(&path)?, stamp(&backup)?));
        fs::write(&backup, b"corrupted")?;
        save_if_changed(&path, data)?;
        assert_eq!(times.0, stamp(&path)?);
        assert_eq!(fs::read(&backup)?, data);
        fs::remove_file(&path)?;
        save_if_changed(&path, data)?;
        assert_eq!(fs::read(&path)?, data);
        fs::write(&path, b"corrupted")?;
        save_if_changed(&path, data)?;
        assert_eq!(fs::read(&path)?, data);
        Ok(())
    }
}
