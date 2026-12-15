//! The background service behind the desktop app.
//!
//! One iroh endpoint serves every shared file and runs every download. The engine talks to
//! the coordinator (contacts, inbox), keeps the contacts gate current, and persists shares
//! and transfers so they come back after a restart. The UI reads [`Snapshot`] and sends
//! [`Command`]s; it never blocks on the network.

use std::{
    collections::{BTreeSet, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use iroh::{Endpoint, EndpointAddr, PublicKey, RelayUrl, SecretKey, protocol::Router};
use serde::{Deserialize, Serialize};
use swarmshare_proto::{
    ALPN, ShareId, Ticket,
    api::{
        Contact, ContactState, Offer, SendOfferRequest, normalize_device_id, validate_device_name,
    },
    chat::{Attachment, ConversationId, MessageRef},
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};
use tracing::{debug, warn};

use crate::{
    background,
    book::Book,
    chat::{self, Chats},
    coordinator::{self, Coordinator, Gate, Registration},
    get, net,
    screen::{self, Screen},
    seeds, send,
    sync::{self as folders, Folders},
    update,
};

const POLL_EVERY: Duration = Duration::from_secs(10);
const ANNOUNCE_EVERY: Duration = Duration::from_secs(600);
const FIRST_UPDATE_CHECK: Duration = Duration::from_secs(10);
const UPDATE_CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
const NOTICE_FOR: Duration = Duration::from_secs(6);
const STATE_FILE: &str = "app-state.json";

pub struct Config {
    pub data_dir: PathBuf,
    pub coordinator: String,
    pub registration_token: Option<String>,
    pub relay: Option<RelayUrl>,
}

// ---------- what the UI sees ----------

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub device: Option<Device>,
    pub status: Status,
    pub coordinator: String,
    pub contacts: Vec<Contact>,
    pub book: Book,
    pub offers: Vec<Offer>,
    pub shares: Vec<ShareView>,
    pub transfers: Vec<TransferView>,
    pub download_dir: PathBuf,
    pub notices: Vec<Notice>,
    pub update: UpdateView,
    /// Offer received files to contacts who download them too.
    pub help_others: bool,
    /// Keep running (menu-bar / tray icon) when the window is closed.
    pub background: bool,
    /// Start in the background when the user logs in.
    pub start_at_login: bool,
    /// A system notification for new Inbox files while the window is closed or not in front.
    pub notify: bool,
    pub chat_auto_mb: u64,
    pub read_receipts: bool,
    pub show_online: bool,
    pub theme: Theme,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateView {
    /// Check and download by itself.
    pub auto: bool,
    pub checking: bool,
    /// The version that installs on the next start.
    pub ready: Option<String>,
    /// How the last check went; `None` before the first.
    pub outcome: Option<Result<(), String>>,
}

impl Snapshot {
    pub fn mutual_contacts(&self) -> impl Iterator<Item = &Contact> {
        self.contacts
            .iter()
            .filter(|c| c.state == ContactState::Mutual)
    }

    pub fn offer_sender(&self, o: &Offer) -> String {
        offer_sender(&self.book, &self.contacts, o)
    }

    pub fn contact_name(&self, device_id: &str) -> String {
        self.book.label_for(&self.contacts, device_id)
    }
}

#[derive(Debug, Clone)]
pub struct Device {
    pub device_id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Status {
    #[default]
    Starting,
    Online,
    Offline(String),
}

#[derive(Debug, Clone)]
pub struct ShareView {
    pub key: u64,
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    /// For a folder: how many files it has.
    pub files: Option<u32>,
    /// Device IDs the file was offered to.
    pub recipients: Vec<String>,
    pub served: u64,
    pub peers: usize,
    pub hashing: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TransferView {
    pub id: u64,
    pub name: String,
    pub from: String,
    pub size: u64,
    pub progress: get::Progress,
    pub state: TransferState,
    pub out_dir: PathBuf,
    pub saved_as: Option<PathBuf>,
    /// The chat message it came with.
    pub chat: Option<(ConversationId, MessageRef)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TransferState {
    Running,
    Paused,
    Done,
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct Notice {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

#[derive(Debug)]
pub enum Command {
    /// Share files and offer them to these contacts (Device IDs).
    Share {
        paths: Vec<PathBuf>,
        to: Vec<String>,
    },
    StopShare(u64),
    Accept(String),
    Decline(String),
    Pause(u64),
    Resume(u64),
    /// Forget a transfer; an unfinished one is cancelled and its partial file deleted.
    Remove(u64),
    /// Add a device, optionally with a friendly name.
    AddContact {
        device_id: String,
        name: String,
    },
    RemoveContact(String),
    /// Set a contact's friendly name; empty goes back to the device's own name.
    SetContactName {
        device_id: String,
        name: String,
    },
    /// Create a group, or replace the one called `original`.
    SaveGroup {
        original: Option<String>,
        name: String,
        members: BTreeSet<String>,
    },
    DeleteGroup(String),
    Rename(String),
    SetDownloadDir(PathBuf),
    SetAutoUpdate(bool),
    /// Offer received files to contacts who download them too.
    SetHelpOthers(bool),
    SetBackground(bool),
    SetStartAtLogin(bool),
    SetNotify(bool),
    CheckForUpdate,
    /// Invite a contact (Device ID) to watch this screen.
    ShareScreen(String),
    /// Post files in a chat: they're shared from this device and fetched device to device.
    ChatAttach {
        conversation: ConversationId,
        paths: Vec<PathBuf>,
        caption: Option<String>,
        reply_to: Option<MessageRef>,
    },
    /// Fetch a file posted in a chat.
    ChatDownload {
        conversation: ConversationId,
        message: MessageRef,
    },
    /// Fetch files posted in chats by themselves up to this size (MB); 0: never.
    SetChatAutoDownload(u64),
    SetReadReceipts(bool),
    /// Light, dark, or as the system is.
    SetTheme(Theme),
    /// Let contacts see when this device is online.
    SetShowOnline(bool),
    Refresh,
}

/// Sent once when the window closes.
struct Shutdown(std::sync::mpsc::Sender<()>);

/// The UI's handle on the engine.
#[derive(Clone)]
pub struct Handle {
    snapshot: Arc<Mutex<Snapshot>>,
    tx: mpsc::UnboundedSender<Command>,
    shutdown: mpsc::UnboundedSender<Shutdown>,
    /// Screen sharing, which the window talks to directly to stay responsive.
    pub screen: Screen,
    /// Replicated folders, likewise.
    pub folders: Folders,
    /// Chats, likewise.
    pub chats: Chats,
}

impl Handle {
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.lock().expect("poisoned").clone()
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
    }

    /// Saves state and closes connections politely; waits at most `timeout`.
    pub fn shutdown(&self, timeout: Duration) {
        let (done, wait) = std::sync::mpsc::channel();
        if self.shutdown.send(Shutdown(done)).is_ok() {
            let _ = wait.recv_timeout(timeout);
        }
    }
}

/// Starts the engine on `rt`. `repaint` is called whenever the snapshot changes.
pub fn start(
    rt: &tokio::runtime::Handle,
    cfg: Config,
    key: SecretKey,
    repaint: Arc<dyn Fn() + Send + Sync>,
) -> Handle {
    let saved = Saved::load(&cfg.data_dir);
    let snapshot = Arc::new(Mutex::new(Snapshot {
        coordinator: cfg.coordinator.clone(),
        download_dir: saved.download_dir.clone(),
        ..Snapshot::default()
    }));
    let (tx, rx) = mpsc::unbounded_channel();
    let (shutdown, shutdown_rx) = mpsc::unbounded_channel();
    let gate = Gate::contacts([]);
    let (events, event_rx) = mpsc::unbounded_channel();
    let notices = events.clone();
    let screen = Screen::new(gate.clone(), repaint.clone(), move |text, error| {
        let _ = notices.send(Event::Notice(text, error));
    });
    let notices = events.clone();
    let folders = Folders::new(
        key.clone(),
        cfg.data_dir.clone(),
        gate.clone(),
        repaint.clone(),
        move |text, error| {
            let _ = notices.send(Event::Notice(text, error));
        },
    );
    let chats = Chats::new(
        key.clone(),
        cfg.data_dir.clone(),
        gate.clone(),
        repaint.clone(),
    );
    chats.set_settings(chat::ChatSettings {
        read_receipts: saved.read_receipts,
    });
    let (files_tx, mut files_rx) = mpsc::unbounded_channel();
    chats.on_files(files_tx);
    let forward = events.clone();
    rt.spawn(async move {
        while let Some(f) = files_rx.recv().await {
            if forward.send(Event::ChatFile(f)).is_err() {
                break;
            }
        }
    });
    let handle = Handle {
        snapshot: snapshot.clone(),
        tx,
        shutdown,
        screen: screen.clone(),
        folders: folders.clone(),
        chats: chats.clone(),
    };
    let inputs = Inputs {
        commands: rx,
        shutdown: shutdown_rx,
        events: event_rx,
    };
    let engine = Engine::new(
        cfg, key, &saved, snapshot, repaint, events, gate, screen, folders, chats,
    );
    // Installed builds keep the login item pointing at this app (and add it on the first
    // run). Development builds leave it alone unless it's switched in Settings.
    if update::supported() && engine.start_at_login {
        rt.spawn_blocking(|| background::set_start_at_login(true));
    }
    rt.spawn(async move {
        run(engine, saved, inputs).await;
    });
    handle
}

// ---------- persistence ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Saved {
    download_dir: PathBuf,
    #[serde(default = "yes")]
    auto_update: bool,
    #[serde(default)]
    shares: Vec<SavedShare>,
    #[serde(default)]
    transfers: Vec<SavedTransfer>,
    #[serde(default = "yes")]
    help_others: bool,
    #[serde(default = "yes")]
    background: bool,
    /// `None` until chosen: on for installed (self-updating) builds, so a device stays
    /// reachable after a restart; off for development builds, which must not register
    /// themselves.
    #[serde(default)]
    start_at_login: Option<bool>,
    #[serde(default = "yes")]
    notify: bool,
    #[serde(default = "chat_auto_mb")]
    chat_auto_mb: u64,
    #[serde(default = "yes")]
    read_receipts: bool,
    #[serde(default = "yes")]
    show_online: bool,
    #[serde(default)]
    theme: Theme,
}

/// The window's colours.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Follow the system's light or dark setting.
    #[default]
    System,
    Light,
    Dark,
}

fn chat_auto_mb() -> u64 {
    25
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedShare {
    path: PathBuf,
    to: Vec<String>,
    /// Posted in a chat (no Inbox offer).
    #[serde(default)]
    chat: bool,
    /// Already in the recipients' inboxes: don't offer again after a restart (an
    /// accepted offer is gone, and offering again would bring it back).
    #[serde(default)]
    offered: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedTransfer {
    id: u64,
    ticket: String,
    name: String,
    from: String,
    size: u64,
    out_dir: PathBuf,
    state: TransferState,
    saved_as: Option<PathBuf>,
    #[serde(default)]
    chat: Option<(ConversationId, MessageRef)>,
}

fn yes() -> bool {
    true
}

impl Saved {
    fn load(data_dir: &Path) -> Self {
        std::fs::read(data_dir.join(STATE_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_else(|| Saved {
                download_dir: dirs::download_dir()
                    .or_else(dirs::home_dir)
                    .unwrap_or_else(|| PathBuf::from(".")),
                auto_update: true,
                shares: Vec::new(),
                transfers: Vec::new(),
                help_others: true,
                background: true,
                start_at_login: None,
                notify: true,
                chat_auto_mb: chat_auto_mb(),
                read_receipts: true,
                show_online: true,
                theme: Theme::default(),
            })
    }
}

// ---------- the engine task ----------

enum Event {
    Notice(String, bool),
    Registered(Result<Registration>),
    ShareReady(u64, Result<Arc<send::Share>>),
    Offered(String, Result<swarmshare_proto::api::SendOfferResponse>),
    Polled(Result<(Vec<Contact>, Vec<Offer>)>),
    TransferEnded(u64, Result<PathBuf>),
    ContactAdded {
        name: String,
        result: Result<Contact>,
    },
    ContactRemoved {
        device_id: String,
        result: Result<()>,
    },
    Renamed(Result<Registration>),
    UpdateChecked(Result<Option<String>>),
    ChatFile(chat::FileArrived),
    ChatPosted(String, Result<()>),
}

/// A file being shared to post in a chat once it's ready.
#[derive(Debug, Clone)]
struct ChatPost {
    conversation: ConversationId,
    caption: Option<String>,
    reply_to: Option<MessageRef>,
}

struct ShareEntry {
    key: u64,
    path: PathBuf,
    to: Vec<String>,
    /// Shared for a chat.
    chat: bool,
    /// To post once ready (not after a restart: it was posted then).
    post: Option<ChatPost>,
    share: Option<Arc<send::Share>>,
    error: Option<String>,
    offered: bool,
}

struct TransferEntry {
    saved: SavedTransfer,
    progress: watch::Receiver<get::Progress>,
    task: Option<JoinHandle<()>>,
}

struct Net {
    coord: Coordinator,
    endpoint: Endpoint,
    provider: send::Provider,
    relay: Option<RelayUrl>,
    addr_of: crate::sync::AddrOf,
    router: Router,
}

struct Engine {
    cfg: Config,
    key: SecretKey,
    snapshot: Arc<Mutex<Snapshot>>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    events: mpsc::UnboundedSender<Event>,
    gate: Gate,
    screen: Screen,
    folders: Folders,
    chats: Chats,
    /// Contacts that were online at the last poll.
    online: HashSet<PublicKey>,
    reg: Option<Registration>,
    net: Option<Net>,
    download_dir: PathBuf,
    shares: Vec<ShareEntry>,
    transfers: Vec<TransferEntry>,
    contacts: Vec<Contact>,
    book: Book,
    offers: Vec<Offer>,
    /// Offers accepted or declined locally, hidden until the coordinator forgets them.
    handled_offers: HashSet<String>,
    seen_offers: HashSet<String>,
    notices: Vec<Notice>,
    status: Status,
    next_key: u64,
    /// Commands that need the network, held until it is up.
    pending: Vec<Command>,
    polling: bool,
    update: UpdateView,
    help_others: bool,
    chat_auto_mb: u64,
    read_receipts: bool,
    show_online: bool,
    theme: Theme,
    background: bool,
    start_at_login: bool,
    notify: bool,
}

struct Inputs {
    commands: mpsc::UnboundedReceiver<Command>,
    shutdown: mpsc::UnboundedReceiver<Shutdown>,
    events: mpsc::UnboundedReceiver<Event>,
}

async fn run(mut engine: Engine, saved: Saved, inputs: Inputs) {
    let Inputs {
        mut commands,
        mut shutdown,
        events: mut event_rx,
    } = inputs;
    match Book::load(&engine.cfg.data_dir) {
        Ok(book) => engine.book = book,
        Err(e) => engine.notice(format!("Can't load names and groups: {e:#}"), true),
    }
    engine.restore(saved);
    engine.register();

    let mut tick = tokio::time::interval(Duration::from_millis(400));
    let mut poll = tokio::time::interval(POLL_EVERY);
    let mut announce = tokio::time::interval(ANNOUNCE_EVERY);
    let mut update_check = tokio::time::interval_at(
        tokio::time::Instant::now() + FIRST_UPDATE_CHECK,
        UPDATE_CHECK_EVERY,
    );
    let mut retry_registration = tokio::time::interval(POLL_EVERY);
    loop {
        tokio::select! {
            Some(Shutdown(done)) = shutdown.recv() => {
                engine.save();
                engine.screen.act(screen::Action::Stop);
                engine.folders.save_all();
                for t in &mut engine.transfers {
                    if let Some(task) = t.task.take() {
                        task.abort();
                    }
                }
                if let Some(net) = engine.net.take() {
                    let _ = net.router.shutdown().await;
                }
                let _ = done.send(());
                return;
            }
            Some(cmd) = commands.recv() => engine.command(cmd),
            Some(ev) = event_rx.recv() => engine.event(ev).await,
            _ = tick.tick() => {}
            _ = poll.tick() => engine.poll(),
            _ = update_check.tick(), if engine.update.auto => engine.check_for_update(false),
            _ = announce.tick() => engine.announce(),
            _ = retry_registration.tick(), if engine.reg.is_none() => engine.register(),
        }
        engine.publish();
    }
}

/// Who an offer is from, preferring the user's own name for them.
/// A running app reaches the coordinator every 10 seconds; a little longer allows for a
/// slow request.
pub const ONLINE_WITHIN: u64 = 40;

/// Whether the contact's app is running, as far as the coordinator knows.
pub fn online(c: &Contact) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    c.last_seen
        .is_some_and(|seen| now.saturating_sub(seen) <= ONLINE_WITHIN)
}

fn offer_sender(book: &Book, contacts: &[Contact], o: &Offer) -> String {
    let label = book.label_for(contacts, &o.from_device_id);
    if label == o.from_device_id {
        o.from_name.clone()
    } else {
        label
    }
}

impl Engine {
    #[allow(clippy::too_many_arguments)]
    fn new(
        cfg: Config,
        key: SecretKey,
        saved: &Saved,
        snapshot: Arc<Mutex<Snapshot>>,
        repaint: Arc<dyn Fn() + Send + Sync>,
        events: mpsc::UnboundedSender<Event>,
        gate: Gate,
        screen: Screen,
        folders: Folders,
        chats: Chats,
    ) -> Self {
        Engine {
            cfg,
            key,
            snapshot,
            repaint,
            events,
            gate,
            screen,
            folders,
            chats,
            online: HashSet::new(),
            reg: None,
            net: None,
            download_dir: saved.download_dir.clone(),
            shares: Vec::new(),
            transfers: Vec::new(),
            contacts: Vec::new(),
            book: Book::default(),
            offers: Vec::new(),
            handled_offers: HashSet::new(),
            seen_offers: HashSet::new(),
            notices: Vec::new(),
            status: Status::Starting,
            next_key: saved.transfers.iter().map(|t| t.id).max().unwrap_or(0) + 1,
            pending: Vec::new(),
            polling: false,
            update: UpdateView {
                auto: saved.auto_update,
                ..UpdateView::default()
            },
            help_others: saved.help_others,
            background: saved.background,
            start_at_login: saved.start_at_login.unwrap_or_else(update::supported),
            notify: saved.notify,
            chat_auto_mb: saved.chat_auto_mb,
            read_receipts: saved.read_receipts,
            show_online: saved.show_online,
            theme: saved.theme,
        }
    }

    fn notice(&mut self, text: impl Into<String>, error: bool) {
        self.notices.push(Notice {
            text: text.into(),
            error,
            at: Instant::now(),
        });
    }

    fn next_key(&mut self) -> u64 {
        self.next_key += 1;
        self.next_key
    }

    fn restore(&mut self, saved: Saved) {
        for s in saved.shares {
            let key = self.next_key();
            self.shares.push(ShareEntry {
                key,
                path: s.path,
                to: s.to,
                chat: s.chat,
                post: None,
                share: None,
                error: None,
                offered: s.offered,
            });
        }
        for t in saved.transfers {
            let (_, rx) = watch::channel(get::Progress {
                name: Some(t.name.clone()),
                total: t.size,
                done: if t.state == TransferState::Done {
                    t.size
                } else {
                    0
                },
                ..Default::default()
            });
            self.transfers.push(TransferEntry {
                saved: t,
                progress: rx,
                task: None,
            });
        }
    }

    fn save(&self) {
        let saved = Saved {
            download_dir: self.download_dir.clone(),
            auto_update: self.update.auto,
            shares: self
                .shares
                .iter()
                .filter(|s| s.error.is_none())
                .map(|s| SavedShare {
                    path: s.path.clone(),
                    to: s.to.clone(),
                    chat: s.chat,
                    offered: s.offered,
                })
                .collect(),
            transfers: self.transfers.iter().map(|t| t.saved.clone()).collect(),
            help_others: self.help_others,
            background: self.background,
            start_at_login: Some(self.start_at_login),
            notify: self.notify,
            chat_auto_mb: self.chat_auto_mb,
            read_receipts: self.read_receipts,
            show_online: self.show_online,
            theme: self.theme,
        };
        let result = serde_json::to_vec_pretty(&saved)
            .map_err(anyhow::Error::from)
            .and_then(|b| coordinator::write_atomic(&self.cfg.data_dir.join(STATE_FILE), &b));
        if let Err(e) = result {
            warn!("saving app state failed: {e:#}");
        }
    }

    // ----- startup -----

    fn register(&mut self) {
        let (url, token, dir, key) = (
            self.cfg.coordinator.clone(),
            self.cfg.registration_token.clone(),
            self.cfg.data_dir.clone(),
            self.key.clone(),
        );
        let events = self.events.clone();
        tokio::spawn(async move {
            let r = coordinator::ensure_registered(&url, token, &dir, &key, false).await;
            let _ = events.send(Event::Registered(r));
        });
    }

    async fn go_online(&mut self, reg: Registration) -> Result<()> {
        let coord = Coordinator::new(&reg.coordinator, self.key.clone())?;
        // Contacts first, so the gate is right before anything connects.
        match coordinator::fetch_contacts(&coord, &self.cfg.data_dir).await {
            Ok(c) => {
                self.gate.replace(c.mutual_endpoints());
                self.contacts = c.contacts;
            }
            Err(e) => debug!("no contacts yet: {e:#}"),
        }
        let relay = match &self.cfg.relay {
            Some(r) => Some(r.clone()),
            None => reg
                .relay_url
                .as_deref()
                .map(|u| {
                    u.parse()
                        .context("coordinator advertised an invalid relay URL")
                })
                .transpose()?,
        };
        let endpoint = net::bind(self.key.clone(), relay.clone()).await?;
        let provider = send::Provider::new(self.gate.clone());
        let router = Router::builder(endpoint.clone())
            .accept(ALPN, provider.clone())
            .accept(screen::ALPN, self.screen.clone())
            .accept(folders::ALPN, self.folders.clone())
            .accept(chat::ALPN, self.chats.clone())
            .spawn();
        let relay_for = relay.clone();
        let addr_of: crate::sync::AddrOf = Arc::new(move |peer| {
            let to = EndpointAddr::new(peer);
            match &relay_for {
                Some(r) => to.with_relay_url(r.clone()),
                None => to,
            }
        });
        self.folders.start(endpoint.clone(), addr_of.clone());
        self.chats.start(endpoint.clone(), addr_of.clone());
        self.chats.set_my_name(&reg.name);
        self.net = Some(Net {
            coord,
            endpoint,
            provider,
            relay,
            addr_of,
            router,
        });
        if !self.show_online {
            self.send_presence();
        }
        self.reg = Some(reg);

        for key in self.shares.iter().map(|s| s.key).collect::<Vec<_>>() {
            self.hash_share(key);
        }
        if self.help_others {
            let net = self.net.as_ref().expect("just set");
            let (dir, provider, coord) = (
                self.cfg.data_dir.clone(),
                net.provider.clone(),
                net.coord.clone(),
            );
            tokio::spawn(async move {
                let served = tokio::task::spawn_blocking(move || seeds::serve_all(&dir, &provider))
                    .await
                    .unwrap_or_default();
                for share in served {
                    if let Err(e) = coord.announce(share, true).await {
                        debug!("announce failed: {e:#}");
                    }
                }
            });
        }
        let resume: Vec<u64> = self
            .transfers
            .iter()
            .filter(|t| t.saved.state == TransferState::Running)
            .map(|t| t.saved.id)
            .collect();
        for id in resume {
            self.start_transfer(id);
        }
        for cmd in std::mem::take(&mut self.pending) {
            self.command(cmd);
        }
        self.poll();
        Ok(())
    }

    // ----- commands from the UI -----

    fn command(&mut self, cmd: Command) {
        let needs_net = !matches!(
            cmd,
            Command::SetDownloadDir(_)
                | Command::SetAutoUpdate(_)
                | Command::SetHelpOthers(_)
                | Command::SetBackground(_)
                | Command::SetStartAtLogin(_)
                | Command::SetNotify(_)
                | Command::CheckForUpdate
                | Command::Pause(_)
                | Command::Remove(_)
                | Command::StopShare(_)
                | Command::SetContactName { .. }
                | Command::SaveGroup { .. }
                | Command::DeleteGroup(_)
                | Command::SetChatAutoDownload(_)
                | Command::SetReadReceipts(_)
                | Command::SetTheme(_)
        );
        if needs_net && self.net.is_none() {
            if matches!(
                cmd,
                Command::Share { .. } | Command::Accept(_) | Command::ChatAttach { .. }
            ) {
                self.notice(
                    "Not connected yet; this will start once SwarmShare is online.",
                    false,
                );
            }
            if !matches!(cmd, Command::Refresh) {
                self.pending.push(cmd);
            }
            return;
        }
        match cmd {
            Command::Share { paths, to } => {
                for path in paths {
                    if !path.is_file() && !path.is_dir() {
                        let shown = path.display().to_string();
                        self.notice(format!("{shown} is not a file or folder."), true);
                        continue;
                    }
                    let key = self.next_key();
                    self.shares.push(ShareEntry {
                        key,
                        path,
                        to: to.clone(),
                        chat: false,
                        post: None,
                        share: None,
                        error: None,
                        offered: false,
                    });
                    self.hash_share(key);
                }
                self.save();
            }
            Command::StopShare(key) => {
                if let Some(pos) = self.shares.iter().position(|s| s.key == key) {
                    let entry = self.shares.remove(pos);
                    if let (Some(share), Some(net)) = (entry.share, &self.net) {
                        net.provider.remove(&share.id);
                    }
                    self.save();
                }
            }
            Command::Accept(offer_id) => self.accept(&offer_id),
            Command::Decline(offer_id) => {
                self.handled_offers.insert(offer_id.clone());
                self.offers.retain(|o| o.id != offer_id);
                self.delete_offer(offer_id);
            }
            Command::Pause(id) => {
                if let Some(t) = self.transfers.iter_mut().find(|t| t.saved.id == id)
                    && t.saved.state == TransferState::Running
                {
                    if let Some(task) = t.task.take() {
                        task.abort();
                    }
                    t.saved.state = TransferState::Paused;
                    self.save();
                }
            }
            Command::Resume(id) => {
                if let Some(t) = self.transfers.iter_mut().find(|t| t.saved.id == id)
                    && matches!(
                        t.saved.state,
                        TransferState::Paused | TransferState::Failed(_)
                    )
                {
                    t.saved.state = TransferState::Running;
                    self.start_transfer(id);
                    self.save();
                }
            }
            Command::Remove(id) => {
                if let Some(pos) = self.transfers.iter().position(|t| t.saved.id == id) {
                    let mut t = self.transfers.remove(pos);
                    if let Some(task) = t.task.take() {
                        task.abort();
                    }
                    if let Ok(ticket) = t.saved.ticket.parse::<Ticket>() {
                        seeds::remove(&self.cfg.data_dir, &ticket.share);
                        let own = self
                            .shares
                            .iter()
                            .any(|s| s.share.as_ref().is_some_and(|s| s.id == ticket.share));
                        if let (Some(net), false) = (&self.net, own) {
                            net.provider.remove(&ticket.share);
                        }
                    }
                    if t.saved.state != TransferState::Done
                        && let Some(part) = t.progress.borrow().part_path.clone()
                    {
                        let _ = if part.is_dir() {
                            std::fs::remove_dir_all(part)
                        } else {
                            std::fs::remove_file(part)
                        };
                    }
                    self.save();
                }
            }
            Command::AddContact { device_id, name } => {
                let coord = self.coord();
                let events = self.events.clone();
                tokio::spawn(async move {
                    let result = coord.add_contact(&device_id).await;
                    let _ = events.send(Event::ContactAdded { name, result });
                });
            }
            Command::RemoveContact(device_id) => {
                let coord = self.coord();
                let events = self.events.clone();
                tokio::spawn(async move {
                    let result = coord.remove_contact(&device_id).await;
                    let _ = events.send(Event::ContactRemoved { device_id, result });
                });
            }
            Command::SetContactName { device_id, name } => {
                self.update_book(|b| b.set_name(&device_id, &name));
            }
            Command::SaveGroup {
                original,
                name,
                members,
            } => self.update_book(|b| b.save_group(original.as_deref(), &name, members)),
            Command::DeleteGroup(name) => self.update_book(|b| b.delete_group(&name)),
            Command::Rename(name) => {
                let name = name.trim().to_owned();
                if let Err(e) = validate_device_name(&name) {
                    self.notice(format!("{e:#}"), true);
                    return;
                }
                let (coord, token, dir) = (
                    self.coord(),
                    self.cfg.registration_token.clone(),
                    self.cfg.data_dir.clone(),
                );
                let Some(mut reg) = self.reg.clone() else {
                    return;
                };
                let events = self.events.clone();
                tokio::spawn(async move {
                    let r = async {
                        let device = coord.register(&name, token).await?;
                        reg.name = device.name;
                        reg.save(&dir)?;
                        Ok(reg)
                    }
                    .await;
                    let _ = events.send(Event::Renamed(r));
                });
            }
            Command::SetDownloadDir(dir) => {
                self.download_dir = dir;
                self.save();
            }
            Command::SetNotify(on) => {
                self.notify = on;
                self.save();
            }
            Command::ChatAttach {
                conversation,
                paths,
                caption,
                reply_to,
            } => {
                let mut caption = caption;
                for path in paths {
                    if !path.is_file() && !path.is_dir() {
                        let shown = path.display().to_string();
                        self.notice(format!("{shown} is not a file or folder."), true);
                        continue;
                    }
                    let key = self.next_key();
                    self.shares.push(ShareEntry {
                        key,
                        path,
                        to: Vec::new(),
                        chat: true,
                        // The caption and reply go with the first file.
                        post: Some(ChatPost {
                            conversation,
                            caption: caption.take(),
                            reply_to,
                        }),
                        share: None,
                        error: None,
                        offered: true,
                    });
                    self.hash_share(key);
                }
                self.save();
            }
            Command::ChatDownload {
                conversation,
                message,
            } => {
                if let Some((a, via)) = self.chats.attachment(conversation, message) {
                    self.chat_download(conversation, message, &a, via);
                }
            }
            Command::SetChatAutoDownload(mb) => {
                self.chat_auto_mb = mb;
                self.save();
            }
            Command::SetReadReceipts(on) => {
                self.read_receipts = on;
                self.chats
                    .set_settings(chat::ChatSettings { read_receipts: on });
                self.save();
            }
            Command::SetTheme(t) => {
                self.theme = t;
                self.save();
            }
            Command::SetShowOnline(on) => {
                self.show_online = on;
                self.save();
                self.send_presence();
            }
            Command::SetBackground(on) => {
                self.background = on;
                self.save();
            }
            Command::SetStartAtLogin(on) => {
                match background::set_start_at_login(on) {
                    Ok(()) => self.start_at_login = on,
                    Err(e) => {
                        self.notice(format!("Couldn't change starting at login: {e:#}"), true)
                    }
                }
                self.save();
            }
            Command::SetHelpOthers(on) => {
                self.help_others = on;
                if !on {
                    seeds::remove_all(&self.cfg.data_dir);
                    if let Some(net) = &self.net {
                        let own: HashSet<ShareId> = self
                            .shares
                            .iter()
                            .filter_map(|s| s.share.as_ref())
                            .map(|s| s.id)
                            .collect();
                        for share in net.provider.shares() {
                            if !own.contains(&share.id) {
                                net.provider.remove(&share.id);
                            }
                        }
                    }
                }
                // Turned on: files received from now on are offered.
                self.save();
            }
            Command::SetAutoUpdate(on) => {
                self.update.auto = on;
                if !on {
                    // Don't install something they've just said no to.
                    update::discard(&self.cfg.data_dir);
                    self.update.ready = None;
                }
                self.save();
                if on {
                    self.check_for_update(false);
                }
            }
            Command::CheckForUpdate => self.check_for_update(true),
            Command::ShareScreen(device_id) => self.share_screen(&device_id),
            Command::Refresh => self.poll(),
        }
    }

    fn share_screen(&mut self, device_id: &str) {
        let peer = self
            .contacts
            .iter()
            .find(|c| c.device_id == device_id && c.state == ContactState::Mutual)
            .and_then(|c| c.endpoint_id);
        let (Some(peer), Some(net)) = (peer, &self.net) else {
            return;
        };
        let mut to = EndpointAddr::new(peer);
        if let Some(relay) = &net.relay {
            to = to.with_relay_url(relay.clone());
        }
        let (screen, endpoint) = (self.screen.clone(), net.endpoint.clone());
        tokio::spawn(async move { screen.share(endpoint, to).await });
    }

    fn coord(&self) -> Coordinator {
        self.net.as_ref().expect("checked by caller").coord.clone()
    }

    fn update_book(&mut self, change: impl FnOnce(&mut Book) -> Result<()>) {
        match Book::update(&self.cfg.data_dir, change) {
            Ok(book) => self.book = book,
            Err(e) => self.notice(format!("Couldn't save: {e:#}"), true),
        }
    }

    fn hash_share(&mut self, key: u64) {
        let Some(net) = &self.net else { return };
        let Some(entry) = self.shares.iter().find(|s| s.key == key) else {
            return;
        };
        let (provider, path, events) = (
            net.provider.clone(),
            entry.path.clone(),
            self.events.clone(),
        );
        tokio::spawn(async move {
            let r = provider.add(&path).await;
            let _ = events.send(Event::ShareReady(key, r));
        });
    }

    fn accept(&mut self, offer_id: &str) {
        let Some(offer) = self.offers.iter().find(|o| o.id == offer_id).cloned() else {
            return;
        };
        if let Err(e) = offer.ticket.parse::<Ticket>() {
            self.notice(format!("This offer can't be used: {e:#}"), true);
            return;
        }
        self.handled_offers.insert(offer.id.clone());
        self.offers.retain(|o| o.id != offer.id);
        let id = self.next_key();
        let (_, rx) = watch::channel(get::Progress::default());
        self.transfers.push(TransferEntry {
            saved: SavedTransfer {
                id,
                ticket: offer.ticket.clone(),
                name: offer.name.clone(),
                from: offer_sender(&self.book, &self.contacts, &offer),
                size: offer.size,
                out_dir: self.download_dir.clone(),
                state: TransferState::Running,
                saved_as: None,
                chat: None,
            },
            progress: rx,
            task: None,
        });
        self.start_transfer(id);
        self.save();
        self.delete_offer(offer.id);
    }

    /// Shares a file for a chat: once it's ready, posts it with a ticket (and a preview for
    /// pictures), and tells the tracker this device has it.
    fn post_file(
        &self,
        endpoint: Endpoint,
        coord: Coordinator,
        share: Arc<send::Share>,
        path: PathBuf,
        post: ChatPost,
    ) {
        let (chats, events) = (self.chats.clone(), self.events.clone());
        tokio::spawn(async move {
            // The ticket must carry the relay address, which is known once online.
            net::wait_online(&endpoint, Duration::from_secs(10)).await;
            let ticket = Ticket {
                provider: endpoint.addr(),
                share: share.id,
            };
            let thumbnail = if path.is_file() {
                tokio::task::spawn_blocking(move || chat::thumb::make(&path))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            let name = share.manifest.name.clone();
            let r = chats.send_attachment(
                post.conversation,
                Attachment {
                    name: name.clone(),
                    size: share.manifest.size,
                    files: share.files,
                    ticket: ticket.to_string(),
                    thumbnail,
                    caption: post.caption.filter(|c| !c.trim().is_empty()),
                    reply_to: post.reply_to,
                },
            );
            if let Err(e) = coord.announce(share.id, true).await {
                debug!("announce failed: {e:#}");
            }
            let _ = events.send(Event::ChatPosted(name, r));
        });
    }

    /// Starts fetching a file posted in a chat (once).
    fn chat_download(
        &mut self,
        conversation: ConversationId,
        message: MessageRef,
        a: &Attachment,
        via: Option<PublicKey>,
    ) {
        if self
            .transfers
            .iter()
            .any(|t| t.saved.chat == Some((conversation, message)))
        {
            return;
        }
        let Ok(mut ticket) = a.ticket.parse::<Ticket>() else {
            return;
        };
        // In a group, a file by someone who isn't a contact comes through members who are.
        if let (Some(via), Some(net)) = (via, &self.net) {
            ticket.provider = (net.addr_of)(via);
        }
        let from = self
            .contacts
            .iter()
            .find(|c| c.endpoint_id == Some(message.author))
            .map_or_else(|| "a chat".to_owned(), |c| self.book.label(c).to_owned());
        let id = self.next_key();
        let (_, rx) = watch::channel(get::Progress::default());
        self.transfers.push(TransferEntry {
            saved: SavedTransfer {
                id,
                ticket: ticket.to_string(),
                name: a.name.clone(),
                from,
                size: a.size,
                out_dir: self.download_dir.clone(),
                state: TransferState::Running,
                saved_as: None,
                chat: Some((conversation, message)),
            },
            progress: rx,
            task: None,
        });
        self.start_transfer(id);
        self.save();
    }

    fn send_presence(&self) {
        let Some(net) = &self.net else { return };
        let (coord, visible) = (net.coord.clone(), self.show_online);
        tokio::spawn(async move {
            if let Err(e) = coord.set_presence(visible).await {
                debug!("presence setting not sent: {e:#}");
            }
        });
    }

    fn delete_offer(&self, id: String) {
        let coord = self.coord();
        tokio::spawn(async move {
            if let Err(e) = coord.delete_offer(&id).await {
                debug!("deleting offer failed: {e:#}");
            }
        });
    }

    fn start_transfer(&mut self, id: u64) {
        let Some(net) = &self.net else { return };
        let Some(t) = self.transfers.iter_mut().find(|t| t.saved.id == id) else {
            return;
        };
        let ticket: Ticket = match t.saved.ticket.parse() {
            Ok(ticket) => ticket,
            Err(e) => {
                t.saved.state = TransferState::Failed(format!("{e:#}"));
                return;
            }
        };
        let (tx, rx) = watch::channel(get::Progress {
            name: Some(t.saved.name.clone()),
            total: t.saved.size,
            ..Default::default()
        });
        t.progress = rx;
        let opts = get::Options {
            out_dir: t.saved.out_dir.clone(),
            parallel: 8,
            max_attempts: None,
            quiet: true,
            gate: self.gate.clone(),
            progress: Some(tx),
            unique_name: true,
            tracker: Some(get::Tracker::Coordinator(Box::new(net.coord.clone()))),
            provider: self.help_others.then(|| net.provider.clone()),
            seed_dir: self.help_others.then(|| self.cfg.data_dir.clone()),
        };
        let (endpoint, events) = (net.endpoint.clone(), self.events.clone());
        t.task = Some(tokio::spawn(async move {
            let r = get::download(&endpoint, &ticket, &opts).await;
            let _ = events.send(Event::TransferEnded(id, r));
        }));
    }

    fn poll(&mut self) {
        if self.polling {
            return;
        }
        let Some(net) = &self.net else { return };
        self.polling = true;
        let (coord, dir, events) = (
            net.coord.clone(),
            self.cfg.data_dir.clone(),
            self.events.clone(),
        );
        tokio::spawn(async move {
            let r = async {
                let contacts = coordinator::fetch_contacts(&coord, &dir).await?;
                let offers = coord.offers().await?;
                Ok((contacts.contacts, offers))
            }
            .await;
            let _ = events.send(Event::Polled(r));
        });
    }

    fn check_for_update(&mut self, retry: bool) {
        if !update::supported() || self.update.checking {
            return;
        }
        self.update.checking = true;
        let base = self
            .reg
            .as_ref()
            .map_or(&self.cfg.coordinator, |r| &r.coordinator)
            .clone();
        let (dir, events) = (self.cfg.data_dir.clone(), self.events.clone());
        tokio::spawn(async move {
            let r = update::fetch(&base, &dir, retry).await;
            let _ = events.send(Event::UpdateChecked(r));
        });
    }

    fn announce(&self) {
        let Some(net) = &self.net else { return };
        for share in net.provider.shares() {
            let coord = net.coord.clone();
            tokio::spawn(async move {
                if let Err(e) = coord.announce(share.id, share.is_complete()).await {
                    debug!("announce failed: {e:#}");
                }
            });
        }
    }

    // ----- results of background work -----

    async fn event(&mut self, ev: Event) {
        match ev {
            Event::Notice(text, error) => self.notice(text, error),
            Event::Registered(Ok(reg)) => {
                if self.reg.is_none()
                    && let Err(e) = self.go_online(reg).await
                {
                    self.status = Status::Offline(format!("{e:#}"));
                }
            }
            Event::Registered(Err(e)) => self.status = Status::Offline(format!("{e:#}")),
            Event::ShareReady(key, result) => {
                let Some(entry) = self.shares.iter_mut().find(|s| s.key == key) else {
                    return;
                };
                match result {
                    Ok(share) => {
                        entry.share = Some(share.clone());
                        if let (Some(post), Some(net)) = (entry.post.take(), &self.net) {
                            let path = entry.path.clone();
                            self.post_file(
                                net.endpoint.clone(),
                                net.coord.clone(),
                                share,
                                path,
                                post,
                            );
                            return;
                        }
                        let to = entry.to.clone();
                        if !entry.offered
                            && let Some(net) = &self.net
                        {
                            entry.offered = true;
                            let note = (share.skipped > 0).then(|| {
                                format!(
                                    "Links aren't sent: {} in {} left out.",
                                    share.skipped, share.manifest.name
                                )
                            });
                            self.offer(net.endpoint.clone(), net.coord.clone(), share, to);
                            if let Some(note) = note {
                                self.notice(note, false);
                            }
                            self.save();
                        }
                    }
                    Err(e) => {
                        entry.error = Some(format!("{e:#}"));
                        let name = entry.path.display().to_string();
                        self.notice(format!("Can't share {name}: {e:#}"), true);
                        self.save();
                    }
                }
            }
            Event::Offered(name, Ok(res)) => {
                if !res.delivered.is_empty() {
                    let who: Vec<String> = res
                        .delivered
                        .iter()
                        .map(|id| self.contact_name(id))
                        .collect();
                    self.notice(format!("Sent {name} to {}.", who.join(", ")), false);
                }
                if !res.not_delivered.is_empty() {
                    self.notice(
                        format!(
                            "{name} couldn't be offered to {}: not a mutual contact.",
                            res.not_delivered
                                .iter()
                                .map(|id| self.contact_name(id))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        true,
                    );
                }
            }
            Event::Offered(name, Err(e)) => {
                self.notice(format!("Couldn't send {name}: {e:#}"), true)
            }
            Event::Polled(result) => {
                self.polling = false;
                match result {
                    Ok((contacts, offers)) => {
                        self.status = Status::Online;
                        self.gate.replace(
                            contacts
                                .iter()
                                .filter(|c| c.state == ContactState::Mutual)
                                .filter_map(|c| c.endpoint_id),
                        );
                        // A contact who just came online may have messages waiting for them.
                        let online: HashSet<PublicKey> = contacts
                            .iter()
                            .filter(|c| c.state == ContactState::Mutual && online(c))
                            .filter_map(|c| c.endpoint_id)
                            .collect();
                        let offline: HashSet<PublicKey> = contacts
                            .iter()
                            .filter(|c| {
                                c.state == ContactState::Mutual
                                    && c.last_seen.is_some()
                                    && !self::online(c)
                            })
                            .filter_map(|c| c.endpoint_id)
                            .collect();
                        self.chats.set_presence(online.clone(), offline);
                        self.online = online;
                        self.contacts = contacts;
                        // The command line may have changed it. (A damaged file was
                        // reported at startup, and is reported again on the next change.)
                        if let Ok(book) = Book::load(&self.cfg.data_dir) {
                            self.book = book;
                        }
                        let live: HashSet<&str> = offers.iter().map(|o| o.id.as_str()).collect();
                        self.handled_offers.retain(|id| live.contains(id.as_str()));
                        let mut fresh = Vec::new();
                        let (book, contacts) = (&self.book, &self.contacts);
                        self.offers = offers
                            .into_iter()
                            .filter(|o| !self.handled_offers.contains(&o.id))
                            .inspect(|o| {
                                if self.seen_offers.insert(o.id.clone()) {
                                    fresh.push(format!(
                                        "{} wants to send you {}",
                                        offer_sender(book, contacts, o),
                                        o.name
                                    ));
                                }
                            })
                            .collect();
                        for text in fresh {
                            self.notice(text, false);
                        }
                    }
                    Err(e) => self.status = Status::Offline(format!("{e:#}")),
                }
            }
            Event::TransferEnded(id, result) => {
                let Some(t) = self.transfers.iter_mut().find(|t| t.saved.id == id) else {
                    return;
                };
                t.task = None;
                let name = t.saved.name.clone();
                match result {
                    Ok(path) => {
                        t.saved.state = TransferState::Done;
                        t.saved.saved_as = Some(path);
                        self.notice(format!("Received {name}."), false);
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        t.saved.state = TransferState::Failed(msg.clone());
                        self.notice(format!("{name} failed: {msg}"), true);
                    }
                }
                self.save();
            }
            Event::ContactAdded { name, result } => {
                match result {
                    Ok(c) => {
                        if !name.trim().is_empty() {
                            self.update_book(|b| b.set_name(&c.device_id, &name));
                        }
                        let who = self.book.label(&c);
                        let text = match c.state {
                            ContactState::Mutual => format!("You and {who} are now connected."),
                            _ => format!(
                                "Request sent to {who}. You're connected once they add you too."
                            ),
                        };
                        self.notice(text, false);
                    }
                    Err(e) => self.notice(format!("{e:#}"), true),
                }
                self.poll();
            }
            Event::ContactRemoved { device_id, result } => {
                match result {
                    Ok(()) => {
                        let id = normalize_device_id(&device_id).unwrap_or(device_id);
                        self.update_book(|b| {
                            b.forget(&id);
                            Ok(())
                        });
                        self.notice("Contact removed.", false);
                    }
                    Err(e) => self.notice(format!("{e:#}"), true),
                }
                self.poll();
            }
            Event::Renamed(Ok(reg)) => {
                self.notice(
                    format!("This device is now called \"{}\".", reg.name),
                    false,
                );
                self.chats.set_my_name(&reg.name);
                self.reg = Some(reg);
            }
            Event::ChatFile(f) => {
                let limit = self.chat_auto_mb.saturating_mul(1024 * 1024);
                if f.attachment.size <= limit {
                    self.chat_download(f.conversation, f.message, &f.attachment, f.via);
                }
            }
            Event::ChatPosted(name, Err(e)) => {
                self.notice(format!("Couldn't post {name}: {e:#}"), true);
            }
            Event::ChatPosted(_, Ok(())) => {}
            Event::UpdateChecked(result) => {
                self.update.checking = false;
                match result {
                    Ok(version) => {
                        self.update.ready = version;
                        self.update.outcome = Some(Ok(()));
                    }
                    Err(e) => {
                        warn!("update check failed: {e:#}");
                        self.update.outcome = Some(Err(format!("{e:#}")));
                    }
                }
            }
            Event::Renamed(Err(e)) => self.notice(format!("Rename failed: {e:#}"), true),
        }
    }

    fn contact_name(&self, device_id: &str) -> String {
        self.book.label_for(&self.contacts, device_id)
    }

    fn offer(
        &self,
        endpoint: Endpoint,
        coord: Coordinator,
        share: Arc<send::Share>,
        to: Vec<String>,
    ) {
        if to.is_empty() {
            return;
        }
        let events = self.events.clone();
        tokio::spawn(async move {
            // The ticket must carry the relay address, which is known once online.
            net::wait_online(&endpoint, Duration::from_secs(10)).await;
            let ticket = Ticket {
                provider: endpoint.addr(),
                share: share.id,
            };
            let r = coord
                .send_offer(&SendOfferRequest {
                    to,
                    ticket: ticket.to_string(),
                    name: share.manifest.name.clone(),
                    size: share.manifest.size,
                    files: share.files,
                })
                .await;
            if let Err(e) = coord.announce(share.id, true).await {
                debug!("announce failed: {e:#}");
            }
            let _ = events.send(Event::Offered(share.manifest.name.clone(), r));
        });
    }

    // ----- snapshot for the UI -----

    fn publish(&mut self) {
        self.notices.retain(|n| n.at.elapsed() < NOTICE_FOR);
        let shares = self
            .shares
            .iter()
            .map(|s| ShareView {
                key: s.key,
                name: s.share.as_ref().map_or_else(
                    || {
                        s.path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    },
                    |sh| sh.manifest.name.clone(),
                ),
                path: s.path.clone(),
                size: s.share.as_ref().map_or(0, |sh| sh.manifest.size),
                files: s.share.as_ref().and_then(|sh| sh.files),
                recipients: s.to.clone(),
                served: s.share.as_ref().map_or(0, |sh| sh.served_bytes()),
                peers: s.share.as_ref().map_or(0, |sh| sh.peer_count()),
                hashing: s.share.is_none() && s.error.is_none(),
                error: s.error.clone(),
            })
            .collect();
        let transfers = self
            .transfers
            .iter()
            .rev()
            .map(|t| TransferView {
                id: t.saved.id,
                name: t.saved.name.clone(),
                from: t.saved.from.clone(),
                size: t.saved.size,
                progress: t.progress.borrow().clone(),
                state: t.saved.state.clone(),
                out_dir: t.saved.out_dir.clone(),
                saved_as: t.saved.saved_as.clone(),
                chat: t.saved.chat,
            })
            .collect();
        {
            let mut snap = self.snapshot.lock().expect("poisoned");
            snap.device = self.reg.as_ref().map(|r| Device {
                device_id: r.device_id.clone(),
                name: r.name.clone(),
            });
            snap.status = self.status.clone();
            snap.contacts = self.contacts.clone();
            snap.contacts
                .sort_by_cached_key(|c| self.book.label(c).to_lowercase());
            snap.book = self.book.clone();
            snap.offers = self.offers.clone();
            snap.shares = shares;
            snap.transfers = transfers;
            snap.download_dir = self.download_dir.clone();
            snap.notices = self.notices.clone();
            snap.update = self.update.clone();
            snap.help_others = self.help_others;
            snap.background = self.background;
            snap.start_at_login = self.start_at_login;
            snap.notify = self.notify;
            snap.chat_auto_mb = self.chat_auto_mb;
            snap.read_receipts = self.read_receipts;
            snap.show_online = self.show_online;
            snap.theme = self.theme;
        }
        (self.repaint)();
    }
}
