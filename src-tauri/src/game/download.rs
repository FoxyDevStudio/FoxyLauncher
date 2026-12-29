use anyhow::{ensure, Context, Result};
use reqwest::Client;
use serde::Deserialize;
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncWriteExt,
    task::{spawn_blocking, JoinSet},
};

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_BATCH_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const FILE_DEADLINE: Duration = Duration::from_secs(20 * 60);
const BATCH_DEADLINE: Duration = Duration::from_secs(2 * 60 * 60);
const PARALLEL_FILES: usize = 12;

#[derive(Debug)]
struct ByteLimit(&'static str);

impl std::fmt::Display for ByteLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ByteLimit {}

fn use_bytes(remaining: &mut u64, batch: Option<&AtomicU64>, bytes: u64) -> Result<()> {
    let next = remaining
        .checked_sub(bytes)
        .ok_or(ByteLimit("Download exceeds per-file size limit"))?;
    if let Some(budget) = batch {
        // Include discarded data from retries in the shared write budget.
        budget
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(bytes)
            })
            .map_err(|_| ByteLimit("Downloads exceed total size limit"))?;
    }
    *remaining = next;
    Ok(())
}

#[derive(Clone, Deserialize)]
pub(crate) struct File {
    pub url: String,
    pub sha1: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub size: u64,
}

pub(crate) fn client() -> Result<Client> {
    Ok(builder().build()?)
}

pub(super) fn builder() -> reqwest::ClientBuilder {
    Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(12))
        .read_timeout(Duration::from_secs(45))
        .user_agent("FoxyLauncher/1.0")
}

fn matches(path: &Path, hash: &str) -> Result<bool> {
    let mut input = match fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    let actual = if hash.len() == 128 {
        let mut digest = sha2::Sha512::new();
        io::copy(&mut input, &mut digest)?;
        format!("{:x}", digest.finalize())
    } else if hash.len() == 64 {
        let mut digest = Sha256::new();
        io::copy(&mut input, &mut digest)?;
        format!("{:x}", digest.finalize())
    } else {
        let mut digest = Sha1::new();
        io::copy(&mut input, &mut digest)?;
        format!("{:x}", digest.finalize())
    };
    Ok(actual == hash)
}

pub(super) async fn verified(path: PathBuf, hash: String) -> Result<bool> {
    spawn_blocking(move || matches(&path, &hash)).await?
}

pub(crate) async fn fetch(http: &Client, url: &str, hash: &str, path: &Path) -> Result<()> {
    tokio::time::timeout(FILE_DEADLINE, async {
        if verified(path.to_owned(), hash.into()).await? {
            return Ok(());
        }
        fetch_inner(http, url, hash, path, None).await
    })
    .await
    .context("Download deadline exceeded")?
}

struct Transfer<'a> {
    budget: &'a AtomicU64,
    done: &'a AtomicU64,
    weight: u64,
}

async fn fetch_inner(
    http: &Client,
    url: &str,
    hash: &str,
    path: &Path,
    batch: Option<Transfer<'_>>,
) -> Result<()> {
    let dir = path.parent().context("Missing parent directory")?;
    fs::create_dir_all(dir)?;
    // Count each byte position only once across retries. The network budget
    // still charges every attempt, including discarded partial files.
    let mut credited = 0;
    for attempt in 0..3 {
        let result: Result<()> = async {
            let mut response = http
                .get(url)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(reqwest::Error::without_url)?;
            if response
                .content_length()
                .is_some_and(|size| size > MAX_FILE_BYTES)
            {
                return Err(ByteLimit("Download exceeds per-file size limit").into());
            }
            let (handle, temp) = tempfile::NamedTempFile::new_in(dir)?.into_parts();
            let mut out = tokio::fs::File::from_std(handle);
            let mut remaining = MAX_FILE_BYTES;
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(reqwest::Error::without_url)?
            {
                use_bytes(
                    &mut remaining,
                    batch.as_ref().map(|b| b.budget),
                    chunk.len() as u64,
                )?;
                out.write_all(&chunk).await?;
                if let Some(b) = &batch {
                    let high = (MAX_FILE_BYTES - remaining).min(b.weight - 1);
                    if high > credited {
                        b.done.fetch_add(high - credited, Ordering::Relaxed);
                        credited = high;
                    }
                }
            }
            out.flush().await?;
            drop(out);
            ensure!(
                verified(temp.to_path_buf(), hash.into()).await?,
                "Checksum mismatch"
            );
            temp.persist(path)?;
            Ok(())
        }
        .await;
        if result.is_ok() {
            if let Some(b) = &batch {
                b.done.fetch_add(b.weight - credited, Ordering::Relaxed);
            }
            return Ok(());
        }
        let retry = result.as_ref().is_err_and(|e| {
            e.downcast_ref::<reqwest::Error>().is_some_and(|err| {
                err.status().map_or_else(
                    || err.is_timeout() || err.is_connect() || err.is_body() || err.is_decode(),
                    |status| status.is_server_error() || matches!(status.as_u16(), 408 | 429),
                )
            })
        });
        if attempt == 2 || !retry {
            return result;
        }
        tokio::time::sleep(Duration::from_millis(400 << attempt)).await;
    }
    anyhow::bail!("Download failed")
}

pub(crate) async fn batch(
    progress: impl Fn(u8) -> Result<()>,
    http: &Client,
    files: Vec<(File, PathBuf)>,
) -> Result<()> {
    tokio::time::timeout(BATCH_DEADLINE, batch_inner(progress, http, files))
        .await
        .context("Download batch deadline exceeded")?
}

struct Batch {
    files: Vec<(File, PathBuf)>,
    next: AtomicUsize,
    budget: AtomicU64,
    done: AtomicU64,
    start: Instant,
    deadlines: [AtomicU64; PARALLEL_FILES],
}

// Verify consecutive cache hits on a blocking thread. Give it up for network
// I/O on the first miss, so cold and warm batches both use at most 12 workers.
async fn worker(id: usize, batch: Arc<Batch>, http: Client) -> Result<()> {
    loop {
        let queue = batch.clone();
        // Dropping the worker cancels its blocking scan after the current file.
        let (check, _cancel) = tokio::sync::oneshot::channel::<()>();
        let miss = spawn_blocking(move || -> Result<_> {
            while !check.is_closed() {
                let i = queue.next.fetch_add(1, Ordering::Relaxed);
                let Some((file, path)) = queue.files.get(i) else {
                    break;
                };
                let deadline = Instant::now() + FILE_DEADLINE;
                let expires = deadline.duration_since(queue.start).as_millis() as u64;
                queue.deadlines[id].store(expires, Ordering::Relaxed);
                let hit = matches(path, &file.sha1)?;
                ensure!(Instant::now() < deadline, "Download deadline exceeded");
                if !hit {
                    return Ok(Some((i, deadline)));
                }
                queue
                    .done
                    .fetch_add(file.size.clamp(1, MAX_FILE_BYTES), Ordering::Relaxed);
            }
            Ok(None)
        })
        .await??;
        batch.deadlines[id].store(u64::MAX, Ordering::Relaxed);
        let Some((i, deadline)) = miss else {
            return Ok(());
        };
        let (file, path) = &batch.files[i];
        let transfer = Transfer {
            budget: &batch.budget,
            done: &batch.done,
            weight: file.size.clamp(1, MAX_FILE_BYTES),
        };
        tokio::time::timeout_at(
            deadline.into(),
            fetch_inner(&http, &file.url, &file.sha1, path, Some(transfer)),
        )
        .await
        .context("Download deadline exceeded")??;
    }
}

async fn batch_inner(
    progress: impl Fn(u8) -> Result<()>,
    http: &Client,
    files: Vec<(File, PathBuf)>,
) -> Result<()> {
    let total = files
        .iter()
        .map(|(f, _)| u128::from(f.size.clamp(1, MAX_FILE_BYTES)))
        .sum::<u128>()
        .max(1);
    let batch = Arc::new(Batch {
        files,
        next: AtomicUsize::new(0),
        budget: AtomicU64::new(MAX_BATCH_BYTES),
        done: AtomicU64::new(0),
        start: Instant::now(),
        deadlines: std::array::from_fn(|_| AtomicU64::new(u64::MAX)),
    });
    let mut tick = tokio::time::interval(Duration::from_millis(150));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut percent = 0;
    let mut jobs = JoinSet::new();
    for id in 0..PARALLEL_FILES.min(batch.files.len()) {
        jobs.spawn(worker(id, batch.clone(), http.clone()));
    }
    while !jobs.is_empty() {
        tokio::select! {
            result = jobs.join_next() => {
                if let Some(result) = result {
                    result??;
                }
                if !jobs.is_empty() {
                    continue;
                }
            }
            _ = tick.tick() => {
                let now = batch.start.elapsed().as_millis() as u64;
                ensure!(
                    batch.deadlines.iter().all(|d| now < d.load(Ordering::Relaxed)),
                    "Download deadline exceeded"
                );
            }
        }
        let next = (u128::from(batch.done.load(Ordering::Relaxed)) * 95 / total) as u8;
        if next > percent {
            percent = next;
            progress(percent)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn http_retry_and_streaming_progress() -> Result<()> {
        use tokio::io::AsyncReadExt;
        for status in [404, 503, 200, 206, 204] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/file", listener.local_addr()?);
            let server = tokio::spawn(async move {
                let mut count = 0;
                loop {
                    let (mut stream, _) = listener.accept().await?;
                    let mut buf = [0; 1024];
                    let _ = stream.read(&mut buf).await?;
                    count += 1;
                    if count == 1 && status == 206 {
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\na").await?;
                        tokio::time::sleep(Duration::from_millis(350)).await;
                    } else if count == 1 && status != 200 {
                        stream.write_all(format!("HTTP/1.1 {status} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await?;
                        if matches!(status, 404 | 204) {
                            break;
                        }
                    } else {
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\na").await?;
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        stream.write_all(b"bc").await?;
                        break;
                    }
                }
                Ok::<_, io::Error>(count)
            });
            let tmp = tempfile::tempdir()?;
            let destination = tmp.path().join("client.jar");
            if status == 204 {
                fs::write(&destination, b"old")?;
            }
            let file = File {
                url,
                path: String::new(),
                sha1: "a9993e364706816aba3e25717850c26c9cd0d89d".into(),
                size: 3,
            };
            let events = std::cell::RefCell::new(Vec::new());
            let client = Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(4))
                .build()?;
            let result = batch(
                |n| {
                    events.borrow_mut().push(n);
                    Ok(())
                },
                &client,
                vec![(file, destination.clone())],
            )
            .await;
            if status == 204 {
                assert_eq!(result.unwrap_err().to_string(), "Checksum mismatch");
                assert_eq!(fs::read(&destination)?, b"old");
                assert!(!events.into_inner().contains(&95));
            } else if status == 404 {
                assert_eq!(
                    result
                        .unwrap_err()
                        .downcast_ref::<reqwest::Error>()
                        .and_then(|e| e.status()),
                    Some(reqwest::StatusCode::NOT_FOUND)
                );
            } else {
                result?;
                assert_eq!(events.into_inner(), [31, 95]);
            }
            assert_eq!(
                server.await??,
                if matches!(status, 503 | 206) { 2 } else { 1 }
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn pooled_cache_repairs_only_bad_or_missing_files() -> Result<()> {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/file", listener.local_addr()?);
        let server = tokio::spawn(async move {
            for _ in 0..32 {
                let (mut stream, _) = listener.accept().await?;
                let mut buf = [0; 2048];
                let _ = stream.read(&mut buf).await?;
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc",
                    )
                    .await?;
            }
            Ok::<_, io::Error>(())
        });
        let tmp = tempfile::tempdir()?;
        let mut files = Vec::new();
        for i in 0..64 {
            let path = tmp.path().join(i.to_string());
            match i % 4 {
                0 => (),
                1 => fs::write(&path, b"abd")?,
                _ => fs::write(&path, b"abc")?,
            }
            let file = File {
                url: url.clone(),
                path: String::new(),
                sha1: match i % 3 {
                    0 => format!("{:x}", Sha1::digest(b"abc")),
                    1 => format!("{:x}", Sha256::digest(b"abc")),
                    _ => format!("{:x}", sha2::Sha512::digest(b"abc")),
                },
                size: 3,
            };
            files.push((file, path));
        }
        let http = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(4))
            .build()?;
        for client in [http, client()?] {
            let last = std::cell::Cell::new(0);
            let run = batch(
                |p| {
                    assert!(p > last.replace(p) && p <= 95);
                    Ok(())
                },
                &client,
                files.clone(),
            );
            tokio::time::timeout(Duration::from_secs(10), run).await??;
            assert_eq!(last.get(), 95);
            for (_, path) in &files {
                assert_eq!(fs::read(path)?, b"abc");
            }
        }
        tokio::time::timeout(Duration::from_secs(1), server).await???;
        Ok(())
    }

    #[tokio::test]
    async fn unreadable_cache_entry_is_not_a_network_miss() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = File {
            url: "invalid URL".into(),
            path: String::new(),
            sha1: format!("{:x}", Sha1::digest(b"abc")),
            size: 3,
        };
        let error = batch(|_| Ok(()), &client()?, vec![(file, tmp.path().to_owned())])
            .await
            .unwrap_err();
        assert!(error.is::<io::Error>());
        Ok(())
    }

    #[tokio::test]
    async fn cache_works_without_network() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("client.jar");
        fs::write(&file, b"abc")?;
        fetch(
            &client()?,
            "invalid URL",
            "a9993e364706816aba3e25717850c26c9cd0d89d",
            &file,
        )
        .await?;
        Ok(())
    }

    #[test]
    fn byte_budget_keeps_failed_write_out_of_counters() -> Result<()> {
        let total = AtomicU64::new(12);
        let mut remaining = 10;
        use_bytes(&mut remaining, Some(&total), 6)?;
        assert!(use_bytes(&mut remaining, Some(&total), 5).is_err());
        assert_eq!((remaining, total.load(Ordering::Relaxed)), (4, 6));

        let mut second_file = 10;
        assert!(use_bytes(&mut second_file, Some(&total), 7).is_err());
        assert_eq!((second_file, total.load(Ordering::Relaxed)), (10, 6));
        use_bytes(&mut second_file, Some(&total), 6)?;
        assert_eq!((second_file, total.load(Ordering::Relaxed)), (4, 0));
        Ok(())
    }

    #[test]
    fn detects_corruption() -> Result<()> {
        let f = tempfile::NamedTempFile::new()?;
        let hash = "a9993e364706816aba3e25717850c26c9cd0d89d";
        fs::write(f.path(), "abc")?;
        assert!(matches(f.path(), hash)?);
        fs::write(f.path(), "abd")?;
        assert!(!matches(f.path(), hash)?);
        Ok(())
    }
}
