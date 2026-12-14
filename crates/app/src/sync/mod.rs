//! Replicated folders: a folder kept the same on every member's device.
//!
//! Everything travels directly between members' devices; no server ever holds a copy.
//! Each device talks only to members who are also its mutual contacts, and passes on what it
//! has, so changes reach members who aren't each other's contacts through those who are.
//!
//! Per folder, one worker task finds local changes (by scanning) and writes what others
//! changed. Per member device, one connection carries the changes as signed records and,
//! on separate streams, the file blocks.

pub mod disk;
pub mod index;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint, EndpointAddr, PublicKey, SecretKey,
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
pub use swarmshare_proto::sync::ALPN;
use swarmshare_proto::{
    Hash,
    sync::{
        BlockRequest, BlockResponse, FolderId, FolderState, MAX_FOLDERS, MAX_MESSAGE,
        MAX_RECORDS_PER_MESSAGE, Member, Membership, Message, Open, RecordKind, Signed,
        check_block_request,
    },
};
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, info, warn};

use self::{
    disk::{Change, Incoming, Known},
    index::{Folder, Outcome, PeerPos},
};
use crate::{coordinator::Gate, net, send::CLOSE_NOT_A_CONTACT};

/// How often each folder is checked for changes made on this device.
const SCAN_EVERY: Duration = Duration::from_secs(10);
/// How often members who aren't connected are tried again.
const DIAL_EVERY: Duration = Duration::from_secs(30);
const CONNECT_WITHIN: Duration = Duration::from_secs(20);
const BLOCK_WITHIN: Duration = Duration::from_secs(60);
const SAVE_EVERY: Duration = Duration::from_secs(5);
const PRUNE_EVERY: Duration = Duration::from_secs(6 * 3600);
/// Blocks fetched at once, per file.
const PARALLEL_BLOCKS: usize = 8;
/// Bytes of records per message, roughly.
const RECORDS_BYTES: usize = 4 * 1024 * 1024;
const CLOSE_DUPLICATE: u32 = 3;
const DECLINED_FILE: &str = "declined";
const INVITES_FILE: &str = "invites";

/// Folders this device keeps in step with other members.
#[derive(Clone)]
pub struct Folders(Arc<Inner>);

impl std::fmt::Debug for Folders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Folders")
    }
}

struct Inner {
    key: SecretKey,
    data_dir: PathBuf,
    gate: Gate,
    repaint: Arc<dyn Fn() + Send + Sync>,
    notice: Arc<dyn Fn(String, bool) + Send + Sync>,
    state: Mutex<State>,
    /// Counts changes to any folder's records, so connections pass them on.
    changed: watch::Sender<u64>,
    /// Something changed who should be connected.
    dial_now: Notify,
    net: OnceLock<Net>,
}

/// How to reach a device: the relay is enough, iroh finds the direct way from there.
pub type AddrOf = Arc<dyn Fn(PublicKey) -> EndpointAddr + Send + Sync>;

struct Net {
    endpoint: Endpoint,
    addr_of: AddrOf,
    runtime: tokio::runtime::Handle,
}

#[derive(Default)]
struct State {
    folders: HashMap<FolderId, Slot>,
    invites: Vec<Invite>,
    declined: HashSet<FolderId>,
    peers: HashMap<PublicKey, Peer>,
    dialing: HashSet<PublicKey>,
}

struct Slot {
    folder: Folder,
    wake: Arc<Notify>,
    dirty: bool,
    /// Receive-only: changes on this device that aren't shared.
    ignored: HashMap<String, Known>,
    /// Why it is stopped, if it is.
    error: Option<String>,
    busy: Option<String>,
    skipped: usize,
    last_scan: Option<Instant>,
    progress: Progress,
}

/// How far receiving has come since the folder last had nothing waiting.
#[derive(Debug, Default)]
struct Progress {
    /// Sizes of the files written so far.
    applied: u64,
    /// Bytes of the file being received now.
    current: u64,
    /// Recent (time, bytes done), for the speed.
    samples: VecDeque<(Instant, u64)>,
}

/// The speed is measured over this long.
const RATE_WINDOW: Duration = Duration::from_secs(5);

impl Progress {
    fn done(&self) -> u64 {
        self.applied + self.current
    }

    /// Bytes per second over the last few seconds.
    fn rate(&mut self, now: Instant) -> f64 {
        let done = self.done();
        if self
            .samples
            .back()
            .is_none_or(|(t, _)| now.duration_since(*t) >= Duration::from_millis(250))
        {
            self.samples.push_back((now, done));
        }
        while self.samples.len() > 2
            && self
                .samples
                .front()
                .is_some_and(|(t, _)| now.duration_since(*t) > RATE_WINDOW)
        {
            self.samples.pop_front();
        }
        match self.samples.front() {
            Some((t, d)) if now.duration_since(*t) >= Duration::from_millis(500) => {
                done.saturating_sub(*d) as f64 / now.duration_since(*t).as_secs_f64()
            }
            _ => 0.0,
        }
    }
}

struct Peer {
    conn: Connection,
    dialed: bool,
    out: mpsc::UnboundedSender<Message>,
    /// Folders the peer said it has, with its history epoch.
    has: HashMap<FolderId, FolderState>,
}

#[derive(Debug, Clone)]
pub struct Invite {
    pub signed: Signed<Membership>,
    pub membership: Membership,
    pub from: PublicKey,
}

/// What the window shows about a folder.
#[derive(Debug, Clone)]
pub struct FolderView {
    pub id: FolderId,
    pub name: String,
    pub root: PathBuf,
    pub mine: bool,
    pub can_edit: bool,
    pub removed: bool,
    pub members: Vec<MemberView>,
    pub files: usize,
    pub bytes: u64,
    pub waiting: usize,
    pub waiting_bytes: u64,
    /// Received since the folder last had nothing waiting, out of `total` (files written
    /// meanwhile plus everything still waiting).
    pub received: u64,
    pub total: u64,
    /// Bytes per second while receiving.
    pub rate: f64,
    pub error: Option<String>,
    pub busy: Option<String>,
    pub not_shared: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone)]
pub struct MemberView {
    pub device: PublicKey,
    pub can_edit: bool,
    pub owner: bool,
    pub connected: bool,
}

#[derive(Debug, Clone)]
pub struct InviteView {
    pub folder: FolderId,
    pub name: String,
    pub owner: PublicKey,
    pub from: PublicKey,
    pub can_edit: bool,
    pub members: usize,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Folders {
    /// Loads the folders kept on this device. Nothing connects until [`Folders::start`].
    pub fn new(
        key: SecretKey,
        data_dir: PathBuf,
        gate: Gate,
        repaint: Arc<dyn Fn() + Send + Sync>,
        notice: impl Fn(String, bool) + Send + Sync + 'static,
    ) -> Self {
        let mut state = State::default();
        let dir = data_dir.join("sync");
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                if e.path().extension().is_some_and(|x| x == "state") {
                    match Folder::load(&e.path()) {
                        Ok(f) => {
                            state.folders.insert(f.id, Slot::new(f));
                        }
                        Err(e) => warn!("{e:#}"),
                    }
                }
            }
        }
        if let Ok(b) = std::fs::read(dir.join(INVITES_FILE)) {
            let saved: Vec<(Signed<Membership>, PublicKey)> =
                postcard::from_bytes(&b).unwrap_or_default();
            for (signed, from) in saved {
                if let Ok(membership) = signed.open_membership()
                    && !state.folders.contains_key(&membership.folder)
                {
                    state.invites.push(Invite {
                        signed,
                        membership,
                        from,
                    });
                }
            }
        }
        if let Ok(b) = std::fs::read(dir.join(DECLINED_FILE)) {
            state.declined = postcard::from_bytes::<Vec<FolderId>>(&b)
                .unwrap_or_default()
                .into_iter()
                .collect();
        }
        Self(Arc::new(Inner {
            key,
            data_dir,
            gate,
            repaint,
            notice: Arc::new(notice),
            state: Mutex::new(state),
            changed: watch::channel(0).0,
            dial_now: Notify::new(),
            net: OnceLock::new(),
        }))
    }

    /// Goes online: starts the folder workers and connects to members.
    pub fn start(&self, endpoint: Endpoint, addr_of: AddrOf) {
        let net = Net {
            endpoint,
            addr_of,
            runtime: tokio::runtime::Handle::current(),
        };
        if self.0.net.set(net).is_err() {
            return;
        }
        let ids: Vec<FolderId> = self.lock().folders.keys().copied().collect();
        for id in ids {
            self.spawn_worker(id);
        }
        let this = self.clone();
        tokio::spawn(async move { this.dial_loop().await });
        let this = self.clone();
        tokio::spawn(async move { this.save_loop().await });
    }

    /// Saves everything; for quitting.
    pub fn save_all(&self) {
        let mut st = self.lock();
        for slot in st.folders.values_mut() {
            if let Err(e) = slot.folder.save(&self.0.data_dir) {
                warn!("saving folder state: {e:#}");
            }
            slot.dirty = false;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.state.lock().expect("poisoned")
    }

    fn me(&self) -> PublicKey {
        self.0.key.public()
    }

    /// This device.
    pub fn id(&self) -> PublicKey {
        self.me()
    }

    fn repaint(&self) {
        (self.0.repaint)();
    }

    fn notice(&self, text: String, error: bool) {
        (self.0.notice)(text, error);
    }

    fn spawn(&self, f: impl Future<Output = ()> + Send + 'static) {
        if let Some(net) = self.0.net.get() {
            net.runtime.spawn(f);
        }
    }

    fn spawn_worker(&self, id: FolderId) {
        let this = self.clone();
        self.spawn(async move { this.worker(id).await });
    }

    fn bump(&self) {
        self.0.changed.send_modify(|v| *v += 1);
    }

    // ----- what the window asks for -----

    pub fn view(&self) -> (Vec<FolderView>, Vec<InviteView>) {
        let mut guard = self.lock();
        let me = self.me();
        let now = Instant::now();
        let st = &mut *guard;
        let peers = &st.peers;
        let mut folders: Vec<FolderView> = st
            .folders
            .values_mut()
            .map(|s| {
                if s.folder.needed.is_empty() {
                    s.progress = Progress::default();
                }
                let rate = s.progress.rate(now);
                let f = &s.folder;
                let m = &f.membership;
                let (mut files, mut bytes) = (0, 0);
                for r in f.live() {
                    if let RecordKind::File { size, .. } = r.kind {
                        files += 1;
                        bytes += size;
                    }
                }
                let waiting_bytes = f
                    .needed
                    .values()
                    .map(|n| match n.record.kind {
                        RecordKind::File { size, .. } => size,
                        _ => 0,
                    })
                    .sum();
                let connected = |d: &PublicKey| {
                    *d == me || peers.get(d).is_some_and(|p| p.has.contains_key(&f.id))
                };
                let members = std::iter::once(MemberView {
                    device: m.owner,
                    can_edit: true,
                    owner: true,
                    connected: connected(&m.owner),
                })
                .chain(m.members.iter().map(|x| MemberView {
                    device: x.device,
                    can_edit: x.can_edit,
                    owner: false,
                    connected: connected(&x.device),
                }))
                .collect();
                FolderView {
                    id: f.id,
                    name: m.name.clone(),
                    root: f.root.clone(),
                    mine: m.owner == me,
                    can_edit: m.can_edit(&me),
                    removed: f.removed,
                    members,
                    files,
                    bytes,
                    waiting: f.needed.len(),
                    waiting_bytes,
                    received: s.progress.done(),
                    total: s.progress.applied + waiting_bytes,
                    rate,
                    error: s.error.clone(),
                    busy: s.busy.clone(),
                    not_shared: s.ignored.len(),
                    skipped: s.skipped,
                }
            })
            .collect();
        folders.sort_by_key(|a| a.name.to_lowercase());
        let invites = st
            .invites
            .iter()
            .map(|i| InviteView {
                folder: i.membership.folder,
                name: i.membership.name.clone(),
                owner: i.membership.owner,
                from: i.from,
                can_edit: i.membership.can_edit(&me),
                members: i.membership.members.len() + 1,
            })
            .collect();
        (folders, invites)
    }

    /// Shares a folder on this device with the given members (device, can edit).
    pub fn create(&self, root: PathBuf, members: Vec<(PublicKey, bool)>) -> Result<FolderId> {
        let root = std::fs::canonicalize(&root)
            .with_context(|| format!("{} can't be found", root.display()))?;
        ensure!(root.is_dir(), "{} isn't a folder", root.display());
        let name = root
            .file_name()
            .and_then(|n| n.to_str())
            .context("the folder has no usable name")?
            .to_owned();
        {
            let st = self.lock();
            for s in st.folders.values() {
                let other = &s.folder.root;
                ensure!(
                    !root.starts_with(other) && !other.starts_with(&root),
                    "{} is already shared, or inside a shared folder",
                    root.display()
                );
            }
        }
        let me = self.me();
        let membership = Membership {
            folder: FolderId::random(),
            name,
            owner: me,
            version: 1,
            members: members
                .into_iter()
                .filter(|(d, _)| *d != me)
                .map(|(device, can_edit)| Member { device, can_edit })
                .collect(),
        };
        membership.validate()?;
        let signed = Signed::sign(&membership, &self.0.key)?;
        let folder = Folder::new(root, signed)?;
        let id = folder.id;
        folder.save(&self.0.data_dir)?;
        self.lock().folders.insert(id, Slot::new(folder));
        self.spawn_worker(id);
        self.0.dial_now.notify_one();
        self.repaint();
        Ok(id)
    }

    /// Where a folder called `name` goes when the user picks `picked`: in it, unless the
    /// picked folder already has that name (then it's the folder itself).
    pub fn target(picked: &Path, name: &str) -> PathBuf {
        if picked.file_name().is_some_and(|n| n == name) {
            picked.to_owned()
        } else {
            picked.join(name)
        }
    }

    /// Whether `root` exists with files in it (ignoring the system's own hidden files).
    pub fn has_files(root: &Path) -> bool {
        std::fs::read_dir(root).is_ok_and(|entries| {
            entries.flatten().any(|e| {
                let n = e.file_name();
                !matches!(
                    n.to_str(),
                    Some(".DS_Store" | ".localized" | "desktop.ini" | "Thumbs.db")
                )
            })
        })
    }

    /// Creates `root` if needed, and checks it doesn't overlap another shared folder.
    fn check_root(st: &State, root: &Path, except: Option<FolderId>) -> Result<PathBuf> {
        std::fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
        let root = std::fs::canonicalize(root)?;
        for s in st.folders.values().filter(|s| Some(s.folder.id) != except) {
            let other = &s.folder.root;
            ensure!(
                !root.starts_with(other) && !other.starts_with(&root),
                "{} overlaps another shared folder ({})",
                root.display(),
                other.display()
            );
        }
        Ok(root)
    }

    /// Joins a folder someone shared, keeping it in `root`. Files already in `root` stay, and
    /// an editor's are shared with the others. One with the same name as a shared file but
    /// other content is kept as a conflict copy or in `.swarmshare-versions`.
    pub fn accept(&self, folder: FolderId, root: PathBuf) -> Result<()> {
        let mut st = self.lock();
        let root = Self::check_root(&st, &root, None)?;
        let i = st
            .invites
            .iter()
            .position(|i| i.membership.folder == folder)
            .context("the invitation is gone")?;
        let invite = st.invites[i].clone();
        let f = Folder::new(root, invite.signed)?;
        f.save(&self.0.data_dir)?;
        st.invites.remove(i);
        st.folders.insert(folder, Slot::new(f));
        self.save_lists(&st);
        self.hello_all(&mut st);
        drop(st);
        self.spawn_worker(folder);
        self.0.dial_now.notify_one();
        self.repaint();
        Ok(())
    }

    /// Keeps a folder this device joined in another place from now on, as if it had been
    /// accepted there. The files in the old place stay where they are.
    pub fn move_to(&self, folder: FolderId, root: PathBuf) -> Result<()> {
        let mut st = self.lock();
        let root = Self::check_root(&st, &root, Some(folder))?;
        let slot = st.folders.get(&folder).context("no such folder")?;
        ensure!(
            slot.folder.membership.owner != self.me(),
            "your own shared folder can't be moved; stop sharing it and share the new place"
        );
        if slot.folder.root == root {
            return Ok(());
        }
        let f = Folder::new(root, slot.folder.signed_membership.clone())?;
        let old = st.folders.remove(&folder).context("no such folder")?;
        old.wake.notify_one();
        drop(st);
        // Starts there once the old worker has stopped, so only one works on the folder.
        let this = self.clone();
        let wake = old.wake;
        drop(old.folder);
        self.spawn(async move {
            let start = Instant::now();
            while Arc::strong_count(&wake) > 1 && start.elapsed() < Duration::from_secs(60) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if let Err(e) = f.save(&this.0.data_dir) {
                warn!("moving a shared folder: {e:#}");
            }
            let mut st = this.lock();
            st.folders.insert(folder, Slot::new(f));
            this.hello_all(&mut st);
            drop(st);
            this.spawn_worker(folder);
            this.0.dial_now.notify_one();
            this.repaint();
        });
        self.repaint();
        Ok(())
    }

    pub fn decline(&self, folder: FolderId) {
        let mut st = self.lock();
        st.invites.retain(|i| i.membership.folder != folder);
        st.declined.insert(folder);
        self.save_lists(&st);
        for p in st.peers.values() {
            let _ = p.out.send(Message::Leave { folder });
        }
        drop(st);
        self.repaint();
    }

    /// Stops keeping a folder in step. Its files stay where they are. The owner stops sharing
    /// it with everyone.
    pub fn leave(&self, folder: FolderId) -> Result<()> {
        if self.lock().folders.get(&folder).is_some_and(|s| {
            s.folder.membership.owner == self.me() && !s.folder.membership.members.is_empty()
        }) {
            self.set_members(folder, Vec::new())?;
        }
        let mut st = self.lock();
        let slot = st.folders.remove(&folder).context("no such folder")?;
        slot.wake.notify_one();
        st.declined.insert(folder);
        self.save_lists(&st);
        for p in st.peers.values() {
            let _ = p.out.send(Message::Leave { folder });
        }
        self.hello_all(&mut st);
        drop(st);
        let _ = std::fs::remove_file(Folder::file(&self.0.data_dir, &folder));
        self.repaint();
        Ok(())
    }

    /// The owner changes who's in the folder and who may change it.
    pub fn set_members(&self, folder: FolderId, members: Vec<(PublicKey, bool)>) -> Result<()> {
        let mut st = self.lock();
        let me = self.me();
        let slot = st.folders.get_mut(&folder).context("no such folder")?;
        let mut m = slot.folder.membership.clone();
        ensure!(
            m.owner == me,
            "only the folder's owner can change its members"
        );
        let old: Vec<PublicKey> = m.devices().collect();
        m.version += 1;
        m.members = members
            .into_iter()
            .filter(|(d, _)| *d != me)
            .map(|(device, can_edit)| Member { device, can_edit })
            .collect();
        m.validate()?;
        let signed = Signed::sign(&m, &self.0.key)?;
        slot.folder.update_membership(&signed)?;
        slot.dirty = true;
        // Everyone in it before or now hears of it, so those removed know.
        for d in old.into_iter().chain(m.devices()) {
            if let Some(p) = st.peers.get(&d) {
                let _ = p.out.send(Message::Membership(signed.clone()));
            }
        }
        drop(st);
        self.0.dial_now.notify_one();
        self.repaint();
        Ok(())
    }

    /// Finds a folder or invitation by the start of its id, or by its name.
    pub fn find(&self, query: &str) -> Result<FolderId> {
        let st = self.lock();
        let all = st
            .folders
            .values()
            .map(|s| (s.folder.id, s.folder.membership.name.clone()))
            .chain(
                st.invites
                    .iter()
                    .map(|i| (i.membership.folder, i.membership.name.clone())),
            );
        let q = query.to_lowercase();
        let found: Vec<FolderId> = all
            .filter(|(id, name)| id.to_string().starts_with(&q) || name.to_lowercase() == q)
            .map(|(id, _)| id)
            .collect();
        match found.as_slice() {
            [one] => Ok(*one),
            [] => bail!("no shared folder or invitation {query:?}"),
            _ => bail!("{query:?} matches several folders; use more of the id"),
        }
    }

    /// Checks for changes now rather than at the next scan.
    pub fn rescan(&self, folder: FolderId) {
        if let Some(s) = self.lock().folders.get(&folder) {
            s.wake.notify_one();
        }
    }

    /// Saves the invitations and the folders not to be invited to again.
    fn save_lists(&self, st: &State) {
        let declined: Vec<FolderId> = st.declined.iter().copied().collect();
        let invites: Vec<(&Signed<Membership>, PublicKey)> =
            st.invites.iter().map(|i| (&i.signed, i.from)).collect();
        let dir = self.0.data_dir.join("sync");
        let r = std::fs::create_dir_all(&dir)
            .map_err(anyhow::Error::from)
            .and_then(|()| {
                crate::coordinator::write_atomic(
                    &dir.join(DECLINED_FILE),
                    &postcard::to_stdvec(&declined)?,
                )?;
                crate::coordinator::write_atomic(
                    &dir.join(INVITES_FILE),
                    &postcard::to_stdvec(&invites)?,
                )
            });
        if let Err(e) = r {
            warn!("saving invitations: {e:#}");
        }
    }

    // ----- connections -----

    /// Members (who are mutual contacts) this device should be connected to.
    fn wanted(&self, st: &State) -> HashSet<PublicKey> {
        let me = self.me();
        st.folders
            .values()
            .filter(|s| !s.folder.removed)
            .flat_map(|s| s.folder.membership.devices())
            .filter(|d| *d != me && self.0.gate.allows(d))
            .collect()
    }

    async fn dial_loop(self) {
        loop {
            let (dial, close) = {
                let mut st = self.lock();
                let wanted = self.wanted(&st);
                let close: Vec<Connection> = st
                    .peers
                    .iter()
                    .filter(|(d, _)| !wanted.contains(*d))
                    .map(|(_, p)| p.conn.clone())
                    .collect();
                let dial: Vec<PublicKey> = wanted
                    .into_iter()
                    .filter(|d| !st.peers.contains_key(d) && !st.dialing.contains(d))
                    .collect();
                st.dialing.extend(dial.iter().copied());
                (dial, close)
            };
            for c in close {
                c.close(0u32.into(), b"nothing shared");
            }
            for peer in dial {
                let this = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = this.dial(peer).await {
                        debug!("folders: connecting to {}: {e:#}", peer.fmt_short());
                    }
                    this.lock().dialing.remove(&peer);
                });
            }
            tokio::select! {
                _ = tokio::time::sleep(DIAL_EVERY) => {}
                _ = self.0.dial_now.notified() => {}
            }
        }
    }

    async fn dial(&self, peer: PublicKey) -> Result<()> {
        let net = self.0.net.get().context("offline")?;
        let to = (net.addr_of)(peer);
        let conn = tokio::time::timeout(CONNECT_WITHIN, net.endpoint.connect(to, ALPN))
            .await
            .context("timed out")??;
        self.lock().dialing.remove(&peer);
        self.serve(conn, true).await
    }

    async fn save_loop(self) {
        loop {
            tokio::time::sleep(SAVE_EVERY).await;
            let mut st = self.lock();
            for slot in st.folders.values_mut().filter(|s| s.dirty) {
                slot.dirty = false;
                if let Err(e) = slot.folder.save(&self.0.data_dir) {
                    warn!("saving folder state: {e:#}");
                }
            }
        }
    }

    /// Runs one connection with a member, whoever made it.
    async fn serve(&self, conn: Connection, dialed: bool) -> Result<()> {
        let peer = conn.remote_id();
        if !self.0.gate.allows(&peer) {
            conn.close(CLOSE_NOT_A_CONTACT.into(), b"not a contact");
            return Ok(());
        }
        let (out, mut outgoing) = mpsc::unbounded_channel();
        let id = conn.stable_id();
        {
            let mut st = self.lock();
            if let Some(old) = st.peers.get(&peer) {
                // Both may have connected at once. Both sides keep the same one: the one the
                // device with the smaller id made.
                let preferred_dialer_is_me = self.me() < peer;
                let keep_new = dialed == preferred_dialer_is_me || old.dialed == dialed;
                if !keep_new {
                    conn.close(CLOSE_DUPLICATE.into(), b"duplicate");
                    return Ok(());
                }
                old.conn.close(CLOSE_DUPLICATE.into(), b"duplicate");
            }
            st.peers.insert(
                peer,
                Peer {
                    conn: conn.clone(),
                    dialed,
                    out: out.clone(),
                    has: HashMap::new(),
                },
            );
        }
        info!(
            "folders: connected to {} ({})",
            peer.fmt_short(),
            net::describe_path(&conn)
        );
        let result = self.run(&conn, peer, dialed, out, &mut outgoing).await;
        {
            let mut st = self.lock();
            if st
                .peers
                .get(&peer)
                .is_some_and(|p| p.conn.stable_id() == id)
            {
                st.peers.remove(&peer);
            }
        }
        self.repaint();
        result
    }

    async fn run(
        &self,
        conn: &Connection,
        peer: PublicKey,
        dialed: bool,
        out: mpsc::UnboundedSender<Message>,
        outgoing: &mut mpsc::UnboundedReceiver<Message>,
    ) -> Result<()> {
        // Streams the peer opens: the control stream (if it dialed) and block requests.
        let (control_tx, control_rx) = tokio::sync::oneshot::channel();
        let this = self.clone();
        let accepting = conn.clone();
        let acceptor = tokio::spawn(async move {
            let mut control_tx = Some(control_tx);
            while let Ok((send, mut recv)) = accepting.accept_bi().await {
                let Ok(open) = net::read_frame::<Open>(&mut recv, 1024).await else {
                    continue;
                };
                match open {
                    Open::Control => {
                        if let Some(tx) = control_tx.take() {
                            let _ = tx.send((send, recv));
                        }
                    }
                    Open::Block(req) => {
                        let this = this.clone();
                        tokio::spawn(async move {
                            if let Err(e) = this.serve_block(peer, req, send).await {
                                debug!("folders: serving a block: {e:#}");
                            }
                        });
                    }
                }
            }
        });
        let _acceptor = AbortOnDrop(acceptor);
        let (mut send, recv) = if dialed {
            let (mut send, recv) = conn.open_bi().await?;
            net::write_frame(&mut send, &Open::Control).await?;
            (send, recv)
        } else {
            tokio::time::timeout(CONNECT_WITHIN, control_rx)
                .await
                .context("no control stream")??
        };
        let mut incoming = read_messages(recv);
        let _ = out.send(self.hello_for(&self.lock(), &peer));
        // Per folder the peer asked for: how far it has been sent this device's history.
        let mut sent: HashMap<FolderId, u64> = HashMap::new();
        let mut changes = self.0.changed.subscribe();
        let mut check = tokio::time::interval(DIAL_EVERY);
        loop {
            tokio::select! {
                m = incoming.recv() => {
                    let Some(m) = m else { break };
                    self.handle(peer, m, &out, &mut sent)?;
                }
                m = outgoing.recv() => {
                    let Some(m) = m else { break };
                    net::write_frame(&mut send, &m).await?;
                }
                r = changes.changed() => {
                    if r.is_err() { break }
                    self.push(peer, &mut sent, &out);
                }
                _ = check.tick() => {
                    if !self.0.gate.allows(&peer) {
                        conn.close(CLOSE_NOT_A_CONTACT.into(), b"not a contact");
                        break;
                    }
                }
                _ = conn.closed() => break,
            }
        }
        Ok(())
    }

    /// The folders this device has that `peer` is in.
    fn hello_for(&self, st: &State, peer: &PublicKey) -> Message {
        Message::Hello {
            folders: st
                .folders
                .values()
                .filter(|s| !s.folder.removed)
                .map(|s| FolderState {
                    folder: s.folder.id,
                    membership_version: s.folder.membership.version,
                    epoch: s.folder.epoch,
                })
                .filter(|f| st.folders[&f.folder].folder.membership.is_member(peer))
                .collect(),
        }
    }

    fn hello_all(&self, st: &mut State) {
        for (d, p) in &st.peers {
            let _ = p.out.send(self.hello_for(st, d));
        }
    }

    fn handle(
        &self,
        peer: PublicKey,
        m: Message,
        out: &mpsc::UnboundedSender<Message>,
        sent: &mut HashMap<FolderId, u64>,
    ) -> Result<()> {
        let me = self.me();
        match m {
            Message::Hello { folders } => {
                ensure!(folders.len() <= MAX_FOLDERS, "too many folders");
                let mut st = self.lock();
                let has: HashMap<FolderId, FolderState> =
                    folders.iter().map(|f| (f.folder, *f)).collect();
                for slot in st.folders.values().filter(|s| !s.folder.removed) {
                    let f = &slot.folder;
                    let theirs = has.get(&f.id);
                    let member = f.membership.is_member(&peer);
                    let behind = theirs.is_none_or(|t| t.membership_version < f.membership.version);
                    // Members who don't have it yet are invited; former members who still
                    // have it learn they were removed.
                    if behind && (member || theirs.is_some()) {
                        let _ = out.send(Message::Membership(f.signed_membership.clone()));
                    }
                    if let Some(t) = theirs
                        && member
                    {
                        let pos = f.received.get(&peer).copied().unwrap_or_default();
                        let after = if pos.epoch == t.epoch { pos.through } else { 0 };
                        let _ = out.send(Message::Want {
                            folder: f.id,
                            epoch: t.epoch,
                            after,
                        });
                    }
                }
                // A folder newly in common, or whose history started over on the peer (it was
                // moved or rebuilt there): say so, so the peer asks for this side's changes too.
                let mine = |f: &FolderId| st.folders.get(f).is_some_and(|s| !s.folder.removed);
                let new_in_common = st.peers.get(&peer).is_some_and(|p| {
                    has.iter().any(|(f, t)| {
                        mine(f) && p.has.get(f).is_none_or(|old| old.epoch != t.epoch)
                    })
                });
                if new_in_common {
                    let _ = out.send(self.hello_for(&st, &peer));
                }
                if let Some(p) = st.peers.get_mut(&peer) {
                    p.has = has;
                }
                drop(st);
                self.repaint();
            }
            Message::Membership(signed) => {
                let m = signed.open_membership()?;
                let mut st = self.lock();
                let st = &mut *st;
                if let Some(slot) = st.folders.get_mut(&m.folder) {
                    let old: Vec<PublicKey> = slot.folder.membership.devices().collect();
                    if !slot.folder.update_membership(&signed)? {
                        return Ok(());
                    }
                    slot.dirty = true;
                    if !m.is_member(&me) && !slot.folder.removed {
                        slot.folder.removed = true;
                        self.notice(
                            format!(
                                "You were removed from the shared folder \u{201c}{}\u{201d}. Its files stay on this computer.",
                                m.name
                            ),
                            false,
                        );
                    }
                    slot.wake.notify_one();
                    // Pass it on to the others.
                    for d in old.into_iter().chain(m.devices()) {
                        if d != peer
                            && let Some(p) = st.peers.get(&d)
                        {
                            let _ = p.out.send(Message::Membership(signed.clone()));
                        }
                    }
                    self.0.dial_now.notify_one();
                } else if m.is_member(&me) && !st.declined.contains(&m.folder) {
                    match st
                        .invites
                        .iter_mut()
                        .find(|i| i.membership.folder == m.folder)
                    {
                        Some(i) if i.membership.version >= m.version => {}
                        Some(i) => {
                            *i = Invite {
                                signed,
                                membership: m,
                                from: peer,
                            };
                            self.save_lists(st);
                        }
                        None => {
                            self.notice(
                                format!(
                                    "You're invited to the shared folder \u{201c}{}\u{201d}.",
                                    m.name
                                ),
                                false,
                            );
                            st.invites.push(Invite {
                                signed,
                                membership: m,
                                from: peer,
                            });
                            self.save_lists(st);
                        }
                    }
                }
                self.repaint();
            }
            Message::Want {
                folder,
                epoch,
                after,
            } => {
                let st = self.lock();
                let Some(slot) = st.folders.get(&folder) else {
                    return Ok(());
                };
                if slot.folder.removed || !slot.folder.membership.is_member(&peer) {
                    return Ok(());
                }
                let from = if epoch == slot.folder.epoch { after } else { 0 };
                sent.insert(folder, from);
                drop(st);
                self.push(peer, sent, out);
            }
            Message::Records {
                folder,
                records,
                through,
            } => {
                ensure!(records.len() <= MAX_RECORDS_PER_MESSAGE, "too many records");
                let mut st = self.lock();
                let epoch = st
                    .peers
                    .get(&peer)
                    .and_then(|p| p.has.get(&folder))
                    .map(|f| f.epoch);
                let Some(slot) = st.folders.get_mut(&folder) else {
                    return Ok(());
                };
                if slot.folder.removed || !slot.folder.membership.is_member(&peer) {
                    return Ok(());
                }
                let (mut needed, mut recorded) = (false, false);
                for r in records {
                    match slot.folder.receive(&self.0.key, peer, r) {
                        Ok(Outcome::Needed) => needed = true,
                        Ok(Outcome::Recorded) => recorded = true,
                        Ok(Outcome::Ignored) => {}
                        Err(e) => {
                            debug!("folders: refused a change from {}: {e:#}", peer.fmt_short())
                        }
                    }
                }
                if let Some(epoch) = epoch {
                    slot.folder
                        .received
                        .insert(peer, PeerPos { epoch, through });
                }
                slot.dirty = true;
                if needed {
                    slot.wake.notify_one();
                }
                drop(st);
                if recorded {
                    self.bump();
                }
                self.repaint();
            }
            Message::Leave { folder } => {
                let mine = self.lock().folders.get(&folder).is_some_and(|s| {
                    s.folder.membership.owner == me && s.folder.membership.is_member(&peer)
                });
                if mine {
                    let members: Vec<(PublicKey, bool)> = self.lock().folders[&folder]
                        .folder
                        .membership
                        .members
                        .iter()
                        .filter(|m| m.device != peer)
                        .map(|m| (m.device, m.can_edit))
                        .collect();
                    self.set_members(folder, members)?;
                }
            }
        }
        Ok(())
    }

    /// Sends `peer` what it hasn't had yet of the folders it asked for.
    fn push(
        &self,
        peer: PublicKey,
        sent: &mut HashMap<FolderId, u64>,
        out: &mpsc::UnboundedSender<Message>,
    ) {
        let st = self.lock();
        for (folder, through) in sent.iter_mut() {
            let Some(slot) = st.folders.get(folder) else {
                continue;
            };
            if slot.folder.removed || !slot.folder.membership.is_member(&peer) {
                continue;
            }
            let mut batch = Vec::new();
            let mut bytes = 0;
            let mut last = *through;
            for (seq, r) in slot.folder.records_after(*through) {
                batch.push(r.clone());
                bytes += r.encoded_len();
                last = seq;
                if batch.len() == MAX_RECORDS_PER_MESSAGE || bytes >= RECORDS_BYTES {
                    let _ = out.send(Message::Records {
                        folder: *folder,
                        records: std::mem::take(&mut batch),
                        through: last,
                    });
                    bytes = 0;
                }
            }
            if !batch.is_empty() {
                let _ = out.send(Message::Records {
                    folder: *folder,
                    records: batch,
                    through: last,
                });
            }
            *through = last;
        }
    }

    async fn serve_block(
        &self,
        peer: PublicKey,
        req: BlockRequest,
        mut send: SendStream,
    ) -> Result<()> {
        check_block_request(&req)?;
        let found = {
            let st = self.lock();
            st.folders.get(&req.folder).and_then(|s| {
                let f = &s.folder;
                (!f.removed && f.membership.is_member(&peer) && self.0.gate.allows(&peer))
                    .then(|| f.find_block(&req.hash).map(|b| (f.root.clone(), b)))
                    .flatten()
            })
        };
        let data = match found {
            Some((root, (path, index, len))) if len == u64::from(req.len) => {
                let hash = req.hash;
                tokio::task::spawn_blocking(move || {
                    disk::read_block(&root, &path, index, len, &hash)
                })
                .await?
            }
            _ => None,
        };
        match data {
            Some(d) => {
                net::write_frame(&mut send, &BlockResponse::Found).await?;
                send.write_all(&d).await?;
            }
            None => net::write_frame(&mut send, &BlockResponse::NotFound).await?,
        }
        send.finish()?;
        Ok(())
    }

    // ----- each folder's worker -----

    async fn worker(self, id: FolderId) {
        let Some(wake) = self.lock().folders.get(&id).map(|s| s.wake.clone()) else {
            return;
        };
        if let Some(root) = self.lock().folders.get(&id).map(|s| s.folder.root.clone()) {
            disk::clean_temp(&root);
        }
        let mut pruned: Option<Instant> = None;
        loop {
            let active = match self.lock().folders.get(&id) {
                // Gone, or moved: a new worker looks after it.
                None => return,
                Some(s) if !Arc::ptr_eq(&s.wake, &wake) => return,
                Some(s) => !s.folder.removed,
            };
            if active {
                self.scan(id).await;
                self.pull(id).await;
                if pruned.is_none_or(|t| t.elapsed() > PRUNE_EVERY) {
                    pruned = Some(Instant::now());
                    let root = self.lock().folders.get(&id).map(|s| s.folder.root.clone());
                    if let Some(root) = root {
                        let _ = tokio::task::spawn_blocking(move || {
                            disk::prune_versions(&root, SystemTime::now())
                        })
                        .await;
                    }
                }
            }
            tokio::select! {
                _ = wake.notified() => {}
                _ = tokio::time::sleep(SCAN_EVERY) => {}
            }
        }
    }

    /// Finds what changed on this device and records it.
    async fn scan(&self, id: FolderId) {
        let Some((root, known)) = self.lock().folders.get(&id).map(|s| {
            let f = &s.folder;
            let mut known: HashMap<String, Known> = f
                .records
                .values()
                .map(|e| {
                    (
                        e.record.path.clone(),
                        Known {
                            kind: e.record.kind.clone(),
                            stat: f.stats.get(&e.record.path).copied(),
                        },
                    )
                })
                .collect();
            known.extend(s.ignored.iter().map(|(p, k)| (p.clone(), k.clone())));
            (f.root.clone(), known)
        }) else {
            return;
        };
        let result = tokio::task::spawn_blocking(move || disk::scan(&root, &known)).await;
        let mut st = self.lock();
        let Some(slot) = st.folders.get_mut(&id) else {
            return;
        };
        slot.last_scan = Some(Instant::now());
        let scan = match result {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                let e = format!("{e:#}");
                if slot.error.as_deref() != Some(&e) {
                    warn!("folder {}: {e}", slot.folder.membership.name);
                    slot.error = Some(e);
                    drop(st);
                    self.repaint();
                }
                return;
            }
            Err(e) => {
                warn!("scan task: {e}");
                return;
            }
        };
        let was_error = slot.error.take().is_some();
        slot.skipped = scan.skipped.len();
        let can_edit = slot.folder.membership.can_edit(&self.me());
        let mut changed = false;
        for change in scan.changes {
            let r = match change {
                Change::Touched { path, stat } => {
                    slot.folder.stats.insert(path, stat);
                    slot.dirty = true;
                    Ok(())
                }
                Change::Changed {
                    path, kind, stat, ..
                } if !can_edit => {
                    slot.ignored.insert(path, Known { kind, stat });
                    Ok(())
                }
                Change::Missing { path } if !can_edit => {
                    slot.ignored.insert(
                        path,
                        Known {
                            kind: RecordKind::Deleted,
                            stat: None,
                        },
                    );
                    Ok(())
                }
                Change::Changed {
                    path,
                    kind,
                    modified,
                    stat,
                } => {
                    changed = true;
                    match stat {
                        Some(s) => slot.folder.stats.insert(path.clone(), s),
                        None => slot.folder.stats.remove(&path),
                    };
                    slot.folder.local_change(&self.0.key, &path, kind, modified)
                }
                Change::Missing { path } => {
                    changed = true;
                    slot.folder.stats.remove(&path);
                    slot.folder
                        .local_change(&self.0.key, &path, RecordKind::Deleted, now_secs())
                }
            };
            if let Err(e) = r {
                warn!("recording a change: {e:#}");
            }
        }
        if changed {
            slot.dirty = true;
            drop(st);
            self.bump();
            self.repaint();
        } else if was_error {
            drop(st);
            self.repaint();
        }
    }

    /// Writes what others changed, fetching what isn't on this device.
    async fn pull(&self, id: FolderId) {
        let todo: Vec<String> = {
            let st = self.lock();
            let Some(s) = st.folders.get(&id) else { return };
            let mut paths: Vec<(u8, String)> = s
                .folder
                .needed
                .values()
                .map(|n| {
                    let order = match n.record.kind {
                        RecordKind::Dir => 0,
                        RecordKind::File { .. } => 1,
                        RecordKind::Deleted => 2,
                    };
                    (order, n.record.path.clone())
                })
                .collect();
            // Folders before what's in them; deletions from the deepest up.
            paths.sort_by(|a, b| {
                a.0.cmp(&b.0).then_with(|| {
                    if a.0 == 2 {
                        b.1.cmp(&a.1)
                    } else {
                        a.1.cmp(&b.1)
                    }
                })
            });
            paths.into_iter().map(|p| p.1).collect()
        };
        if todo.is_empty() {
            return;
        }
        let mut done = false;
        for path in todo {
            match self.apply(id, &path).await {
                Ok(true) => done = true,
                Ok(false) => {}
                Err(e) => {
                    debug!("folders: {path}: {e:#}");
                    if let Some(s) = self.lock().folders.get_mut(&id) {
                        s.busy = None;
                    }
                }
            }
        }
        if let Some(s) = self.lock().folders.get_mut(&id) {
            s.busy = None;
        }
        if done {
            self.bump();
        }
        self.repaint();
    }

    /// Writes one waiting change. False if it has to wait (e.g. for a rescan).
    async fn apply(&self, id: FolderId, path: &str) -> Result<bool> {
        let me = self.me();
        let (root, needed, stat, can_edit, sources, clash) = {
            let st = self.lock();
            let Some(s) = st.folders.get(&id) else {
                return Ok(false);
            };
            let Some(n) = s.folder.needed.get(path) else {
                return Ok(false);
            };
            let mut sources: Vec<Connection> = Vec::new();
            for d in n
                .sources
                .iter()
                .chain(s.folder.membership.devices().collect::<Vec<_>>().iter())
            {
                if let Some(p) = st.peers.get(d)
                    && p.has.contains_key(&id)
                    && !sources.iter().any(|c| c.remote_id() == *d)
                {
                    sources.push(p.conn.clone());
                }
            }
            let lower = path.to_lowercase();
            let clash = !matches!(n.record.kind, RecordKind::Deleted)
                && s.folder
                    .live()
                    .any(|r| r.path != path && r.path.to_lowercase() == lower);
            (
                s.folder.root.clone(),
                n.clone(),
                s.folder.stats.get(path).copied(),
                s.folder.membership.can_edit(&me),
                sources,
                clash,
            )
        };
        if clash {
            bail!("another file has the same name apart from upper and lower case");
        }
        disk::check_parents(&root, path)?;
        // Changed here since it was last seen: let the scan record that first, so the two are
        // weighed against each other. Receive-only members' changes are simply kept aside.
        if !disk::unchanged(&root, path, stat) && can_edit {
            self.rescan(id);
            return Ok(false);
        }
        let record = &needed.record;
        let new_stat = match &record.kind {
            RecordKind::Dir => {
                let p = disk::local(&root, path);
                if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) {
                    disk::keep_version(&root, path)?;
                }
                std::fs::create_dir_all(&p)?;
                None
            }
            RecordKind::Deleted => {
                let p = disk::local(&root, path);
                match std::fs::symlink_metadata(&p) {
                    Ok(m) if m.is_dir() => disk::remove_dir_if_empty(&root, path)?,
                    Ok(_) => disk::keep_version(&root, path)?,
                    Err(_) => {}
                }
                None
            }
            RecordKind::File {
                size,
                executable,
                blocks,
            } => {
                if let Some(s) = self.lock().folders.get_mut(&id) {
                    s.busy = Some(format!("Receiving {path}"));
                }
                self.repaint();
                let fetched = self.fetch(id, &root, *size, blocks, sources).await;
                self.progress(id, |p| p.current = 0);
                let incoming = fetched?;
                // Still wanted? A newer version may have come in meanwhile.
                let current = self
                    .lock()
                    .folders
                    .get(&id)
                    .and_then(|s| s.folder.needed.get(path).map(|n| n.signed.digest()));
                if current != Some(needed.signed.digest())
                    || (!disk::unchanged(&root, path, stat) && can_edit)
                {
                    incoming.discard();
                    self.rescan(id);
                    return Ok(false);
                }
                if let Some(keep) = &needed.keep_local_as {
                    let target = disk::local(&root, path);
                    let copy = disk::local(&root, keep);
                    if target.is_file()
                        && !copy.exists()
                        && disk::check_parents(&root, keep).is_ok()
                    {
                        std::fs::rename(&target, &copy)
                            .with_context(|| format!("keeping {path} as {keep}"))?;
                    }
                }
                Some(incoming.finish(&root, path, record.modified, *executable)?)
            }
        };
        let mut st = self.lock();
        let Some(s) = st.folders.get_mut(&id) else {
            return Ok(false);
        };
        if s.folder.needed.get(path).map(|n| n.signed.digest()) != Some(needed.signed.digest()) {
            return Ok(false);
        }
        s.folder.needed.remove(path);
        if let RecordKind::File { size, .. } = needed.record.kind {
            s.progress.applied += size;
        }
        s.folder.applied(needed.signed, needed.record);
        match new_stat {
            Some(stat) => s.folder.stats.insert(path.to_owned(), stat),
            None => s.folder.stats.remove(path),
        };
        s.ignored.remove(path);
        s.dirty = true;
        Ok(true)
    }

    /// Gets a file's blocks, from this device where it already has them, otherwise from
    /// members, checking each one.
    async fn fetch(
        &self,
        id: FolderId,
        root: &Path,
        size: u64,
        blocks: &[Hash],
        sources: Vec<Connection>,
    ) -> Result<Incoming> {
        let mut incoming = Incoming::create(root)?;
        let mut inflight = VecDeque::new();
        let result: Result<()> = async {
            for (i, hash) in blocks.iter().enumerate() {
                if inflight.len() == PARALLEL_BLOCKS {
                    let data: Vec<u8> =
                        AbortOnDrop::join(inflight.pop_front().expect("full")).await?;
                    incoming.write(&data)?;
                    self.received(id, data.len());
                }
                let len = RecordKind::block_len(size, i);
                let (this, sources, hash) = (self.clone(), sources.clone(), *hash);
                inflight.push_back(AbortOnDrop(tokio::spawn(async move {
                    this.block(id, hash, len, &sources).await
                })));
            }
            while let Some(h) = inflight.pop_front() {
                let data = AbortOnDrop::join(h).await?;
                incoming.write(&data)?;
                self.received(id, data.len());
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => Ok(incoming),
            Err(e) => {
                incoming.discard();
                Err(e)
            }
        }
    }

    fn progress(&self, id: FolderId, f: impl FnOnce(&mut Progress)) {
        if let Some(s) = self.lock().folders.get_mut(&id) {
            f(&mut s.progress);
        }
    }

    /// A block of the file being received is written.
    fn received(&self, id: FolderId, len: usize) {
        self.progress(id, |p| p.current += len as u64);
        self.repaint();
    }

    async fn block(
        &self,
        id: FolderId,
        hash: Hash,
        len: u64,
        sources: &[Connection],
    ) -> Result<Vec<u8>> {
        let local = self.lock().folders.get(&id).and_then(|s| {
            s.folder
                .find_block(&hash)
                .filter(|b| b.2 == len)
                .map(|b| (s.folder.root.clone(), b))
        });
        if let Some((root, (path, index, len))) = local
            && let Some(d) = tokio::task::spawn_blocking(move || {
                disk::read_block(&root, &path, index, len, &hash)
            })
            .await?
        {
            return Ok(d);
        }
        let req = BlockRequest {
            folder: id,
            hash,
            len: len as u32,
        };
        for conn in sources {
            match tokio::time::timeout(BLOCK_WITHIN, request_block(conn, req)).await {
                Ok(Ok(Some(d))) if blake3::hash(&d).as_bytes() == &hash => return Ok(d),
                Ok(Ok(Some(_))) => warn!(
                    "folders: {} sent a damaged block",
                    conn.remote_id().fmt_short()
                ),
                Ok(Ok(None)) => {}
                Ok(Err(e)) => debug!("folders: block request: {e:#}"),
                Err(_) => debug!("folders: block request timed out"),
            }
        }
        bail!("no connected member has this file right now")
    }
}

impl Slot {
    fn new(folder: Folder) -> Self {
        Self {
            folder,
            wake: Arc::new(Notify::new()),
            dirty: false,
            ignored: HashMap::new(),
            error: None,
            busy: None,
            skipped: 0,
            last_scan: None,
            progress: Progress::default(),
        }
    }
}

async fn request_block(conn: &Connection, req: BlockRequest) -> Result<Option<Vec<u8>>> {
    let (mut send, mut recv) = conn.open_bi().await?;
    net::write_frame(&mut send, &Open::Block(req)).await?;
    send.finish()?;
    match net::read_frame::<BlockResponse>(&mut recv, 64).await? {
        BlockResponse::Found => {
            let mut data = vec![0; req.len as usize];
            recv.read_exact(&mut data).await?;
            Ok(Some(data))
        }
        BlockResponse::NotFound => Ok(None),
    }
}

/// Reads messages on their own task: reading one isn't safe to cancel halfway.
fn read_messages(mut recv: RecvStream) -> mpsc::Receiver<Message> {
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        loop {
            match net::read_frame::<Message>(&mut recv, MAX_MESSAGE).await {
                Ok(m) => {
                    if tx.send(m).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    debug!("folders: connection ended: {e:#}");
                    break;
                }
            }
        }
    });
    rx
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<T> AbortOnDrop<Result<T>> {
    async fn join(mut self) -> Result<T> {
        (&mut self.0).await?
    }
}

impl ProtocolHandler for Folders {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.serve(connection, false).await.map_err(|e| {
            debug!("folders: {e:#}");
            AcceptError::from_err(std::io::Error::other(e))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use iroh::protocol::Router;

    use super::*;

    #[test]
    fn speed_is_measured_over_the_last_few_seconds() {
        let mut p = Progress::default();
        let t0 = Instant::now();
        assert_eq!(p.rate(t0), 0.0);
        p.current = 4_000_000;
        // Too soon to tell.
        assert_eq!(p.rate(t0 + Duration::from_millis(300)), 0.0);
        let r = p.rate(t0 + Duration::from_secs(2));
        assert!((r - 2_000_000.0).abs() < 1.0, "{r}");
        // A stall shows as a falling speed once the old samples age out.
        p.applied = 4_000_000;
        p.current = 0;
        for s in 3..=12 {
            p.rate(t0 + Duration::from_secs(s));
        }
        assert_eq!(p.rate(t0 + Duration::from_secs(13)), 0.0);
    }
    use crate::test_util::{local_addr, local_endpoint};

    struct Device {
        folders: Folders,
        gate: Gate,
        id: PublicKey,
        _router: Router,
        _data: tempfile::TempDir,
        files: tempfile::TempDir,
    }

    type Book = Arc<Mutex<HashMap<PublicKey, EndpointAddr>>>;

    async fn device(book: &Book) -> Device {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();
        let data = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let key = SecretKey::generate();
        let gate = Gate::contacts([]);
        let folders = Folders::new(
            key.clone(),
            data.path().to_owned(),
            gate.clone(),
            Arc::new(|| {}),
            |_, _| {},
        );
        let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .secret_key(key)
            .bind()
            .await
            .unwrap();
        let _ = local_endpoint;
        book.lock()
            .unwrap()
            .insert(endpoint.id(), local_addr(&endpoint));
        let router = Router::builder(endpoint.clone())
            .accept(ALPN, folders.clone())
            .spawn();
        let b = book.clone();
        folders.start(
            endpoint.clone(),
            Arc::new(move |p| {
                b.lock()
                    .unwrap()
                    .get(&p)
                    .cloned()
                    .unwrap_or(EndpointAddr::new(p))
            }),
        );
        Device {
            folders,
            gate,
            id: endpoint.id(),
            _router: router,
            _data: data,
            files,
        }
    }

    fn befriend(a: &Device, b: &Device) {
        for (x, y) in [(a, b), (b, a)] {
            let mut ids: HashSet<PublicKey> = match &x.gate {
                Gate::Contacts(s) => s.read().unwrap().clone(),
                Gate::Open => HashSet::new(),
            };
            ids.insert(y.id);
            x.gate.replace(ids);
        }
    }

    async fn until(what: &str, devices: &[&Device], mut ok: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ok() {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "timed out: {what}"
            );
            for d in devices {
                for f in d.folders.view().0 {
                    d.folders.rescan(f.id);
                }
                d.folders.0.dial_now.notify_one();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn read(d: &Device, path: &str) -> Option<String> {
        fs::read_to_string(d.files.path().join("Shared").join(path)).ok()
    }

    fn write(d: &Device, path: &str, text: &str) {
        let p = d.files.path().join("Shared").join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    async fn join(d: &Device, others: &[&Device], folder: FolderId) {
        until("invitation", others, || !d.folders.view().1.is_empty()).await;
        d.folders
            .accept(folder, d.files.path().join("Shared"))
            .unwrap();
    }

    /// A shares with B (may edit) and C (receive only). B and C aren't each other's contacts.
    async fn three() -> (Device, Device, Device, FolderId) {
        let book = Book::default();
        let (a, b, c) = (
            device(&book).await,
            device(&book).await,
            device(&book).await,
        );
        befriend(&a, &b);
        befriend(&a, &c);
        write(&a, "hello.txt", "from a");
        write(&a, "docs/plan.md", "plan");
        let id = a
            .folders
            .create(
                a.files.path().join("Shared"),
                vec![(b.id, true), (c.id, false)],
            )
            .unwrap();
        join(&b, &[&a], id).await;
        join(&c, &[&a], id).await;
        (a, b, c, id)
    }

    /// B accepts into a folder that already has files: the same name, different content,
    /// and a file A doesn't have.
    #[tokio::test(flavor = "multi_thread")]
    async fn joining_a_folder_that_already_has_files() {
        let book = Book::default();
        let (a, b) = (device(&book).await, device(&book).await);
        befriend(&a, &b);
        write(&a, "hello.txt", "from a");
        write(&b, "hello.txt", "b's own");
        write(&b, "notes.txt", "only b");
        let id = a
            .folders
            .create(a.files.path().join("Shared"), vec![(b.id, true)])
            .unwrap();
        join(&b, &[&a], id).await;
        // Nothing is lost: both settle on the same hello.txt files, and each side's own
        // version is kept, as a shared conflict copy or in its .swarmshare-versions. B's other
        // file reaches A.
        let files = |root: &Path| {
            let mut v: Vec<String> = fs::read_dir(root)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("hello"))
                .filter_map(|e| fs::read_to_string(e.path()).ok())
                .collect();
            v.sort();
            v
        };
        let shared = |d: &Device| files(&d.files.path().join("Shared"));
        let kept = |d: &Device, text: &str| {
            let root = d.files.path().join("Shared");
            files(&root)
                .into_iter()
                .chain(files(&root.join(swarmshare_proto::sync::VERSIONS_DIR)))
                .any(|t| t == text)
        };
        until("both in step", &[&a, &b], || {
            !shared(&a).is_empty()
                && shared(&a) == shared(&b)
                && kept(&a, "from a")
                && kept(&b, "b's own")
                && read(&a, "notes.txt").as_deref() == Some("only b")
        })
        .await;

        // B moves it to a place with files of its own.
        let elsewhere = b.files.path().join("Elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("moved.txt"), "found later").unwrap();
        b.folders.move_to(id, elsewhere.clone()).unwrap();
        until("in step from the new place", &[&a, &b], || {
            files(&elsewhere) == shared(&a)
                && read(&a, "moved.txt").as_deref() == Some("found later")
        })
        .await;
        let (folders, _) = b.folders.view();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].root, fs::canonicalize(&elsewhere).unwrap());
        // The old place is left as it was, and A can't move its own folder.
        assert_eq!(read(&b, "notes.txt").as_deref(), Some("only b"));
        assert!(a.folders.move_to(id, a.files.path().join("x")).is_err());
    }

    #[test]
    fn a_picked_folder_with_the_same_name_is_used_itself() {
        let home = Path::new("/Users/jegan");
        assert_eq!(
            Folders::target(&home.join("Documents"), "Documents"),
            home.join("Documents")
        );
        assert_eq!(Folders::target(home, "Documents"), home.join("Documents"));
        let dir = tempfile::tempdir().unwrap();
        assert!(!Folders::has_files(&dir.path().join("missing")));
        fs::write(dir.path().join(".DS_Store"), "").unwrap();
        assert!(!Folders::has_files(dir.path()));
        fs::write(dir.path().join("a.txt"), "").unwrap();
        assert!(Folders::has_files(dir.path()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn changes_reach_everyone_through_members() {
        let (a, b, c, _) = three().await;
        let all = [&a, &b, &c];
        until("first copy", &all, || {
            read(&b, "docs/plan.md").as_deref() == Some("plan")
                && read(&c, "hello.txt").as_deref() == Some("from a")
        })
        .await;

        // B adds and edits; C, who isn't B's contact, gets it through A.
        write(&b, "from-b.txt", "b was here");
        let big: String = "x".repeat(3 * 1024 * 1024 + 17);
        write(&b, "docs/big.bin", &big);
        until("b's files at c", &all, || {
            read(&c, "from-b.txt").as_deref() == Some("b was here")
                && read(&c, "docs/big.bin").as_deref() == Some(big.as_str())
        })
        .await;

        // Deleting and overwriting; the old versions are kept.
        std::thread::sleep(Duration::from_millis(20));
        fs::remove_file(b.files.path().join("Shared/hello.txt")).unwrap();
        write(&a, "docs/plan.md", "plan v2");
        until("delete and edit", &all, || {
            read(&a, "hello.txt").is_none()
                && read(&c, "hello.txt").is_none()
                && read(&b, "docs/plan.md").as_deref() == Some("plan v2")
                && read(&c, "docs/plan.md").as_deref() == Some("plan v2")
        })
        .await;
        let kept = fs::read_dir(c.files.path().join("Shared/.swarmshare-versions"))
            .unwrap()
            .count();
        assert!(kept >= 1);

        // C can only receive: its change stays on C and is replaced by the next real one.
        write(&c, "docs/plan.md", "c's own");
        write(&c, "c-only.txt", "mine");
        tokio::time::sleep(Duration::from_secs(1)).await;
        until("c's change noticed", &all, || {
            c.folders.view().0[0].not_shared == 2
        })
        .await;
        assert_eq!(read(&a, "c-only.txt"), None);
        assert_eq!(read(&a, "docs/plan.md").as_deref(), Some("plan v2"));
        write(&b, "docs/plan.md", "plan v3");
        until("c replaced", &all, || {
            read(&c, "docs/plan.md").as_deref() == Some("plan v3")
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conflicts_keep_both_versions() {
        let (a, b, c, id) = three().await;
        let all = [&a, &b, &c];
        until("first copy", &all, || {
            read(&c, "hello.txt").is_some() && read(&b, "hello.txt").is_some()
        })
        .await;
        // A and B edit the same file while apart.
        b.gate.replace([]);
        a.gate.replace([c.id]);
        until("apart", &all, || {
            !a.folders.lock().peers.contains_key(&b.id)
        })
        .await;
        write(&b, "hello.txt", "b's edit");
        tokio::time::sleep(Duration::from_millis(1100)).await;
        write(&a, "hello.txt", "a's later edit");
        for d in &all {
            d.folders.rescan(id);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        befriend(&a, &b);
        let conflict = |d: &Device| {
            fs::read_dir(d.files.path().join("Shared"))
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .find(|n| n.starts_with("hello (conflict "))
        };
        until("conflict settled", &all, || {
            [&a, &b, &c].iter().all(|d| {
                read(d, "hello.txt").as_deref() == Some("a's later edit")
                    && conflict(d).is_some_and(|n| read(d, &n).as_deref() == Some("b's edit"))
            })
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removed_members_stop_getting_changes() {
        let (a, b, c, id) = three().await;
        let all = [&a, &b, &c];
        until("first copy", &all, || read(&c, "hello.txt").is_some()).await;
        a.folders.set_members(id, vec![(b.id, true)]).unwrap();
        until("c removed", &all, || c.folders.view().0[0].removed).await;
        write(&a, "after.txt", "secret");
        until("b gets it", &all, || read(&b, "after.txt").is_some()).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(read(&c, "after.txt"), None);
        assert_eq!(
            read(&c, "hello.txt").as_deref(),
            Some("from a"),
            "files stay"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn strangers_get_nothing() {
        let book = Book::default();
        let (a, s) = (device(&book).await, device(&book).await);
        // S is listed as a member but isn't A's contact (A's gate refuses it).
        s.gate.replace([a.id]);
        write(&a, "x.txt", "private");
        a.folders
            .create(a.files.path().join("Shared"), vec![(s.id, true)])
            .unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        s.folders.0.dial_now.notify_one();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(s.folders.view().1.is_empty());
    }
}
