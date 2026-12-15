//! Download side: fetch a share from its sender and from every contact who has it too
//! (swarm), verify every chunk, resume after failures.
//!
//! The coordinator's tracker says which contacts have announced the share, complete or in
//! part. Each source gets its own connection and its own requests; what one doesn't have or
//! fails to send is asked of another. While running, the parts already verified are offered
//! to others in turn.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    fs::OpenOptions,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint, EndpointAddr, EndpointId,
    endpoint::{Connection, ConnectionError},
};
use swarmshare_proto::{
    ALPN, MAX_FRAME, Manifest, Request, Response, ShareId, Ticket, folder::FileList, have_from_bits,
};
use tokio::{sync::watch, task::JoinSet};
use tracing::debug;

use crate::{
    coordinator::{Coordinator, Gate},
    fileio::{self, Store},
    net, seeds,
    send::{CLOSE_NOT_A_CONTACT, Have, Provider},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// How long the sender has to answer before contacts who have the share are asked too.
const SENDER_HEAD_START: Duration = Duration::from_secs(3);
/// Most devices downloaded from at once.
const MAX_SOURCES: usize = 8;
/// How often the tracker is asked who else has the share, and partial sources what they hold.
const REFRESH_EVERY: Duration = Duration::from_secs(20);
const ANNOUNCE_EVERY: Duration = Duration::from_secs(300);
/// A source that failed is left alone this long.
const COOL_DOWN: Duration = Duration::from_secs(60);
/// With nothing arriving and nothing asked for this long, start over (with backoff).
const STALLED_AFTER: Duration = Duration::from_secs(90);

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

#[derive(Clone)]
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
    /// Asks who else has the share, and announces this device as having (part of) it.
    pub tracker: Option<Tracker>,
    /// Serves the verified parts to other contacts while downloading, and the whole once
    /// done.
    pub provider: Option<Provider>,
    /// Where to remember finished downloads so they are offered again after a restart.
    pub seed_dir: Option<PathBuf>,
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
    /// Devices it is downloading from right now.
    pub sources: usize,
    /// How many of them go through the relay.
    pub relayed: usize,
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
    /// For a folder: the file list, and as received.
    list: Option<(FileList, Vec<u8>)>,
    /// The same as `done`, for serving.
    have: Arc<Have>,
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
    let _partial = PartialGuard(opts.provider.clone(), ticket.share);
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

/// Who else has a share.
#[derive(Clone)]
pub enum Tracker {
    Coordinator(Box<Coordinator>),
    /// These devices, for tests.
    #[cfg(test)]
    Fixed(Vec<EndpointAddr>),
}

/// Stops offering an unfinished download when it ends (done, failed or cancelled).
struct PartialGuard(Option<Provider>, ShareId);

impl Drop for PartialGuard {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            p.remove_partial(&self.1);
        }
    }
}

/// A source said it doesn't have the share.
#[derive(Debug)]
struct NotShared;

impl fmt::Display for NotShared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not sharing this")
    }
}

impl std::error::Error for NotShared {}

fn rejected(conn: &Connection) -> bool {
    matches!(
        conn.close_reason(),
        Some(ConnectionError::ApplicationClosed(ref c)) if u64::from(c.error_code) == CLOSE_NOT_A_CONTACT as u64
    )
}

async fn connect(endpoint: &Endpoint, to: EndpointAddr) -> Result<Connection> {
    tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(to, ALPN))
        .await
        .context("timed out connecting")?
        .context("failed to connect")
}

/// How to reach a device the tracker named: through the relay this device uses (all devices
/// of one coordinator share it); iroh finds the direct way from there.
fn addr_of(endpoint: &Endpoint, id: EndpointId) -> EndpointAddr {
    let mut addr = EndpointAddr::new(id);
    if let Some(relay) = endpoint.addr().relay_urls().next() {
        addr = addr.with_relay_url(relay.clone());
    }
    addr
}

/// Contacts the tracker lists for the share (other than this device), and how to reach them.
async fn tracked(
    tracker: &Tracker,
    endpoint: &Endpoint,
    share: ShareId,
    gate: &Gate,
) -> Result<Vec<EndpointAddr>> {
    let me = endpoint.id();
    let found: Vec<EndpointAddr> = match tracker {
        Tracker::Coordinator(c) => c
            .peers(share)
            .await?
            .peers
            .into_iter()
            .map(|p| addr_of(endpoint, p.endpoint_id))
            .collect(),
        #[cfg(test)]
        Tracker::Fixed(addrs) => addrs.clone(),
    };
    Ok(found
        .into_iter()
        .filter(|a| a.id != me && gate.allows(&a.id))
        .collect())
}

fn announce(opts: &Options, share: ShareId, complete: bool) {
    if let Some(Tracker::Coordinator(t)) = opts.tracker.clone() {
        tokio::spawn(async move {
            if let Err(e) = t.announce(share, complete).await {
                debug!("announce failed: {e:#}");
            }
        });
    }
}

async fn attempt(
    endpoint: &Endpoint,
    ticket: &Ticket,
    opts: &Options,
    state: &mut Option<State>,
) -> Result<PathBuf> {
    let mut first = None;
    if state.is_none() {
        let (conn, st) = find_manifest(endpoint, ticket, opts).await?;
        if let Some(p) = &opts.provider {
            p.add_store(
                (*st.manifest).clone(),
                st.store.clone(),
                st.list.as_ref().map(|l| l.1.clone()),
                st.list.as_ref().map(|l| l.0.file_count() as u32),
                Some(st.have.clone()),
            );
        }
        if opts.provider.is_some() {
            announce(opts, ticket.share, false);
        }
        *state = Some(st);
        first = Some(conn);
    }
    let st = state.as_mut().expect("state initialized above");
    swarm(endpoint, ticket, st, opts, first).await?;
    if let Some(p) = &opts.provider {
        // A folder can't be renamed on Windows while files in it are open.
        p.remove_partial(&ticket.share);
    }
    let path = finalize(st, ticket.share, opts).await?;
    keep_offering(st, &path, opts);
    Ok(path)
}

/// Offers a finished download to contacts who fetch it too, now and after restarts.
fn keep_offering(st: &State, path: &Path, opts: &Options) {
    let Some(provider) = &opts.provider else {
        return;
    };
    let seed = seeds::Seed {
        path: path.to_owned(),
        manifest: (*st.manifest).clone(),
        list: st.list.as_ref().map(|l| l.1.clone()),
    };
    match seeds::serve(provider, &seed) {
        Ok(()) => {
            announce(opts, seed.manifest.id(), true);
            if let Some(dir) = &opts.seed_dir
                && let Err(e) = seeds::save(dir, &seed)
            {
                debug!("remembering a received file: {e:#}");
            }
        }
        Err(e) => debug!("offering a received file: {e:#}"),
    }
}

/// Gets the manifest (and a folder's file list) from the sender or, if it is slow to
/// answer or gone, from a contact who has the share too. The share id proves either is the
/// right one.
async fn find_manifest(
    endpoint: &Endpoint,
    ticket: &Ticket,
    opts: &Options,
) -> Result<(Connection, State)> {
    let share = ticket.share;
    let sender = ticket.provider.id;
    let try_one = |addr: EndpointAddr, delay: Duration| {
        let endpoint = endpoint.clone();
        let opts = opts.clone();
        async move {
            tokio::time::sleep(delay).await;
            let id = addr.id;
            let r = async {
                let conn = connect(&endpoint, addr).await?;
                match prepare(&conn, share, &opts).await {
                    Ok(st) => Ok((conn, st)),
                    Err(e) => {
                        let refused = rejected(&conn);
                        conn.close(0u32.into(), b"done");
                        Err(if refused { fatal("refused") } else { e })
                    }
                }
            }
            .await;
            (id, r)
        }
    };
    let mut tries = JoinSet::new();
    tries.spawn(try_one(ticket.provider.clone(), Duration::ZERO));
    let mut lookup = JoinSet::new();
    if let Some(t) = opts.tracker.clone() {
        let (gate, endpoint) = (opts.gate.clone(), endpoint.clone());
        lookup.spawn(async move { tracked(&t, &endpoint, share, &gate).await });
    }
    let (mut tried, mut not_shared, mut sender_refused) = (1usize, 0usize, false);
    let mut last: Option<anyhow::Error> = None;
    loop {
        tokio::select! {
            Some(found) = lookup.join_next() => match found? {
                Ok(addrs) => {
                    // The sender first: others only if it hasn't answered in a moment.
                    for addr in addrs.into_iter().filter(|a| a.id != sender).take(MAX_SOURCES) {
                        tried += 1;
                        tries.spawn(try_one(addr, SENDER_HEAD_START));
                    }
                }
                Err(e) => debug!("tracker: {e:#}"),
            },
            Some(done) = tries.join_next() => {
                let (id, r) = done?;
                match r {
                    Ok(found) => {
                        tries.abort_all();
                        return Ok(found);
                    }
                    // The share itself can't be used: the same from anyone.
                    Err(e) if e.is::<Fatal>() && e.to_string() != "refused" => return Err(e),
                    Err(e) => {
                        if e.is::<Fatal>() && id == sender {
                            sender_refused = true;
                        } else if e.is::<NotShared>() {
                            not_shared += 1;
                        }
                        debug!("manifest from {}: {e:#}", id.fmt_short());
                        last = Some(e);
                    }
                }
            },
            else => break,
        }
    }
    if sender_refused && tried == 1 {
        return Err(fatal(
            "the sender hasn't added you as a contact (or removed you)",
        ));
    }
    if not_shared + usize::from(sender_refused) == tried {
        return Err(fatal(
            "the sender is no longer sharing this, and no contact of yours has it",
        ));
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("no one who has this is reachable")))
}

/// Fetches and checks the manifest, then opens (or resumes) the `.part` file or folder.
async fn prepare(conn: &Connection, share: ShareId, opts: &Options) -> Result<State> {
    let (mut send, mut recv) = conn.open_bi().await?;
    net::write_frame(&mut send, &Request::GetManifest { share }).await?;
    send.finish()?;
    let manifest = match net::read_frame::<Response>(&mut recv, MAX_FRAME).await? {
        Response::Manifest(m) => m,
        Response::NotFound => return Err(NotShared.into()),
        other => bail!("unexpected response to manifest request: {other:?}"),
    };
    ensure!(
        manifest.id() == share,
        "a device sent a manifest that does not match the ticket"
    );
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
            Some((list, bytes))
        }
        None => None,
    };

    let (final_path, part_path) = destination(
        &opts.out_dir,
        &manifest.name,
        opts.unique_name,
        list.is_some().then_some(share),
    )?;
    let folder_list = list.as_ref().map(|l| l.0.clone());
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
        tokio::task::spawn_blocking(move || open_part(&pp, &m, folder_list.as_ref(), quiet))
            .await??;
    let done_bytes = (0..done.len() as u64)
        .filter(|i| done[*i as usize])
        .map(|i| manifest.chunk_len(i))
        .sum();
    opts.report(|p| p.done = done_bytes);
    Ok(State {
        manifest,
        store: Arc::new(store),
        list,
        have: Arc::new(Have::new(&done)),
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

/// A device being downloaded from.
fn report_sources(opts: &Options, sources: &HashMap<EndpointId, Source>) {
    let n = sources.len();
    let relayed = sources
        .values()
        .filter(|s| crate::net::route(&s.conn) == Some(crate::net::Route::Relay))
        .count();
    opts.report(|p| {
        p.sources = n;
        p.relayed = relayed;
    });
}

struct Source {
    conn: Connection,
    /// What it holds; `None` when it holds everything (or is too old to say).
    have: Option<Vec<bool>>,
    in_flight: usize,
    strikes: u32,
}

impl Source {
    fn has(&self, index: u64) -> bool {
        self.have
            .as_ref()
            .is_none_or(|h| h.get(index as usize).copied().unwrap_or(false))
    }
}

/// A connected source and what it holds.
type Joined = (Connection, Option<Vec<bool>>);

/// Asks a source what it holds. `Ok(None)`: all of it (or an app too old to say).
async fn ask_have(conn: &Connection, share: ShareId, chunks: usize) -> Result<Option<Vec<bool>>> {
    let work = async {
        let (mut send, mut recv) = conn.open_bi().await?;
        net::write_frame(&mut send, &Request::GetHave { share }).await?;
        send.finish()?;
        net::read_frame::<Response>(&mut recv, chunks / 8 + 64).await
    };
    match tokio::time::timeout(CHUNK_TIMEOUT, work).await {
        Ok(Ok(Response::Have(bits))) => Ok(Some(have_from_bits(&bits, chunks)?)),
        Ok(Ok(Response::NotFound)) => Err(NotShared.into()),
        Ok(Ok(other)) => bail!("unexpected answer: {other:?}"),
        // Apps before 0.8 drop the stream: they only ever serve whole shares.
        Ok(Err(_)) if conn.close_reason().is_none() => Ok(None),
        Ok(Err(e)) => Err(e),
        Err(_) => bail!("timed out"),
    }
}

/// Why a chunk didn't come.
enum Miss {
    /// The source doesn't have it (yet).
    Absent,
    Failed(anyhow::Error),
}

/// Fetches every missing chunk from the sender and from contacts who have the share,
/// spreading the requests across them.
async fn swarm(
    endpoint: &Endpoint,
    ticket: &Ticket,
    st: &mut State,
    opts: &Options,
    first: Option<Connection>,
) -> Result<()> {
    let share = ticket.share;
    let chunks = st.done.len();
    let mut queue: VecDeque<u64> = (0..chunks as u64)
        .filter(|i| !st.done[*i as usize])
        .collect();
    if queue.is_empty() {
        return Ok(());
    }
    // Start somewhere different from others fetching the same share, so that they have
    // something to give each other.
    let shift = (jitter().as_millis() as usize * 7919) % queue.len();
    queue.rotate_left(shift);

    let per_source = opts.parallel.max(1);
    let mut sources: HashMap<EndpointId, Source> = HashMap::new();
    let mut cool: HashMap<EndpointId, Instant> = HashMap::new();
    let mut connecting: HashSet<EndpointId> = HashSet::new();
    let mut joins: JoinSet<(EndpointId, Result<Joined>)> = JoinSet::new();
    let mut fetches: JoinSet<(EndpointId, u64, Result<(), Miss>)> = JoinSet::new();
    let mut haves: JoinSet<(EndpointId, Result<Option<Vec<bool>>>)> = JoinSet::new();
    let mut lookups: JoinSet<Result<Vec<EndpointAddr>>> = JoinSet::new();
    let mut sender_refused = false;

    let join = |joins: &mut JoinSet<_>,
                connecting: &mut HashSet<EndpointId>,
                addr: EndpointAddr,
                conn: Option<Connection>| {
        let id = addr.id;
        connecting.insert(id);
        let endpoint = endpoint.clone();
        joins.spawn(async move {
            let r = async {
                let conn = match conn {
                    Some(c) => c,
                    None => connect(&endpoint, addr).await?,
                };
                match ask_have(&conn, share, chunks).await {
                    Ok(have) => Ok((conn, have)),
                    Err(e) => {
                        let refused = rejected(&conn);
                        conn.close(0u32.into(), b"done");
                        Err(if refused { fatal("refused") } else { e })
                    }
                }
            }
            .await;
            (id, r)
        });
    };
    // The device that gave the manifest; and the sender too, if that wasn't it.
    let mut from_sender = false;
    if let Some(conn) = first {
        from_sender = conn.remote_id() == ticket.provider.id;
        let addr = EndpointAddr::new(conn.remote_id());
        join(&mut joins, &mut connecting, addr, Some(conn));
    }
    if !from_sender {
        join(&mut joins, &mut connecting, ticket.provider.clone(), None);
    }
    let lookup = |lookups: &mut JoinSet<_>| {
        if let Some(t) = opts.tracker.clone() {
            let (gate, endpoint) = (opts.gate.clone(), endpoint.clone());
            lookups.spawn(async move { tracked(&t, &endpoint, share, &gate).await });
        }
    };
    lookup(&mut lookups);

    let mut ticker = tokio::time::interval(Duration::from_millis(500));
    let mut refresh =
        tokio::time::interval_at(tokio::time::Instant::now() + REFRESH_EVERY, REFRESH_EVERY);
    let mut announce_tick =
        tokio::time::interval_at(tokio::time::Instant::now() + ANNOUNCE_EVERY, ANNOUNCE_EVERY);
    let start = Instant::now();
    let start_bytes = st.done_bytes;
    let (mut last_tick, mut last_bytes, mut rate) = (Instant::now(), st.done_bytes, 0.0f64);
    let mut last_progress = Instant::now();
    opts.report(|p| p.phase = Phase::Transferring);

    let result = loop {
        // Hand out work: each source asks for chunks it has, up to its share of requests.
        for (id, src) in sources.iter_mut() {
            while src.in_flight < per_source {
                let Some(pos) = queue.iter().position(|i| src.has(*i)) else {
                    break;
                };
                let index = queue.remove(pos).expect("found");
                src.in_flight += 1;
                let (conn, manifest, store, id) =
                    (src.conn.clone(), st.manifest.clone(), st.store.clone(), *id);
                fetches.spawn(async move {
                    (
                        id,
                        index,
                        fetch_chunk(conn, share, manifest, store, index).await,
                    )
                });
            }
        }
        if st.done_count() == chunks {
            break Ok(());
        }
        if sources.is_empty() && joins.is_empty() && lookups.is_empty() && fetches.is_empty() {
            if sender_refused && cool.len() <= 1 {
                break Err(fatal(
                    "the sender hasn't added you as a contact (or removed you)",
                ));
            }
            break Err(anyhow::anyhow!(
                "no one who has this is reachable right now"
            ));
        }
        if fetches.is_empty() && last_progress.elapsed() > STALLED_AFTER {
            break Err(anyhow::anyhow!(
                "the devices that have this are missing the parts still needed"
            ));
        }
        tokio::select! {
            Some(joined) = fetches.join_next() => {
                let (id, index, r) = joined?;
                if let Some(src) = sources.get_mut(&id) {
                    src.in_flight -= 1;
                }
                match r {
                    Ok(()) => {
                        st.done[index as usize] = true;
                        st.have.set(index);
                        st.done_bytes += st.manifest.chunk_len(index);
                        last_progress = Instant::now();
                        let done = st.done_bytes;
                        opts.report(|p| p.done = done);
                    }
                    Err(miss) => {
                        queue.push_front(index);
                        let drop_it = match (miss, sources.get_mut(&id)) {
                            (Miss::Absent, Some(src)) => {
                                let have = src.have.get_or_insert_with(|| vec![true; chunks]);
                                have[index as usize] = false;
                                false
                            }
                            (Miss::Failed(e), Some(src)) => {
                                debug!("chunk {index} from {}: {e:#}", id.fmt_short());
                                src.strikes += 1;
                                src.strikes >= 3 || src.conn.close_reason().is_some()
                            }
                            (_, None) => false,
                        };
                        if drop_it && let Some(src) = sources.remove(&id) {
                            if rejected(&src.conn) && id == ticket.provider.id {
                                sender_refused = true;
                            }
                            src.conn.close(0u32.into(), b"failing");
                            cool.insert(id, Instant::now());
                            report_sources(opts, &sources);
                        }
                    }
                }
            }
            Some(joined) = joins.join_next() => {
                let (id, r) = joined?;
                connecting.remove(&id);
                match r {
                    Ok((conn, have)) => {
                        sources.insert(id, Source { conn, have, in_flight: 0, strikes: 0 });
                        report_sources(opts, &sources);
                    }
                    Err(e) => {
                        debug!("source {}: {e:#}", id.fmt_short());
                        if e.is::<Fatal>() && id == ticket.provider.id {
                            sender_refused = true;
                        }
                        cool.insert(id, Instant::now());
                    }
                }
            }
            Some(found) = lookups.join_next() => {
                match found? {
                    Ok(addrs) => {
                        for addr in addrs {
                            let id = addr.id;
                            let busy = sources.contains_key(&id) || connecting.contains(&id);
                            let cooling = cool.get(&id).is_some_and(|t| t.elapsed() < COOL_DOWN);
                            if busy || cooling || sources.len() + connecting.len() >= MAX_SOURCES {
                                continue;
                            }
                            join(&mut joins, &mut connecting, addr, None);
                        }
                    }
                    Err(e) => debug!("tracker: {e:#}"),
                }
            }
            Some(joined) = haves.join_next() => {
                let (id, r) = joined?;
                match r {
                    Ok(have) => {
                        if let Some(src) = sources.get_mut(&id) {
                            src.have = have;
                        }
                    }
                    Err(e) if e.is::<NotShared>() => {
                        if let Some(src) = sources.remove(&id) {
                            src.conn.close(0u32.into(), b"done");
                            cool.insert(id, Instant::now());
                            report_sources(opts, &sources);
                        }
                    }
                    Err(e) => debug!("have from {}: {e:#}", id.fmt_short()),
                }
            }
            _ = refresh.tick() => {
                lookup(&mut lookups);
                // The sender again, if it dropped out.
                let sender = ticket.provider.id;
                if !sources.contains_key(&sender)
                    && !connecting.contains(&sender)
                    && cool.get(&sender).is_none_or(|t| t.elapsed() >= COOL_DOWN)
                    && !sender_refused
                {
                    join(&mut joins, &mut connecting, ticket.provider.clone(), None);
                }
                // Partial sources have more by now.
                for (id, src) in &sources {
                    if src.have.is_some() {
                        let (id, conn) = (*id, src.conn.clone());
                        haves.spawn(async move { (id, ask_have(&conn, share, chunks).await) });
                    }
                }
            }
            _ = announce_tick.tick() => {
                if opts.provider.is_some() {
                    announce(opts, share, false);
                }
            }
            _ = ticker.tick() => {
                let secs = last_tick.elapsed().as_secs_f64().max(0.001);
                let instant = (st.done_bytes - last_bytes) as f64 / secs;
                rate = if rate == 0.0 { instant } else { 0.7 * rate + 0.3 * instant };
                (last_tick, last_bytes) = (Instant::now(), st.done_bytes);
                opts.report(|p| p.rate = rate);
                // Paths change (relay to direct after hole punching).
                report_sources(opts, &sources);
                if !opts.quiet {
                    print_progress(st, start, start_bytes, sources.len());
                }
            }
        }
    };
    for src in sources.values() {
        src.conn.close(0u32.into(), b"done");
    }
    opts.report(|p| {
        p.sources = 0;
        p.relayed = 0;
    });
    if !opts.quiet {
        print_progress(st, start, start_bytes, 0);
        eprintln!();
    }
    result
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
            Response::NotFound => return Err(NotShared.into()),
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
) -> Result<(), Miss> {
    let data = request_chunk(&conn, share, index, Some(manifest.chunk_len(index)))
        .await
        .map_err(|e| {
            if e.is::<NotShared>() {
                Miss::Absent
            } else {
                Miss::Failed(e)
            }
        })?;
    if fileio::hash_chunk(&data) != manifest.chunks[index as usize] {
        return Err(Miss::Failed(anyhow::anyhow!(
            "chunk {index} failed hash verification"
        )));
    }
    let offset = index * manifest.chunk_size as u64;
    tokio::task::spawn_blocking(move || store.write_all_at(&data, offset))
        .await
        .map_err(|e| Miss::Failed(e.into()))?
        .map_err(|e| Miss::Failed(e.into()))?;
    Ok(())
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

fn print_progress(st: &State, start: Instant, start_bytes: u64, sources: usize) {
    let total = st.manifest.size.max(1);
    let pct = st.done_bytes as f64 * 100.0 / total as f64;
    let elapsed = start.elapsed().as_secs_f64().max(0.001);
    let rate = (st.done_bytes - start_bytes) as f64 / elapsed;
    let from = match sources {
        0 => String::new(),
        1 => "  from 1 device".to_owned(),
        n => format!("  from {n} devices"),
    };
    eprint!(
        "\r{pct:5.1}%  {} / {}  {}/s{from}   ",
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
