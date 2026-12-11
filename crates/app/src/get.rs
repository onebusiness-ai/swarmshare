//! Download side: fetch a share from one provider, verify every chunk, resume after failures.

use std::{
    collections::VecDeque,
    fmt,
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint,
    endpoint::{Connection, ConnectionError},
};
use swarmshare_proto::{ALPN, MAX_FRAME, Manifest, Request, Response, ShareId, Ticket};
use tokio::{sync::watch, task::JoinSet};

use crate::{coordinator::Gate, fileio, net, send::CLOSE_NOT_A_CONTACT};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// An error that retrying cannot fix (bad ticket, destination exists, ...).
#[derive(Debug)]
pub struct Fatal(pub String);

impl fmt::Display for Fatal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Fatal {}

fn fatal(msg: impl Into<String>) -> anyhow::Error {
    Fatal(msg.into()).into()
}

pub struct Options {
    pub out_dir: PathBuf,
    pub parallel: usize,
    /// Give up after this many consecutive failed attempts without progress (None = never).
    pub max_attempts: Option<u32>,
    /// No terminal output.
    pub quiet: bool,
    /// Only download from providers this allows (mutual contacts).
    pub gate: Gate,
    /// Receives progress updates (for the GUI).
    pub progress: Option<watch::Sender<Progress>>,
    /// If the file name is taken, save as "name (1).ext" instead of failing.
    pub unique_name: bool,
}

/// Where a download stands, for display.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Progress {
    /// Known once the manifest has arrived.
    pub name: Option<String>,
    pub total: u64,
    pub done: u64,
    /// Smoothed transfer rate in bytes per second.
    pub rate: f64,
    pub phase: Phase,
    /// The partial file being written, once known.
    pub part_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Phase {
    #[default]
    Connecting,
    /// Re-hashing a partial download found on disk.
    Checking,
    Transferring,
    /// The last attempt failed; the next starts after `wait_secs`.
    Retrying {
        error: String,
        wait_secs: f32,
    },
}

impl Options {
    fn report(&self, update: impl FnOnce(&mut Progress)) {
        if let Some(tx) = &self.progress {
            tx.send_modify(update);
        }
    }
}

/// State that survives reconnects.
struct State {
    manifest: Arc<Manifest>,
    file: Arc<File>,
    done: Vec<bool>,
    done_bytes: u64,
    part_path: PathBuf,
    final_path: PathBuf,
}

impl State {
    fn done_count(&self) -> usize {
        self.done.iter().filter(|d| **d).count()
    }
}

/// Downloads the share in `ticket`, retrying with backoff until it completes.
pub async fn download(endpoint: &Endpoint, ticket: &Ticket, opts: &Options) -> Result<PathBuf> {
    if !opts.gate.allows(&ticket.provider.id) {
        return Err(fatal(
            "the sender of this ticket is not one of your contacts; add each other's Device IDs first",
        ));
    }
    opts.report(|p| p.phase = Phase::Connecting);
    let mut state: Option<State> = None;
    let mut backoff = Duration::from_secs(1);
    let mut failures = 0u32;
    loop {
        let before = state.as_ref().map_or(0, State::done_count);
        match attempt(endpoint, ticket, opts, &mut state).await {
            Ok(path) => return Ok(path),
            Err(e) if e.is::<Fatal>() => return Err(e),
            Err(e) => {
                if state.as_ref().map_or(0, State::done_count) > before {
                    backoff = Duration::from_secs(1);
                    failures = 0;
                }
                failures += 1;
                if opts.max_attempts.is_some_and(|max| failures >= max) {
                    return Err(e.context(format!("giving up after {failures} attempts")));
                }
                let wait = backoff + jitter();
                if !opts.quiet {
                    eprintln!(
                        "\ntransfer interrupted: {e:#}\nretrying in {:.1}s ...",
                        wait.as_secs_f32()
                    );
                }
                opts.report(|p| {
                    p.rate = 0.0;
                    p.phase = Phase::Retrying {
                        error: format!("{e:#}"),
                        wait_secs: wait.as_secs_f32(),
                    };
                });
                tokio::time::sleep(wait).await;
                opts.report(|p| p.phase = Phase::Connecting);
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

fn jitter() -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    Duration::from_millis((nanos % 500) as u64)
}

async fn attempt(
    endpoint: &Endpoint,
    ticket: &Ticket,
    opts: &Options,
    state: &mut Option<State>,
) -> Result<PathBuf> {
    let conn = tokio::time::timeout(
        CONNECT_TIMEOUT,
        endpoint.connect(ticket.provider.clone(), ALPN),
    )
    .await
    .context("timed out connecting to provider")?
    .context("failed to connect to provider")?;
    let logger = (!opts.quiet).then(|| net::spawn_path_logger(conn.clone()));
    let result = async {
        if state.is_none() {
            *state = Some(prepare(&conn, ticket.share, opts).await?);
        }
        let st = state.as_mut().expect("state initialized above");
        fetch_missing(&conn, ticket.share, st, opts).await?;
        finalize(st).await
    }
    .await;
    if let Some(logger) = logger {
        logger.abort();
    }
    let rejected = matches!(
        conn.close_reason(),
        Some(ConnectionError::ApplicationClosed(ref c)) if u64::from(c.error_code) == CLOSE_NOT_A_CONTACT as u64
    );
    conn.close(0u32.into(), b"done");
    if rejected {
        return Err(fatal(
            "the sender hasn't added you as a contact (or removed you)",
        ));
    }
    result
}

/// Fetches and checks the manifest, then opens (or resumes) the `.part` file.
async fn prepare(conn: &Connection, share: ShareId, opts: &Options) -> Result<State> {
    let (mut send, mut recv) = conn.open_bi().await?;
    net::write_frame(&mut send, &Request::GetManifest { share }).await?;
    send.finish()?;
    let manifest = match net::read_frame::<Response>(&mut recv, MAX_FRAME).await? {
        Response::Manifest(m) => m,
        Response::NotFound => return Err(fatal("provider is not sharing this file")),
        other => bail!("unexpected response to manifest request: {other:?}"),
    };
    if manifest.id() != share {
        return Err(fatal(
            "provider sent a manifest that does not match the ticket",
        ));
    }
    manifest
        .validate()
        .map_err(|e| fatal(format!("invalid manifest: {e:#}")))?;

    let (final_path, part_path) = destination(&opts.out_dir, &manifest.name, opts.unique_name)?;
    let manifest = Arc::new(manifest);
    let quiet = opts.quiet;
    opts.report(|p| {
        p.name = Some(manifest.name.clone());
        p.total = manifest.size;
        p.phase = Phase::Checking;
        p.part_path = Some(part_path.clone());
    });

    let m = manifest.clone();
    let pp = part_path.clone();
    let (file, done) = tokio::task::spawn_blocking(move || open_part(&pp, &m, quiet)).await??;
    let done_bytes = (0..manifest.chunks.len() as u64)
        .filter(|i| done[*i as usize])
        .map(|i| manifest.chunk_len(i))
        .sum();
    opts.report(|p| p.done = done_bytes);
    Ok(State {
        manifest,
        file: Arc::new(file),
        done,
        done_bytes,
        part_path,
        final_path,
    })
}

/// Where to save `name`: the final path and its `.part` file. With `unique`, the first of
/// "name", "name (1)", ... that doesn't exist yet; a matching `.part` is resumed.
fn destination(dir: &Path, name: &str, unique: bool) -> Result<(PathBuf, PathBuf)> {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    for n in 0..1000 {
        let candidate = if n == 0 {
            name.to_owned()
        } else {
            format!("{stem} ({n}){ext}")
        };
        let final_path = dir.join(&candidate);
        if !final_path.exists() {
            return Ok((final_path, dir.join(format!("{candidate}.part"))));
        }
        if !unique {
            break;
        }
    }
    Err(fatal(format!(
        "{} already exists",
        dir.join(name).display()
    )))
}

/// Opens the `.part` file and works out which chunks it already holds by re-hashing them.
fn open_part(path: &Path, manifest: &Manifest, quiet: bool) -> Result<(File, Vec<bool>)> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
        .map_err(|e| fatal(format!("{e:#}")))?;
    let existing = file.metadata()?.len();
    file.set_len(manifest.size)
        .map_err(|e| fatal(format!("cannot allocate {} bytes: {e}", manifest.size)))?;

    let mut done = vec![false; manifest.chunks.len()];
    if existing > 0 {
        for (i, expected) in manifest.chunks.iter().enumerate() {
            let index = i as u64;
            if index * manifest.chunk_size as u64 >= existing {
                break;
            }
            let data = fileio::read_chunk(&file, manifest, index)?;
            done[i] = fileio::hash_chunk(&data) == *expected;
        }
        if !quiet {
            let have = done.iter().filter(|d| **d).count();
            eprintln!(
                "resuming: {have}/{} chunks already verified on disk",
                done.len()
            );
        }
    }
    Ok((file, done))
}

async fn fetch_missing(
    conn: &Connection,
    share: ShareId,
    st: &mut State,
    opts: &Options,
) -> Result<()> {
    let mut queue: VecDeque<u64> = (0..st.done.len() as u64)
        .filter(|i| !st.done[*i as usize])
        .collect();
    let mut tasks = JoinSet::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(500));
    let start = Instant::now();
    let start_bytes = st.done_bytes;
    let (mut last_tick, mut last_bytes, mut rate) = (Instant::now(), st.done_bytes, 0.0f64);
    opts.report(|p| p.phase = Phase::Transferring);

    loop {
        while tasks.len() < opts.parallel.max(1) {
            let Some(index) = queue.pop_front() else {
                break;
            };
            tasks.spawn(fetch_chunk(
                conn.clone(),
                share,
                st.manifest.clone(),
                st.file.clone(),
                index,
            ));
        }
        if tasks.is_empty() {
            break;
        }
        tokio::select! {
            joined = tasks.join_next() => {
                let index = joined.expect("set is not empty")??;
                st.done[index as usize] = true;
                st.done_bytes += st.manifest.chunk_len(index);
                let done = st.done_bytes;
                opts.report(|p| p.done = done);
            }
            _ = ticker.tick() => {
                let secs = last_tick.elapsed().as_secs_f64().max(0.001);
                let instant = (st.done_bytes - last_bytes) as f64 / secs;
                rate = if rate == 0.0 { instant } else { 0.7 * rate + 0.3 * instant };
                (last_tick, last_bytes) = (Instant::now(), st.done_bytes);
                opts.report(|p| p.rate = rate);
                if !opts.quiet {
                    print_progress(st, start, start_bytes);
                }
            }
        }
    }
    if !opts.quiet {
        print_progress(st, start, start_bytes);
        eprintln!();
    }
    Ok(())
}

async fn fetch_chunk(
    conn: Connection,
    share: ShareId,
    manifest: Arc<Manifest>,
    file: Arc<File>,
    index: u64,
) -> Result<u64> {
    let work = async {
        let (mut send, mut recv) = conn.open_bi().await?;
        net::write_frame(&mut send, &Request::GetChunk { share, index }).await?;
        send.finish()?;
        let expected = manifest.chunk_len(index);
        match net::read_frame::<Response>(&mut recv, 64 * 1024).await? {
            Response::Chunk { len } => ensure!(
                len == expected,
                "chunk {index}: provider sent {len} bytes, expected {expected}"
            ),
            Response::NotFound => bail!("provider no longer has chunk {index}"),
            Response::Error(e) => bail!("provider error: {e}"),
            other => bail!("unexpected response to chunk request: {other:?}"),
        }
        let mut data = vec![0u8; expected as usize];
        recv.read_exact(&mut data).await?;
        ensure!(
            fileio::hash_chunk(&data) == manifest.chunks[index as usize],
            "chunk {index} failed hash verification"
        );
        let offset = index * manifest.chunk_size as u64;
        tokio::task::spawn_blocking(move || fileio::write_all_at(&file, &data, offset)).await??;
        Ok(index)
    };
    tokio::time::timeout(CHUNK_TIMEOUT, work)
        .await
        .with_context(|| format!("chunk {index} timed out"))?
}

async fn finalize(st: &State) -> Result<PathBuf> {
    let file = st.file.clone();
    let (part, fin) = (st.part_path.clone(), st.final_path.clone());
    tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        file.sync_all()?;
        if fin.exists() {
            return Err(fatal(format!("{} already exists", fin.display())));
        }
        std::fs::rename(&part, &fin).with_context(|| format!("renaming to {}", fin.display()))?;
        Ok(fin)
    })
    .await?
}

fn print_progress(st: &State, start: Instant, start_bytes: u64) {
    let total = st.manifest.size.max(1);
    let pct = st.done_bytes as f64 * 100.0 / total as f64;
    let elapsed = start.elapsed().as_secs_f64().max(0.001);
    let rate = (st.done_bytes - start_bytes) as f64 / elapsed;
    eprint!(
        "\r{pct:5.1}%  {} / {}  {}/s   ",
        human(st.done_bytes as f64),
        human(st.manifest.size as f64),
        human(rate)
    );
}

pub fn human(bytes: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}
