//! Chat history on this device: per conversation, an append-only log of the signed messages
//! (`chat/<id>.log`) and a small file with receipts and read markers (`chat/<id>.meta`).
//!
//! Messages are checked before they get here, so the log is read back without checking
//! signatures again. A frame cut off by a crash is dropped when the log is loaded.

use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use iroh::PublicKey;
use serde::{Deserialize, Serialize};
use swarmshare_proto::{
    chat::{ChatMessage, ConversationId, MAX_BODY, MessageRef, Vector},
    sync::Signed,
};
use tracing::warn;

use crate::coordinator::write_atomic;

/// Longest frame in a log: a message with the largest body, plus its signature and fields.
const MAX_LOG_FRAME: usize = MAX_BODY + 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    /// The conversation with one contact.
    Direct(PublicKey),
}

/// A message as this device keeps it.
#[derive(Debug, Clone)]
pub struct Stored {
    pub signed: Signed<ChatMessage>,
    pub msg: ChatMessage,
}

/// Receipts and read markers: per device, per author, the highest message number.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Meta {
    /// What each other member has (from their acks): "delivered".
    have: HashMap<PublicKey, HashMap<PublicKey, u64>>,
    /// What each other member has read.
    read: HashMap<PublicKey, HashMap<PublicKey, u64>>,
    /// What this device's user has read.
    my_read: HashMap<PublicKey, u64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct MetaFile {
    kind: Kind,
    meta: Meta,
}

pub struct Conversation {
    pub id: ConversationId,
    pub kind: Kind,
    /// In the order they arrived here.
    pub messages: Vec<Stored>,
    /// Per author, the numbers held.
    seqs: HashMap<PublicKey, BTreeSet<u64>>,
    meta: Meta,
    dir: PathBuf,
}

/// Loads every conversation kept in `dir`.
pub fn load_all(dir: &Path) -> HashMap<ConversationId, Conversation> {
    let mut all = HashMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return all;
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().is_none_or(|x| x != "meta") {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<ConversationId>().ok());
        let Some(id) = id else { continue };
        match Conversation::load(dir, id) {
            Ok(c) => {
                all.insert(id, c);
            }
            Err(e) => warn!("chat {id}: {e:#}"),
        }
    }
    all
}

impl Conversation {
    pub fn new(dir: &Path, id: ConversationId, kind: Kind) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let c = Self {
            id,
            kind,
            messages: Vec::new(),
            seqs: HashMap::new(),
            meta: Meta::default(),
            dir: dir.to_owned(),
        };
        c.save_meta()?;
        Ok(c)
    }

    fn log_path(&self) -> PathBuf {
        self.dir.join(format!("{}.log", self.id))
    }

    fn meta_path(&self) -> PathBuf {
        self.dir.join(format!("{}.meta", self.id))
    }

    fn load(dir: &Path, id: ConversationId) -> Result<Self> {
        let file: MetaFile = postcard::from_bytes(
            &fs::read(dir.join(format!("{id}.meta"))).context("reading chat meta")?,
        )
        .context("chat meta is damaged")?;
        let mut c = Self {
            id,
            kind: file.kind,
            messages: Vec::new(),
            seqs: HashMap::new(),
            meta: file.meta,
            dir: dir.to_owned(),
        };
        let path = c.log_path();
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).context("reading chat log"),
        };
        let mut at = 0;
        while at + 4 <= bytes.len() {
            let len = u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes")) as usize;
            let Some(frame) = bytes
                .get(at + 4..at + 4 + len)
                .filter(|_| len <= MAX_LOG_FRAME)
            else {
                break;
            };
            let Ok(signed) = postcard::from_bytes::<Signed<ChatMessage>>(frame) else {
                break;
            };
            let Ok(msg) = signed.trusted() else { break };
            at += 4 + len;
            c.remember(Stored { signed, msg });
        }
        if at < bytes.len() {
            // Cut off by a crash: keep what's whole.
            warn!("chat {id}: dropping a damaged end of the log");
            let f = OpenOptions::new().write(true).open(&path)?;
            f.set_len(at as u64)?;
        }
        Ok(c)
    }

    fn save_meta(&self) -> Result<()> {
        let file = MetaFile {
            kind: self.kind,
            meta: self.meta.clone(),
        };
        write_atomic(&self.meta_path(), &postcard::to_stdvec(&file)?)
    }

    fn remember(&mut self, s: Stored) {
        self.seqs.entry(s.msg.author).or_default().insert(s.msg.seq);
        self.messages.push(s);
    }

    pub fn has(&self, id: &MessageRef) -> bool {
        self.seqs
            .get(&id.author)
            .is_some_and(|s| s.contains(&id.seq))
    }

    /// Stores a checked message; false if it was here already.
    pub fn insert(&mut self, signed: Signed<ChatMessage>, msg: ChatMessage) -> Result<bool> {
        if self.has(&msg.id()) {
            return Ok(false);
        }
        let bytes = postcard::to_stdvec(&signed)?;
        let mut frame = (bytes.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(&bytes);
        let mut f: File = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())
            .context("opening chat log")?;
        f.write_all(&frame)?;
        f.sync_data()?;
        self.remember(Stored { signed, msg });
        Ok(true)
    }

    /// The next number for a message by `author`.
    pub fn next_seq(&self, author: &PublicKey) -> u64 {
        self.seqs
            .get(author)
            .and_then(|s| s.last())
            .map_or(1, |n| n + 1)
    }

    /// Per author, the highest number held with none missing before it.
    pub fn vector(&self) -> Vector {
        let mut v: Vector = self
            .seqs
            .iter()
            .map(|(author, seqs)| {
                let mut n = 0;
                for s in seqs {
                    if *s != n + 1 {
                        break;
                    }
                    n = *s;
                }
                (*author, n)
            })
            .filter(|(_, n)| *n > 0)
            .collect();
        v.sort_by_key(|(a, _)| *a.as_bytes());
        v
    }

    /// The messages someone with `theirs` doesn't have yet, oldest first per author.
    pub fn missing_for(&self, theirs: &HashMap<PublicKey, u64>) -> Vec<Signed<ChatMessage>> {
        let mut out: Vec<&Stored> = self
            .messages
            .iter()
            .filter(|s| s.msg.seq > theirs.get(&s.msg.author).copied().unwrap_or(0))
            .collect();
        out.sort_by_key(|s| (*s.msg.author.as_bytes(), s.msg.seq));
        out.into_iter().map(|s| s.signed.clone()).collect()
    }

    /// Records what `peer` has (an ack) or has read; only ever moves forward.
    pub fn peer_has(&mut self, peer: PublicKey, v: &Vector, read: bool) -> Result<bool> {
        let map = if read {
            &mut self.meta.read
        } else {
            &mut self.meta.have
        };
        let entry = map.entry(peer).or_default();
        let mut changed = false;
        for (author, n) in v {
            let e = entry.entry(*author).or_insert(0);
            if *n > *e {
                *e = *n;
                changed = true;
            }
        }
        if changed {
            self.save_meta()?;
        }
        Ok(changed)
    }

    /// What `peer` is known to have, per author.
    pub fn peer_vector(&self, peer: &PublicKey, read: bool) -> HashMap<PublicKey, u64> {
        let map = if read {
            &self.meta.read
        } else {
            &self.meta.have
        };
        map.get(peer).cloned().unwrap_or_default()
    }

    /// Marks everything here as read by this device's user. True if that changed anything.
    pub fn mark_read(&mut self) -> Result<bool> {
        let mut changed = false;
        let newest: Vec<(PublicKey, u64)> = self
            .seqs
            .iter()
            .filter_map(|(a, s)| s.last().map(|n| (*a, *n)))
            .collect();
        for (author, n) in newest {
            let e = self.meta.my_read.entry(author).or_insert(0);
            if n > *e {
                *e = n;
                changed = true;
            }
        }
        if changed {
            self.save_meta()?;
        }
        Ok(changed)
    }

    pub fn my_read(&self) -> Vector {
        let mut v: Vector = self.meta.my_read.iter().map(|(a, n)| (*a, *n)).collect();
        v.sort_by_key(|(a, _)| *a.as_bytes());
        v
    }

    /// Messages from others not read yet.
    pub fn unread(&self, me: &PublicKey) -> usize {
        self.messages
            .iter()
            .filter(|s| {
                s.msg.author != *me
                    && s.msg.seq > self.meta.my_read.get(&s.msg.author).copied().unwrap_or(0)
            })
            .count()
    }

    /// Deletes this conversation from this device.
    pub fn delete(self) -> Result<()> {
        for p in [self.log_path(), self.meta_path()] {
            match fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("deleting {}", p.display())),
            }
        }
        Ok(())
    }
}

/// Reads a whole file, for tests and tools.
#[cfg(test)]
fn read_all(path: &Path) -> Vec<u8> {
    let mut b = Vec::new();
    File::open(path).unwrap().read_to_end(&mut b).unwrap();
    b
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;
    use swarmshare_proto::chat::Body;

    use super::*;

    fn signed(
        key: &SecretKey,
        id: ConversationId,
        seq: u64,
        text: &str,
    ) -> (Signed<ChatMessage>, ChatMessage) {
        let msg = ChatMessage {
            conversation: id,
            author: key.public(),
            seq,
            sent_at: 1_765_800_000_000 + seq,
            body: Body::Text {
                text: text.into(),
                reply_to: None,
            }
            .encode()
            .unwrap(),
        };
        (Signed::sign(&msg, key).unwrap(), msg)
    }

    #[test]
    fn history_survives_a_restart_and_a_torn_frame() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (SecretKey::generate(), SecretKey::generate());
        let id = ConversationId::direct(&a.public(), &b.public());
        let mut c = Conversation::new(dir.path(), id, Kind::Direct(b.public())).unwrap();
        for seq in 1..=3 {
            let (s, m) = signed(&a, id, seq, "hi");
            assert!(c.insert(s, m).unwrap());
        }
        let (s, m) = signed(&a, id, 2, "hi");
        assert!(!c.insert(s, m).unwrap(), "duplicates are ignored");
        let (s, m) = signed(&b, id, 1, "hello");
        c.insert(s, m).unwrap();
        c.peer_has(b.public(), &vec![(a.public(), 2)], false)
            .unwrap();

        // A crash in the middle of writing the next frame.
        let log = c.log_path();
        let whole = read_all(&log).len();
        OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(&[200, 0, 0, 0, 1, 2])
            .unwrap();

        let all = load_all(dir.path());
        let c = &all[&id];
        assert_eq!(c.messages.len(), 4);
        assert_eq!(c.kind, Kind::Direct(b.public()));
        assert_eq!(c.next_seq(&a.public()), 4);
        assert_eq!(c.peer_vector(&b.public(), false)[&a.public()], 2);
        assert_eq!(read_all(&log).len(), whole, "the torn end is cut off");
    }

    #[test]
    fn vectors_stop_at_the_first_gap() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (SecretKey::generate(), SecretKey::generate());
        let id = ConversationId::direct(&a.public(), &b.public());
        let mut c = Conversation::new(dir.path(), id, Kind::Direct(b.public())).unwrap();
        for seq in [1, 2, 4] {
            let (s, m) = signed(&a, id, seq, "x");
            c.insert(s, m).unwrap();
        }
        assert_eq!(c.vector(), vec![(a.public(), 2)]);
        // Someone with 1 gets 2 and 4; someone with nothing gets all three.
        let theirs = HashMap::from([(a.public(), 1)]);
        assert_eq!(c.missing_for(&theirs).len(), 2);
        assert_eq!(c.missing_for(&HashMap::new()).len(), 3);
        // Unread: messages by others than me.
        assert_eq!(c.unread(&b.public()), 3);
        assert_eq!(c.unread(&a.public()), 0);
        c.mark_read().unwrap();
        assert_eq!(c.unread(&b.public()), 0);
    }
}
