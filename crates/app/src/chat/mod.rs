//! Chat between mutual contacts, device to device.
//!
//! Each device keeps the conversations it's in ([`store`]). When two contacts connect, each
//! says what it has of the conversations they share ([`Wire::Hello`]); each then sends the
//! other what it's missing, and new messages as they're written. An [`Wire::Ack`] after storing
//! is the "delivered" tick, a [`Wire::Read`] the "read" one. A message waits on its author's
//! device until the recipient can be reached: the author's app keeps trying while it runs.

pub mod store;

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
    chat::{Body, ChatMessage, ConversationId, MAX_BATCH, MAX_WIRE, MessageRef, Vector, Wire},
    sync::Signed,
};
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, info, warn};

pub use swarmshare_proto::chat::ALPN;

use self::store::{Conversation, Kind};
use crate::{coordinator::Gate, net, send::CLOSE_NOT_A_CONTACT, sync::AddrOf};

/// How often contacts with undelivered messages are tried again.
const DIAL_EVERY: Duration = Duration::from_secs(30);
const CONNECT_WITHIN: Duration = Duration::from_secs(15);
/// A connection this device made closes when nothing has happened for this long and
/// nothing is waiting.
const IDLE_CLOSE: Duration = Duration::from_secs(120);
const CLOSE_DUPLICATE: u32 = 3;
const CLOSE_IDLE: u32 = 4;

/// A message from someone else, for notifications.
#[derive(Debug, Clone)]
pub struct Incoming {
    pub conversation: ConversationId,
    pub from: PublicKey,
    pub text: String,
}

/// How far one of this device's messages got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    /// Not on the recipient's device yet.
    Waiting,
    Delivered,
    Read,
}

#[derive(Debug, Clone)]
pub struct ConversationView {
    pub id: ConversationId,
    /// The contact, for a direct chat.
    pub peer: PublicKey,
    /// The newest message: preview, unix ms, written here.
    pub last: Option<(String, u64, bool)>,
    pub unread: usize,
}

#[derive(Debug, Clone)]
pub struct MessageView {
    pub id: MessageRef,
    pub mine: bool,
    pub sent_at: u64,
    /// None: a kind of message this version can't show.
    pub text: Option<String>,
    /// For this device's messages.
    pub tick: Tick,
}

struct Net {
    endpoint: Endpoint,
    addr_of: AddrOf,
}

struct Peer {
    conn: Connection,
    dialed: bool,
}

#[derive(Default)]
struct State {
    conversations: HashMap<ConversationId, Conversation>,
    peers: HashMap<PublicKey, Peer>,
    dialing: HashSet<PublicKey>,
    incoming: Vec<Incoming>,
}

struct Inner {
    key: SecretKey,
    dir: PathBuf,
    gate: Gate,
    repaint: Arc<dyn Fn() + Send + Sync>,
    state: Mutex<State>,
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

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn preview(m: &ChatMessage) -> String {
    match m.body() {
        Ok(Body::Text { text, .. }) => text.lines().next().unwrap_or_default().to_owned(),
        Err(_) => "This message needs a newer SwarmShare".to_owned(),
    }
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
            changed: watch::channel(0).0,
            dial_now: Notify::new(),
            net: OnceLock::new(),
        }))
    }

    /// Goes online: delivers what's waiting, and keeps doing so.
    pub fn start(&self, endpoint: Endpoint, addr_of: AddrOf) {
        let net = Net { endpoint, addr_of };
        if self.0.net.set(net).is_err() {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move { this.dial_loop().await });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.state.lock().expect("poisoned")
    }

    fn me(&self) -> PublicKey {
        self.0.key.public()
    }

    fn repaint(&self) {
        (self.0.repaint)();
    }

    fn bump(&self) {
        self.0.changed.send_modify(|v| *v += 1);
    }

    /// Something changed for the better (a contact came online): try delivering now.
    pub fn poke(&self) {
        self.0.dial_now.notify_one();
    }

    // ----- what the window asks for -----

    /// Conversations, the most recent first.
    pub fn conversations(&self) -> Vec<ConversationView> {
        let me = self.me();
        let st = self.lock();
        let mut out: Vec<ConversationView> = st
            .conversations
            .values()
            .filter(|c| !c.hidden())
            .map(|c| {
                let Kind::Direct(peer) = c.kind;
                let newest = c.messages.iter().max_by_key(|s| s.msg.sent_at);
                ConversationView {
                    id: c.id,
                    peer,
                    last: newest.map(|s| (preview(&s.msg), s.msg.sent_at, s.msg.author == me)),
                    unread: c.unread(&me),
                }
            })
            .collect();
        out.sort_by_key(|c| std::cmp::Reverse(c.last.as_ref().map_or(0, |l| l.1)));
        out
    }

    /// A conversation's messages, oldest first.
    pub fn messages(&self, id: ConversationId) -> Vec<MessageView> {
        let me = self.me();
        let st = self.lock();
        let Some(c) = st.conversations.get(&id) else {
            return Vec::new();
        };
        let Kind::Direct(peer) = c.kind;
        let (have, read) = (c.peer_vector(&peer, false), c.peer_vector(&peer, true));
        let mut out: Vec<MessageView> = c
            .messages
            .iter()
            .map(|s| {
                let m = &s.msg;
                let got =
                    |v: &HashMap<PublicKey, u64>| v.get(&m.author).is_some_and(|n| *n >= m.seq);
                let tick = if got(&read) {
                    Tick::Read
                } else if got(&have) {
                    Tick::Delivered
                } else {
                    Tick::Waiting
                };
                MessageView {
                    id: m.id(),
                    mine: m.author == me,
                    sent_at: m.sent_at,
                    text: match m.body() {
                        Ok(Body::Text { text, .. }) => Some(text),
                        Err(_) => None,
                    },
                    tick,
                }
            })
            .collect();
        out.sort_by_key(|m| (m.sent_at, *m.id.author.as_bytes(), m.id.seq));
        out
    }

    /// Unread messages in all conversations.
    pub fn unread(&self) -> usize {
        let me = self.me();
        self.lock()
            .conversations
            .values()
            .map(|c| c.unread(&me))
            .sum()
    }

    /// Messages from others since the last call, for notifications.
    pub fn take_incoming(&self) -> Vec<Incoming> {
        std::mem::take(&mut self.lock().incoming)
    }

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

    /// Writes a message. It's delivered as soon as the recipient can be reached.
    pub fn send_text(&self, id: ConversationId, text: &str) -> Result<()> {
        let body = Body::Text {
            text: text.trim_end().to_owned(),
            reply_to: None,
        }
        .encode()?;
        let me = self.me();
        {
            let mut st = self.lock();
            let c = st
                .conversations
                .get_mut(&id)
                .context("no such conversation")?;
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
            let signed = Signed::sign(&msg, &self.0.key)?;
            c.insert(signed, msg)?;
        }
        self.bump();
        self.0.dial_now.notify_one();
        self.repaint();
        Ok(())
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

    /// Deletes a conversation's messages from this device (the contact keeps their copy).
    pub fn delete(&self, id: ConversationId) -> Result<()> {
        if let Some(c) = self.lock().conversations.get_mut(&id) {
            c.clear()?;
        }
        self.repaint();
        Ok(())
    }

    // ----- connections -----

    /// Contacts with messages from here they don't have yet.
    fn waiting_for(&self, st: &State) -> HashSet<PublicKey> {
        let me = self.me();
        st.conversations
            .values()
            .filter_map(|c| {
                let Kind::Direct(peer) = c.kind;
                let have = c.peer_vector(&peer, false);
                let waiting = c
                    .messages
                    .iter()
                    .any(|s| s.msg.author == me && s.msg.seq > have.get(&me).copied().unwrap_or(0));
                waiting.then_some(peer)
            })
            .filter(|p| self.0.gate.allows(p))
            .collect()
    }

    async fn dial_loop(self) {
        loop {
            let dial: Vec<PublicKey> = {
                let mut st = self.lock();
                let waiting = self.waiting_for(&st);
                let dial: Vec<PublicKey> = waiting
                    .into_iter()
                    .filter(|d| !st.peers.contains_key(d) && !st.dialing.contains(d))
                    .collect();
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
        if dialed {
            // A stream only shows up on the other side once something is written on it.
            net::write_frame(&mut send, &self.hello_for(&peer)).await?;
        } else {
            let _ = out.send(self.hello_for(&peer));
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
                    active = Instant::now();
                    self.handle(peer, m, &out, &mut link)?;
                }
                m = outgoing.recv() => {
                    let Some(m) = m else { break };
                    active = Instant::now();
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
                }
                _ = conn.closed() => break,
            }
        }
        Ok(())
    }

    /// The one conversation two contacts share in this version: their direct chat.
    fn shared_with(&self, peer: &PublicKey) -> ConversationId {
        ConversationId::direct(&self.me(), peer)
    }

    fn hello_for(&self, peer: &PublicKey) -> Wire {
        let id = self.shared_with(peer);
        let st = self.lock();
        let conversations = st
            .conversations
            .get(&id)
            .map(|c| vec![(id, c.vector())])
            .unwrap_or_else(|| vec![(id, Vec::new())]);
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
        let direct = self.shared_with(&peer);
        match m {
            Wire::Hello { conversations } => {
                for (id, theirs) in conversations {
                    if id != direct {
                        continue;
                    }
                    let theirs: HashMap<PublicKey, u64> = theirs.into_iter().collect();
                    {
                        let mut st = self.lock();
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
            } => {
                ensure!(conversation == direct, "not a conversation we share");
                let may_write = |a: &PublicKey| *a == me || *a == peer;
                let mut fresh = Vec::new();
                let have = {
                    let mut st = self.lock();
                    let c = match st.conversations.entry(conversation) {
                        Entry::Occupied(e) => e.into_mut(),
                        Entry::Vacant(e) => e.insert(Conversation::new(
                            &self.0.dir,
                            conversation,
                            Kind::Direct(peer),
                        )?),
                    };
                    for signed in items {
                        let msg = match signed.open_message(may_write) {
                            Ok(m) if m.conversation == conversation => m,
                            Ok(_) => bail!("a message for another conversation"),
                            Err(e) => bail!("refused a message: {e:#}"),
                        };
                        let from_them = msg.author != me;
                        let text = preview(&msg);
                        if c.insert(signed, msg)? && from_them {
                            fresh.push(Incoming {
                                conversation,
                                from: peer,
                                text,
                            });
                        }
                    }
                    let have = c.vector();
                    if !fresh.is_empty() {
                        st.incoming.extend(fresh.iter().cloned());
                    }
                    have
                };
                // What it has now is also what it doesn't need from here.
                let sent = link.sent.entry(conversation).or_default();
                for (a, n) in &have {
                    let e = sent.entry(*a).or_insert(0);
                    *e = (*e).max(*n);
                }
                let _ = out.send(Wire::Ack { conversation, have });
                if !fresh.is_empty() {
                    self.repaint();
                }
            }
            Wire::Ack { conversation, have } => {
                if conversation == direct
                    && let Some(c) = self.lock().conversations.get_mut(&conversation)
                {
                    c.peer_has(peer, &have, false)?;
                }
                self.repaint();
            }
            Wire::Read { conversation, read } => {
                if conversation == direct
                    && let Some(c) = self.lock().conversations.get_mut(&conversation)
                {
                    c.peer_has(peer, &read, true)?;
                }
                self.repaint();
            }
        }
        Ok(())
    }

    /// Sends `peer` what it doesn't have yet, and this device's read marker if it moved.
    fn push(&self, peer: PublicKey, out: &mpsc::UnboundedSender<Wire>, link: &mut Link) {
        if !link.hello {
            return;
        }
        let id = self.shared_with(&peer);
        let st = self.lock();
        let Some(c) = st.conversations.get(&id) else {
            return;
        };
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
