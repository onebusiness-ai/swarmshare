//! Chat between mutual contacts, device to device. No server ever holds a message: the
//! coordinator only helps devices find each other.
//!
//! Each device keeps the conversations it's in ([`store`]). When two contacts connect, each
//! sends the descriptions of the groups they share ([`Wire::Groups`]), then says what it has of
//! every conversation they share ([`Wire::Hello`]); each then sends the other what it's missing,
//! and new messages as they're written. An [`Wire::Ack`] after storing is the "delivered" tick,
//! a [`Wire::Read`] the "read" one. A message waits on its author's device until someone who
//! should have it can be reached.
//!
//! Groups: the owner signs who's in it ([`GroupInfo`]). Members pass every message on to the
//! members they're connected to (only mutual contacts connect), so a message reaches members
//! who aren't the author's contacts. Each message is signed by its author, so passing it on
//! can't change it.

pub mod store;
pub mod thumb;
mod view;

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint, PublicKey, SecretKey,
    endpoint::{Connection, RecvStream},
    protocol::{AcceptError, ProtocolHandler},
};
use swarmshare_proto::{
    chat::{
        Attachment, Body, ChatMessage, ConversationId, GroupEvent, GroupInfo, MAX_BATCH,
        MAX_GROUPS, MAX_MEMBERS, MAX_WIRE, Member, MessageRef, Vector, Wire, validate_group_name,
    },
    sync::Signed,
};
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, info, warn};

pub use self::view::{Content, ConversationView, MessageView, Tick};
pub use swarmshare_proto::chat::ALPN;

use self::store::{Conversation, Kind};
use crate::{
    coordinator::Gate,
    net::{self, Route},
    send::CLOSE_NOT_A_CONTACT,
    sync::AddrOf,
};

/// How often contacts who seem offline are tried anyway, when something waits for them.
const DIAL_OFFLINE_EVERY: Duration = Duration::from_secs(120);
const DIAL_EVERY: Duration = Duration::from_secs(20);
const CONNECT_WITHIN: Duration = Duration::from_secs(15);
/// A connection this device made closes when nothing has happened for this long and
/// nothing is waiting.
const IDLE_CLOSE: Duration = Duration::from_secs(120);
/// "Typing…" shows this long after the last sign.
pub const TYPING_SHOWS: Duration = Duration::from_secs(6);
const CLOSE_DUPLICATE: u32 = 3;
const CLOSE_IDLE: u32 = 4;

/// A message from someone else, for notifications.
#[derive(Debug, Clone)]
pub struct Incoming {
    pub conversation: ConversationId,
    pub from: PublicKey,
    /// The group's name, for a group.
    pub group: Option<String>,
    /// The author's name in the group (for members who aren't contacts).
    pub from_name: Option<String>,
    pub text: String,
}

/// A file someone posted, for the engine to fetch.
#[derive(Debug, Clone)]
pub struct FileArrived {
    pub conversation: ConversationId,
    pub message: MessageRef,
    pub attachment: Attachment,
    /// Another member to fetch it from when the author isn't a contact (groups).
    pub via: Option<PublicKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChatSettings {
    /// Tell contacts when their messages were read (and see when they read).
    pub read_receipts: bool,
}

struct Net {
    endpoint: Endpoint,
    addr_of: AddrOf,
}

struct Peer {
    conn: Connection,
    dialed: bool,
    out: mpsc::UnboundedSender<Wire>,
}

#[derive(Default)]
struct State {
    conversations: HashMap<ConversationId, Conversation>,
    peers: HashMap<PublicKey, Peer>,
    dialing: HashSet<PublicKey>,
    incoming: Vec<Incoming>,
    /// Who's typing where, and since when.
    typing: HashMap<(ConversationId, PublicKey), Instant>,
    /// Contacts the coordinator says are online, and those it says aren't.
    online: HashSet<PublicKey>,
    offline: HashSet<PublicKey>,
    /// When each contact was last tried.
    tried: HashMap<PublicKey, Instant>,
}

struct Inner {
    key: SecretKey,
    dir: PathBuf,
    gate: Gate,
    repaint: Arc<dyn Fn() + Send + Sync>,
    state: Mutex<State>,
    settings: Mutex<ChatSettings>,
    /// The name contacts see for this device, for groups it creates or is added to.
    my_name: Mutex<String>,
    files: Mutex<Option<mpsc::UnboundedSender<FileArrived>>>,
    /// Bumped whenever there's something new to send.
    changed: watch::Sender<u64>,
    dial_now: Notify,
    net: OnceLock<Net>,
}

#[derive(Clone)]
pub struct Chats(Arc<Inner>);

impl std::fmt::Debug for Chats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Chats")
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// One line about a message, for lists and notifications.
pub fn preview(body: Option<&Body>) -> String {
    match body {
        Some(Body::Text { text, .. }) => text.lines().next().unwrap_or_default().to_owned(),
        Some(Body::Attachment(a)) => match &a.caption {
            Some(c) if !c.trim().is_empty() => {
                format!("📎 {}: {}", a.name, c.lines().next().unwrap_or_default())
            }
            _ => format!("📎 {}", a.name),
        },
        Some(Body::Reaction { emoji, .. }) => format!("Reacted {emoji}"),
        Some(Body::Edit { text, .. }) => text.lines().next().unwrap_or_default().to_owned(),
        Some(Body::Delete { .. }) => "This message was deleted".to_owned(),
        Some(Body::Group(e)) => match e {
            GroupEvent::Created { name } => format!("Created the group \"{name}\""),
            GroupEvent::Renamed { name } => format!("Renamed the group to \"{name}\""),
            GroupEvent::Added { members } => format!("Added {} member(s)", members.len()),
            GroupEvent::Removed { .. } => "Removed a member".to_owned(),
            GroupEvent::Left => "Left the group".to_owned(),
        },
        None => "This message needs a newer SwarmShare".to_owned(),
    }
}

fn random16() -> [u8; 16] {
    let mut out = [0; 16];
    out.copy_from_slice(&SecretKey::generate().to_bytes()[..16]);
    out
}

impl Chats {
    /// Loads the conversations kept on this device. Nothing connects until [`Chats::start`].
    pub fn new(
        key: SecretKey,
        data_dir: PathBuf,
        gate: Gate,
        repaint: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let dir = data_dir.join("chat");
        let state = State {
            conversations: store::load_all(&dir),
            ..State::default()
        };
        Self(Arc::new(Inner {
            key,
            dir,
            gate,
            repaint,
            state: Mutex::new(state),
            settings: Mutex::new(ChatSettings {
                read_receipts: true,
            }),
            my_name: Mutex::new(String::new()),
            files: Mutex::new(None),
            changed: watch::channel(0).0,
            dial_now: Notify::new(),
            net: OnceLock::new(),
        }))
    }

    /// Goes online: delivers what's waiting, and keeps doing so.
    pub fn start(&self, endpoint: Endpoint, addr_of: AddrOf) {
        if self.0.net.set(Net { endpoint, addr_of }).is_err() {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move { this.dial_loop().await });
    }

    /// Where files posted by others are announced (the engine fetches them).
    pub fn on_files(&self, tx: mpsc::UnboundedSender<FileArrived>) {
        *self.0.files.lock().expect("poisoned") = Some(tx);
    }

    pub fn set_settings(&self, s: ChatSettings) {
        let changed = {
            let mut cur = self.0.settings.lock().expect("poisoned");
            let changed = *cur != s;
            *cur = s;
            changed
        };
        if changed {
            self.bump();
            self.repaint();
        }
    }

    pub fn settings(&self) -> ChatSettings {
        *self.0.settings.lock().expect("poisoned")
    }

    pub fn set_my_name(&self, name: &str) {
        *self.0.my_name.lock().expect("poisoned") = name.to_owned();
    }

    /// Who the coordinator says is online and who isn't. Contacts known to be offline are
    /// only tried now and then; the others (online, or not saying) right away.
    pub fn set_presence(&self, online: HashSet<PublicKey>, offline: HashSet<PublicKey>) {
        let new = {
            let mut st = self.lock();
            let new = online.difference(&st.online).next().is_some();
            for k in &online {
                st.tried.remove(k);
            }
            st.online = online;
            st.offline = offline;
            new
        };
        if new {
            self.poke();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.state.lock().expect("poisoned")
    }

    pub fn me(&self) -> PublicKey {
        self.0.key.public()
    }

    fn repaint(&self) {
        (self.0.repaint)();
    }

    fn bump(&self) {
        self.0.changed.send_modify(|v| *v += 1);
    }

    /// Try delivering now.
    pub fn poke(&self) {
        self.0.dial_now.notify_one();
    }

    /// How the connection with a contact goes right now, if there is one.
    pub fn route(&self, peer: &PublicKey) -> Option<Route> {
        self.lock()
            .peers
            .get(peer)
            .and_then(|p| net::route(&p.conn))
    }

    /// Messages from others since the last call, for notifications.
    pub fn take_incoming(&self) -> Vec<Incoming> {
        std::mem::take(&mut self.lock().incoming)
    }

    // ----- writing -----

    /// The conversation with a contact, made if there's none yet.
    pub fn direct(&self, peer: PublicKey) -> Result<ConversationId> {
        let id = ConversationId::direct(&self.me(), &peer);
        let mut st = self.lock();
        match st.conversations.entry(id) {
            Entry::Vacant(e) => {
                e.insert(Conversation::new(&self.0.dir, id, Kind::Direct(peer))?);
            }
            Entry::Occupied(mut e) => e.get_mut().unhide()?,
        }
        Ok(id)
    }

    /// Signs and stores a message by this device; it goes out as soon as someone who should
    /// have it can be reached.
    fn post(&self, id: ConversationId, body: Body) -> Result<MessageRef> {
        let body = body.encode()?;
        let me = self.me();
        let r = {
            let mut st = self.lock();
            let c = st
                .conversations
                .get_mut(&id)
                .context("no such conversation")?;
            ensure!(c.may_write(&me), "you're not in this group any more");
            let msg = ChatMessage {
                conversation: id,
                author: me,
                seq: c.next_seq(&me),
                // Never before the newest message here, so it shows last even when this
                // clock is behind.
                sent_at: now_ms().max(
                    c.messages
                        .iter()
                        .map(|s| s.msg.sent_at + 1)
                        .max()
                        .unwrap_or(0),
                ),
                body,
            };
            let r = msg.id();
            let signed = Signed::sign(&msg, &self.0.key)?;
            c.insert(signed, msg)?;
            r
        };
        self.bump();
        self.poke();
        self.repaint();
        Ok(r)
    }

    pub fn send_text(
        &self,
        id: ConversationId,
        text: &str,
        reply_to: Option<MessageRef>,
    ) -> Result<()> {
        self.post(
            id,
            Body::Text {
                text: text.trim_end().to_owned(),
                reply_to,
            },
        )
        .map(|_| ())
    }

    pub fn send_attachment(&self, id: ConversationId, a: Attachment) -> Result<()> {
        self.post(id, Body::Attachment(a)).map(|_| ())
    }

    /// An emoji on a message; the same one again (or an empty one) takes it back.
    pub fn react(&self, id: ConversationId, to: MessageRef, emoji: &str) -> Result<()> {
        let current = self
            .messages(id)
            .into_iter()
            .find(|m| m.id == to)
            .and_then(|m| m.reactions.into_iter().find(|r| r.mine).map(|r| r.emoji));
        let emoji = if current.as_deref() == Some(emoji) {
            String::new()
        } else {
            emoji.to_owned()
        };
        self.post(id, Body::Reaction { to, emoji }).map(|_| ())
    }

    pub fn edit(&self, id: ConversationId, of: MessageRef, text: &str) -> Result<()> {
        ensure!(
            of.author == self.me(),
            "only your own messages can be edited"
        );
        self.post(
            id,
            Body::Edit {
                of,
                text: text.trim_end().to_owned(),
            },
        )
        .map(|_| ())
    }

    /// Deletes one of this device's messages on every device.
    pub fn delete_for_everyone(&self, id: ConversationId, of: MessageRef) -> Result<()> {
        ensure!(
            of.author == self.me(),
            "only your own messages can be deleted for everyone"
        );
        self.post(id, Body::Delete { of }).map(|_| ())
    }

    /// This device's user is typing: tells the others in the conversation who are connected.
    pub fn typing(&self, id: ConversationId) {
        let me = self.me();
        let st = self.lock();
        let Some(c) = st.conversations.get(&id) else {
            return;
        };
        if !c.may_write(&me) {
            return;
        }
        for (peer, p) in &st.peers {
            if self.shares(c, peer) {
                let _ = p.out.send(Wire::Typing { conversation: id });
            }
        }
    }

    /// The user has seen everything in this conversation.
    pub fn mark_read(&self, id: ConversationId) {
        let changed = self
            .lock()
            .conversations
            .get_mut(&id)
            .map(|c| c.mark_read())
            .transpose();
        match changed {
            Ok(Some(true)) => {
                self.bump();
                self.repaint();
            }
            Ok(_) => {}
            Err(e) => warn!("chat: {e:#}"),
        }
    }

    /// Deletes a conversation's messages from this device (the others keep their copies).
    pub fn delete(&self, id: ConversationId) -> Result<()> {
        if let Some(c) = self.lock().conversations.get_mut(&id) {
            c.clear()?;
        }
        self.repaint();
        Ok(())
    }

    pub fn set_flags(&self, id: ConversationId, muted: bool, pinned: bool, archived: bool) {
        if let Some(c) = self.lock().conversations.get_mut(&id)
            && let Err(e) = c.set_flags(muted, pinned, archived)
        {
            warn!("chat: {e:#}");
        }
        self.repaint();
    }

    // ----- groups -----

    /// Makes a group of this device and these contacts (with the names their devices show).
    pub fn create_group(&self, name: &str, members: Vec<Member>) -> Result<ConversationId> {
        validate_group_name(name.trim())?;
        ensure!(!members.is_empty(), "pick at least one contact");
        ensure!(
            members.len() < MAX_MEMBERS,
            "a group has at most {MAX_MEMBERS} members"
        );
        for m in &members {
            ensure!(self.0.gate.allows(&m.key), "{} isn't a contact", m.name);
        }
        let me = self.me();
        let nonce = random16();
        let conversation = ConversationId::group(&me, &nonce);
        let mut all = vec![Member {
            key: me,
            name: self.0.my_name.lock().expect("poisoned").clone(),
        }];
        all.extend(members.into_iter().filter(|m| m.key != me));
        let info = GroupInfo {
            conversation,
            nonce,
            owner: me,
            version: 1,
            name: name.trim().to_owned(),
            members: all,
            removed: Vec::new(),
        };
        let signed = Signed::sign(&info, &self.0.key)?;
        info.validate()?;
        {
            let mut st = self.lock();
            let mut c = Conversation::new(&self.0.dir, conversation, Kind::Group)?;
            c.set_group(signed, &info)?;
            st.conversations.insert(conversation, c);
        }
        self.post(
            conversation,
            Body::Group(GroupEvent::Created {
                name: info.name.clone(),
            }),
        )?;
        Ok(conversation)
    }

    /// Owner only: a new version of the group's description.
    fn change_group(&self, id: ConversationId, change: impl FnOnce(&mut GroupInfo)) -> Result<()> {
        let me = self.me();
        {
            let mut st = self.lock();
            let c = st.conversations.get_mut(&id).context("no such group")?;
            let mut info = c.group().context("not a group")?;
            ensure!(info.owner == me, "only the group's owner can change it");
            change(&mut info);
            info.version += 1;
            info.validate()?;
            let signed = Signed::sign(&info, &self.0.key)?;
            c.set_group(signed, &info)?;
            // Members removed get no more messages; this device keeps its copy.
        }
        self.send_groups_to_all();
        self.bump();
        self.repaint();
        Ok(())
    }

    pub fn rename_group(&self, id: ConversationId, name: &str) -> Result<()> {
        let name = name.trim().to_owned();
        validate_group_name(&name)?;
        self.change_group(id, |g| g.name = name.clone())?;
        self.post(id, Body::Group(GroupEvent::Renamed { name }))?;
        Ok(())
    }

    pub fn add_members(&self, id: ConversationId, members: Vec<Member>) -> Result<()> {
        for m in &members {
            ensure!(self.0.gate.allows(&m.key), "{} isn't a contact", m.name);
        }
        let keys: Vec<PublicKey> = members.iter().map(|m| m.key).collect();
        self.change_group(id, |g| {
            for m in members {
                if !g.is_member(&m.key) {
                    g.removed.retain(|k| *k != m.key);
                    g.members.push(m);
                }
            }
        })?;
        self.post(id, Body::Group(GroupEvent::Added { members: keys }))?;
        Ok(())
    }

    pub fn remove_member(&self, id: ConversationId, member: PublicKey) -> Result<()> {
        ensure!(member != self.me(), "use Leave group");
        self.change_group(id, |g| remove(g, member))?;
        self.post(id, Body::Group(GroupEvent::Removed { member }))?;
        Ok(())
    }

    /// Leaves a group. The owner takes this device out when it hears of it; an owner who
    /// leaves takes itself out, and the group can't be changed after that.
    pub fn leave_group(&self, id: ConversationId) -> Result<()> {
        let me = self.me();
        let owner = {
            let st = self.lock();
            let c = st.conversations.get(&id).context("no such group")?;
            c.group().context("not a group")?.owner
        };
        self.post(id, Body::Group(GroupEvent::Left))?;
        if owner == me {
            self.change_group(id, |g| remove(g, me))?;
        }
        if let Some(c) = self.lock().conversations.get_mut(&id) {
            c.set_left(true)?;
        }
        self.repaint();
        Ok(())
    }

    fn send_groups_to_all(&self) {
        let st = self.lock();
        for (peer, p) in &st.peers {
            let items = groups_for(&st, peer);
            if !items.is_empty() {
                let _ = p.out.send(Wire::Groups { items });
            }
        }
    }

    // ----- what is shared with whom -----

    /// Whether `peer` should have this conversation's messages (per this device).
    fn shares(&self, c: &Conversation, peer: &PublicKey) -> bool {
        match c.kind {
            Kind::Direct(p) => p == *peer,
            Kind::Group => c
                .group()
                .is_some_and(|g| g.is_member(peer) && g.is_member(&self.me())),
        }
    }

    /// Contacts with messages from here they don't have yet.
    fn waiting_for(&self, st: &State) -> HashSet<PublicKey> {
        let mut out = HashSet::new();
        for c in st.conversations.values() {
            let peers: Vec<PublicKey> = match c.kind {
                Kind::Direct(p) => vec![p],
                Kind::Group => match c.group() {
                    Some(g) if g.is_member(&self.me()) => g
                        .members
                        .iter()
                        .map(|m| m.key)
                        .filter(|k| *k != self.me())
                        .collect(),
                    _ => Vec::new(),
                },
            };
            for peer in peers {
                if out.contains(&peer) || !self.0.gate.allows(&peer) {
                    continue;
                }
                if !c.missing_for(&c.peer_vector(&peer, false)).is_empty() {
                    out.insert(peer);
                }
            }
        }
        out
    }

    async fn dial_loop(self) {
        loop {
            let dial: Vec<PublicKey> = {
                let mut st = self.lock();
                let waiting = self.waiting_for(&st);
                let dial: Vec<PublicKey> = waiting
                    .into_iter()
                    .filter(|d| !st.peers.contains_key(d) && !st.dialing.contains(d))
                    .filter(|d| {
                        !st.offline.contains(d)
                            || st
                                .tried
                                .get(d)
                                .is_none_or(|t| t.elapsed() >= DIAL_OFFLINE_EVERY)
                    })
                    .collect();
                let now = Instant::now();
                for d in &dial {
                    st.tried.insert(*d, now);
                }
                st.dialing.extend(dial.iter().copied());
                dial
            };
            for peer in dial {
                let this = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = this.dial(peer).await {
                        debug!("chat: connecting to {}: {e:#}", peer.fmt_short());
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

    /// Runs one connection with a contact, whoever made it.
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
                // Both may have connected at once: both sides keep the one the device with
                // the smaller id made.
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
                },
            );
        }
        info!(
            "chat: connected to {} ({})",
            peer.fmt_short(),
            net::describe_path(&conn)
        );
        self.repaint();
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
        out: mpsc::UnboundedSender<Wire>,
        outgoing: &mut mpsc::UnboundedReceiver<Wire>,
    ) -> Result<()> {
        let (mut send, recv) = if dialed {
            conn.open_bi().await?
        } else {
            tokio::time::timeout(CONNECT_WITHIN, conn.accept_bi())
                .await
                .context("no stream")??
        };
        // Group descriptions first, so the hello's groups are known on the other side.
        let first = {
            let st = self.lock();
            let groups = groups_for(&st, &peer);
            let hello = self.hello_for(&st, &peer);
            (groups, hello)
        };
        if !first.0.is_empty() {
            let _ = out.send(Wire::Groups { items: first.0 });
        }
        let _ = out.send(first.1);
        if dialed {
            // A stream only shows up on the other side once something is written on it.
            if let Ok(m) = outgoing.try_recv() {
                net::write_frame(&mut send, &m).await?;
            }
        }
        let mut incoming = read_wire(recv);
        let mut link = Link::default();
        let mut changes = self.0.changed.subscribe();
        let mut check = tokio::time::interval(Duration::from_secs(15));
        let mut active = Instant::now();
        loop {
            tokio::select! {
                m = incoming.recv() => {
                    let Some(m) = m else { break };
                    if !matches!(m, Wire::Typing { .. }) {
                        active = Instant::now();
                    }
                    self.handle(peer, m, &out, &mut link)?;
                }
                m = outgoing.recv() => {
                    let Some(m) = m else { break };
                    net::write_frame(&mut send, &m).await?;
                }
                r = changes.changed() => {
                    if r.is_err() { break }
                    self.push(peer, &out, &mut link);
                }
                _ = check.tick() => {
                    if !self.0.gate.allows(&peer) {
                        conn.close(CLOSE_NOT_A_CONTACT.into(), b"not a contact");
                        break;
                    }
                    let waiting = self.waiting_for(&self.lock()).contains(&peer);
                    if dialed && !waiting && active.elapsed() > IDLE_CLOSE {
                        conn.close(CLOSE_IDLE.into(), b"idle");
                        break;
                    }
                    // The path may have changed (relay to direct).
                    self.repaint();
                }
                _ = conn.closed() => break,
            }
        }
        Ok(())
    }

    /// The conversations this device shares with `peer`, with what it has of each.
    fn hello_for(&self, st: &State, peer: &PublicKey) -> Wire {
        let direct = ConversationId::direct(&self.me(), peer);
        let mut conversations = vec![(
            direct,
            st.conversations
                .get(&direct)
                .map(|c| c.vector())
                .unwrap_or_default(),
        )];
        for c in st.conversations.values() {
            if c.kind == Kind::Group && self.shares(c, peer) {
                conversations.push((c.id, c.vector()));
            }
        }
        Wire::Hello { conversations }
    }

    fn handle(
        &self,
        peer: PublicKey,
        m: Wire,
        out: &mpsc::UnboundedSender<Wire>,
        link: &mut Link,
    ) -> Result<()> {
        m.check()?;
        let me = self.me();
        match m {
            Wire::Groups { items } => {
                let mut changed = false;
                for signed in items.into_iter().take(MAX_GROUPS) {
                    match self.take_group(peer, signed) {
                        Ok(c) => changed |= c,
                        Err(e) => debug!("chat: group from {}: {e:#}", peer.fmt_short()),
                    }
                }
                if changed {
                    // Others connected may not know it yet.
                    self.send_groups_to_all();
                    self.bump();
                    self.repaint();
                }
            }
            Wire::Hello { conversations } => {
                let direct = ConversationId::direct(&me, &peer);
                for (id, theirs) in conversations {
                    let theirs: HashMap<PublicKey, u64> = theirs.into_iter().collect();
                    {
                        let mut st = self.lock();
                        let shared = id == direct
                            || st
                                .conversations
                                .get(&id)
                                .is_some_and(|c| self.shares(c, &peer));
                        if !shared {
                            continue;
                        }
                        if let Some(c) = st.conversations.get_mut(&id) {
                            let v: Vector = theirs.iter().map(|(a, n)| (*a, *n)).collect();
                            c.peer_has(peer, &v, false)?;
                        }
                    }
                    link.sent.insert(id, theirs);
                }
                link.hello = true;
                self.push(peer, out, link);
                self.repaint();
            }
            Wire::Messages {
                conversation,
                items,
            } => self.take_messages(peer, conversation, items, out, link)?,
            Wire::Ack { conversation, have } => {
                if let Some(c) = self.lock().conversations.get_mut(&conversation)
                    && self.shares(c, &peer)
                {
                    c.peer_has(peer, &have, false)?;
                }
                self.repaint();
            }
            Wire::Read { conversation, read } => {
                if let Some(c) = self.lock().conversations.get_mut(&conversation)
                    && self.shares(c, &peer)
                {
                    c.peer_has(peer, &read, true)?;
                }
                self.repaint();
            }
            Wire::Typing { conversation } => {
                let mut st = self.lock();
                if st
                    .conversations
                    .get(&conversation)
                    .is_some_and(|c| self.shares(c, &peer))
                {
                    st.typing.insert((conversation, peer), Instant::now());
                    drop(st);
                    self.repaint();
                }
            }
        }
        Ok(())
    }

    /// A group description from a contact. True if it changed anything here.
    fn take_group(&self, peer: PublicKey, signed: Signed<GroupInfo>) -> Result<bool> {
        let info = signed.open_group()?;
        let me = self.me();
        let mut st = self.lock();
        let known = st.conversations.contains_key(&info.conversation);
        let for_me = info.is_member(&me) || (known && info.removed.contains(&me));
        ensure!(for_me, "a group this device isn't in");
        // Whoever passes it on must be in it (or have been, per what this device knew).
        let sender_in = info.is_member(&peer)
            || st
                .conversations
                .get(&info.conversation)
                .and_then(|c| c.group())
                .is_some_and(|g| g.is_member(&peer));
        ensure!(sender_in, "passed on by someone outside the group");
        if !known {
            // Being added: only by someone who is a contact here.
            ensure!(
                self.0.gate.allows(&info.owner),
                "added by someone who isn't a contact"
            );
            let c = Conversation::new(&self.0.dir, info.conversation, Kind::Group)?;
            st.conversations.insert(info.conversation, c);
        }
        let c = st
            .conversations
            .get_mut(&info.conversation)
            .expect("just made");
        ensure!(c.kind == Kind::Group, "not a group");
        let newer = c.set_group(signed, &info)?;
        if newer {
            if !info.is_member(&me) {
                c.set_left(true)?;
            } else if c.left() && !known {
                c.set_left(false)?;
            }
        }
        Ok(newer)
    }

    fn take_messages(
        &self,
        peer: PublicKey,
        conversation: ConversationId,
        items: Vec<Signed<ChatMessage>>,
        out: &mpsc::UnboundedSender<Wire>,
        link: &mut Link,
    ) -> Result<()> {
        let me = self.me();
        let direct = ConversationId::direct(&me, &peer);
        let mut fresh = Vec::new();
        let mut files = Vec::new();
        let mut owner_removes = Vec::new();
        let have = {
            let mut guard = self.lock();
            let st = &mut *guard;
            if conversation == direct && !st.conversations.contains_key(&conversation) {
                let c = Conversation::new(&self.0.dir, conversation, Kind::Direct(peer))?;
                st.conversations.insert(conversation, c);
            }
            let Some(c) = st.conversations.get_mut(&conversation) else {
                bail!("a conversation this device isn't in");
            };
            ensure!(self.shares(c, &peer), "a conversation we don't share");
            let group = c.group();
            for signed in items {
                let msg = signed.open_message(|_| true)?;
                ensure!(
                    msg.conversation == conversation,
                    "a message for another conversation"
                );
                if !c.may_write(&msg.author) {
                    // In groups: someone not (or no longer) in it, per this device.
                    debug!("chat: dropping a message by a non-member");
                    continue;
                }
                let id = msg.id();
                let from_them = msg.author != me;
                let stored_body = msg.body().ok();
                if c.insert(signed, msg)? && from_them {
                    match &stored_body {
                        Some(Body::Attachment(a)) => {
                            let via = (!self.0.gate.allows(&id.author))
                                .then(|| group.as_ref().and_then(|g| self.relay_member(g)))
                                .flatten();
                            files.push(FileArrived {
                                conversation,
                                message: id,
                                attachment: a.clone(),
                                via,
                            });
                        }
                        Some(Body::Group(GroupEvent::Left))
                            if group.as_ref().is_some_and(|g| g.owner == me) =>
                        {
                            owner_removes.push(id.author);
                        }
                        _ => {}
                    }
                    let shown = !matches!(
                        stored_body,
                        Some(Body::Reaction { .. } | Body::Edit { .. } | Body::Delete { .. })
                    );
                    if shown && !c.muted() && !c.left() {
                        fresh.push(Incoming {
                            conversation,
                            from: id.author,
                            group: group.as_ref().map(|g| g.name.clone()),
                            from_name: group
                                .as_ref()
                                .and_then(|g| g.member_name(&id.author))
                                .map(str::to_owned),
                            text: preview(stored_body.as_ref()),
                        });
                    }
                    st.typing.remove(&(conversation, id.author));
                }
            }
            let have = c.vector();
            st.incoming.extend(fresh.iter().cloned());
            have
        };
        // What it has now is also what it doesn't need from here.
        let sent = link.sent.entry(conversation).or_default();
        for (a, n) in &have {
            let e = sent.entry(*a).or_insert(0);
            *e = (*e).max(*n);
        }
        let _ = out.send(Wire::Ack { conversation, have });
        if let Some(tx) = self.0.files.lock().expect("poisoned").as_ref() {
            for f in files {
                let _ = tx.send(f);
            }
        }
        for member in owner_removes {
            if let Err(e) = self.change_group(conversation, |g| remove(g, member)) {
                warn!("chat: taking out a member who left: {e:#}");
            }
        }
        // Passed on to the other members connected.
        self.bump();
        if !fresh.is_empty() {
            self.repaint();
        }
        Ok(())
    }

    /// A member who is a contact here, to fetch files through when their author isn't.
    fn relay_member(&self, g: &GroupInfo) -> Option<PublicKey> {
        let me = self.me();
        if g.owner != me && g.is_member(&g.owner) && self.0.gate.allows(&g.owner) {
            return Some(g.owner);
        }
        g.members
            .iter()
            .map(|m| m.key)
            .find(|k| *k != me && self.0.gate.allows(k))
    }

    /// Sends `peer` what it doesn't have yet, and this device's read markers if they moved.
    fn push(&self, peer: PublicKey, out: &mpsc::UnboundedSender<Wire>, link: &mut Link) {
        if !link.hello {
            return;
        }
        let read_receipts = self.settings().read_receipts;
        let st = self.lock();
        for c in st.conversations.values() {
            if !self.shares(c, &peer) {
                continue;
            }
            let id = c.id;
            let sent = link.sent.entry(id).or_default();
            let missing = c.missing_for(sent);
            for chunk in missing.chunks(MAX_BATCH) {
                for s in chunk {
                    if let Ok(m) = s.trusted() {
                        let e = sent.entry(m.author).or_insert(0);
                        *e = (*e).max(m.seq);
                    }
                }
                let _ = out.send(Wire::Messages {
                    conversation: id,
                    items: chunk.to_vec(),
                });
            }
            if !read_receipts {
                continue;
            }
            let read = c.my_read();
            if link.read.get(&id) != Some(&read) && !read.is_empty() {
                link.read.insert(id, read.clone());
                let _ = out.send(Wire::Read {
                    conversation: id,
                    read,
                });
            }
        }
    }
}

fn remove(g: &mut GroupInfo, member: PublicKey) {
    if g.is_member(&member) {
        g.members.retain(|m| m.key != member);
        if !g.removed.contains(&member) {
            g.removed.push(member);
        }
    }
}

/// The group descriptions `peer` should get: groups it's in, or was removed from.
fn groups_for(st: &State, peer: &PublicKey) -> Vec<Signed<GroupInfo>> {
    st.conversations
        .values()
        .filter_map(|c| {
            let g = c.group()?;
            (g.is_member(peer) || g.removed.contains(peer))
                .then(|| c.group_signed().cloned())
                .flatten()
        })
        .take(MAX_GROUPS)
        .collect()
}

/// What one connection has passed on so far.
#[derive(Default)]
struct Link {
    /// The peer's hello has arrived (before it, what it has is unknown).
    hello: bool,
    /// Per conversation and author, what the peer has or was sent.
    sent: HashMap<ConversationId, HashMap<PublicKey, u64>>,
    /// The read marker last sent.
    read: HashMap<ConversationId, Vector>,
}

/// Reads messages on their own task: reading one isn't safe to cancel halfway.
fn read_wire(mut recv: RecvStream) -> mpsc::Receiver<Wire> {
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        loop {
            match net::read_frame::<Wire>(&mut recv, MAX_WIRE).await {
                Ok(m) => {
                    if tx.send(m).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    debug!("chat: connection ended: {e:#}");
                    break;
                }
            }
        }
    });
    rx
}

impl ProtocolHandler for Chats {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.serve(connection, false).await.map_err(|e| {
            debug!("chat: {e:#}");
            AcceptError::from_err(std::io::Error::other(e))
        })
    }
}

#[cfg(test)]
mod tests;
