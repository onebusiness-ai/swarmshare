//! Download side: fetch a share from one provider, verify every chunk, resume after failures.

use std::{
    collections::VecDeque,
    fmt,
    fs::OpenOptions,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint,
    endpoint::{Connection, ConnectionError},
};
use swarmshare_proto::{
    ALPN, MAX_FRAME, Manifest, Request, Response, ShareId, Ticket, folder::FileList,
};
use tokio::{sync::watch, task::JoinSet};

use crate::{
    coordinator::Gate,
    fileio::{self, Store},
    net,
    send::CLOSE_NOT_A_CONTACT,
};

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
    /// The partial file or folder being written, once known.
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
    store: Arc<Store>,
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
        finalize(st, ticket.share, opts).await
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

/// Fetches and checks the manifest, then opens (or resumes) the `.part` file or folder.
async fn prepare(conn: &Connection, share: ShareId, opts: &Options) -> Result<State> {
    let (mut send, mut recv) = conn.open_bi().await?;
    net::write_frame(&mut send, &Request::GetManifest { share }).await?;
    send.finish()?;
    let manifest = match net::read_frame::<Response>(&mut recv, MAX_FRAME).await? {
        Response::Manifest(m) => m,
        Response::NotFound => return Err(fatal("the sender is no longer sharing this")),
        other => bail!("unexpected response to manifest request: {other:?}"),
    };
    if manifest.id() != share {
        return Err(fatal(
            "provider sent a manifest that does not match the ticket",
        ));
    }
    manifest
        .validate()
        .map_err(|e| fatal(format!("this can't be downloaded: {e:#}")))?;

    let list = match manifest.list_chunk() {
        Some((index, hash)) => {
            let bytes = request_chunk(conn, share, index, None).await?;
            ensure!(
                fileio::hash_chunk(&bytes) == hash,
                "the file list failed hash verification"
            );
            // It is what the sender's manifest promised, so if it's bad, it stays bad.
            let list = FileList::decode(&bytes)
                .and_then(|l| l.validate(manifest.size).map(|()| l))
                .map_err(|e| fatal(format!("this folder can't be downloaded: {e:#}")))?;
            Some(list)
        }
        None => None,
    };

    let (final_path, part_path) = destination(
        &opts.out_dir,
        &manifest.name,
        opts.unique_name,
        list.is_some().then_some(share),
    )?;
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
    let (store, done) =
        tokio::task::spawn_blocking(move || open_part(&pp, &m, list.as_ref(), quiet)).await??;
    let done_bytes = (0..done.len() as u64)
        .filter(|i| done[*i as usize])
        .map(|i| manifest.chunk_len(i))
        .sum();
    opts.report(|p| p.done = done_bytes);
    Ok(State {
        manifest,
        store: Arc::new(store),
        done,
        done_bytes,
        part_path,
        final_path,
    })
}

/// Where to save `name`: the final path and its `.part` file. With `unique`, the first of
/// "name", "name (1)", ... that doesn't exist yet; a matching `.part` is resumed.
///
/// For a folder, pass its share: that goes into the `.part` name, so that files left from
/// a different folder of the same name never get mixed in.
fn destination(
    dir: &Path,
    name: &str,
    unique: bool,
    folder: Option<ShareId>,
) -> Result<(PathBuf, PathBuf)> {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && folder.is_none() => (stem, format!(".{ext}")),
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
            let part = match folder {
                Some(id) => format!("{candidate}.{}.part", &id.to_string()[..8]),
                None => format!("{candidate}.part"),
            };
            return Ok((final_path, dir.join(part)));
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

/// Opens the `.part` file or folder and works out which chunks it already holds by
/// re-hashing them.
fn open_part(
    path: &Path,
    manifest: &Manifest,
    list: Option<&FileList>,
    quiet: bool,
) -> Result<(Store, Vec<bool>)> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| fatal(format!("creating {}: {e}", dir.display())))?;
    }
    // How much of the stream may already be there.
    let existing;
    let store = if let Some(list) = list {
        let (store, resumed) = fileio::create_folder(path, list)
            .map_err(|e| fatal(format!("can't create the folder: {e}")))?;
        existing = if resumed { manifest.size } else { 0 };
        store
    } else {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))
            .map_err(|e| fatal(format!("{e:#}")))?;
        existing = file.metadata()?.len();
        file.set_len(manifest.size)
            .map_err(|e| fatal(format!("cannot allocate {} bytes: {e}", manifest.size)))?;
        Store::File(file)
    };

    let mut done = vec![false; manifest.data_chunks().len()];
    if existing > 0 {
        for (i, expected) in manifest.data_chunks().iter().enumerate() {
            let index = i as u64;
            if index * manifest.chunk_size as u64 >= existing {
                break;
            }
            let data = store.read_chunk(manifest, index)?;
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
    Ok((store, done))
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
                st.store.clone(),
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

/// Asks for one chunk and returns its (unverified) bytes. `expected` is its length, if
/// known beforehand.
async fn request_chunk(
    conn: &Connection,
    share: ShareId,
    index: u64,
    expected: Option<u64>,
) -> Result<Vec<u8>> {
    let work = async {
        let (mut send, mut recv) = conn.open_bi().await?;
        net::write_frame(&mut send, &Request::GetChunk { share, index }).await?;
        send.finish()?;
        let len = match net::read_frame::<Response>(&mut recv, 64 * 1024).await? {
            Response::Chunk { len } => len,
            Response::NotFound => bail!("provider no longer has chunk {index}"),
            Response::Error(e) => bail!("provider error: {e}"),
            other => bail!("unexpected response to chunk request: {other:?}"),
        };
        match expected {
            Some(expected) => ensure!(
                len == expected,
                "chunk {index}: provider sent {len} bytes, expected {expected}"
            ),
            None => ensure!(len <= MAX_FRAME as u64, "chunk {index} is too large"),
        }
        let mut data = vec![0u8; len as usize];
        recv.read_exact(&mut data).await?;
        Ok(data)
    };
    tokio::time::timeout(CHUNK_TIMEOUT, work)
        .await
        .with_context(|| format!("chunk {index} timed out"))?
}

async fn fetch_chunk(
    conn: Connection,
    share: ShareId,
    manifest: Arc<Manifest>,
    store: Arc<Store>,
    index: u64,
) -> Result<u64> {
    let data = request_chunk(&conn, share, index, Some(manifest.chunk_len(index))).await?;
    ensure!(
        fileio::hash_chunk(&data) == manifest.chunks[index as usize],
        "chunk {index} failed hash verification"
    );
    let offset = index * manifest.chunk_size as u64;
    tokio::task::spawn_blocking(move || store.write_all_at(&data, offset)).await??;
    Ok(index)
}

async fn finalize(st: &State, share: ShareId, opts: &Options) -> Result<PathBuf> {
    let store = st.store.clone();
    let (part, mut fin) = (st.part_path.clone(), st.final_path.clone());
    let name = st.manifest.name.clone();
    let folder = st.manifest.is_folder().then_some(share);
    let (out_dir, unique) = (opts.out_dir.clone(), opts.unique_name);
    tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        store.sync()?;
        if fin.exists() {
            // Something else took the name while this was downloading.
            fin = destination(&out_dir, &name, unique, folder)?.0;
        }
        // On Windows, a virus scanner looking at a new file can hold this up briefly.
        let mut tries = 0;
        while let Err(e) = std::fs::rename(&part, &fin) {
            tries += 1;
            if !cfg!(windows) || tries > 10 {
                return Err(e).with_context(|| format!("renaming to {}", fin.display()));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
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

/// "1 file", "12 files".
pub fn files(n: u32) -> String {
    format!("{n} {}", if n == 1 { "file" } else { "files" })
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
