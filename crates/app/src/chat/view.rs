//! What the window shows: conversations and messages, with edits, deletions, reactions and
//! replies applied.

use std::collections::HashMap;

use iroh::PublicKey;
use swarmshare_proto::chat::{Attachment, Body, ConversationId, GroupEvent, GroupInfo, MessageRef};

use super::{Chats, TYPING_SHOWS, preview, store::Kind};

/// How far one of this device's messages got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    /// Not on any other member's device yet.
    Waiting,
    Delivered,
    /// Read by the contact (in a group: by every member who is a contact here).
    Read,
}

#[derive(Debug, Clone)]
pub struct ConversationView {
    pub id: ConversationId,
    /// The contact, for a direct chat.
    pub peer: Option<PublicKey>,
    /// For a group.
    pub group: Option<GroupInfo>,
    /// The newest message: preview, unix ms, written here.
    pub last: Option<(String, u64, bool)>,
    pub unread: usize,
    /// Left the group or was removed: read only.
    pub left: bool,
    pub muted: bool,
    pub pinned: bool,
    pub archived: bool,
    /// Who's typing right now.
    pub typing: Vec<PublicKey>,
}

#[derive(Debug, Clone)]
pub enum Content {
    Text(String),
    File(Attachment),
    /// A change to the group, shown as a line in the middle.
    Event(GroupEvent),
    Deleted,
    /// A kind of message this version can't show.
    Unknown,
}

#[derive(Debug, Clone)]
pub struct Reaction {
    pub emoji: String,
    pub count: usize,
    pub mine: bool,
    pub by: Vec<PublicKey>,
}

#[derive(Debug, Clone)]
pub struct MessageView {
    pub id: MessageRef,
    pub author: PublicKey,
    pub mine: bool,
    pub sent_at: u64,
    pub content: Content,
    pub edited: bool,
    pub reactions: Vec<Reaction>,
    /// The message this one answers: its author and a line of it.
    pub reply: Option<(MessageRef, String)>,
    /// For this device's messages.
    pub tick: Tick,
}

impl Chats {
    /// Conversations: pinned first, then the most recent.
    pub fn conversations(&self) -> Vec<ConversationView> {
        let me = self.me();
        let mut st = self.lock();
        st.typing.retain(|_, at| at.elapsed() < TYPING_SHOWS);
        let mut out: Vec<ConversationView> = st
            .conversations
            .values()
            .filter(|c| !c.hidden())
            .map(|c| {
                let newest = c
                    .messages
                    .iter()
                    .filter(|s| s.shown())
                    .max_by_key(|s| s.msg.sent_at);
                let typing = st
                    .typing
                    .keys()
                    .filter(|(id, _)| *id == c.id)
                    .map(|(_, k)| *k)
                    .collect();
                ConversationView {
                    id: c.id,
                    peer: match c.kind {
                        Kind::Direct(p) => Some(p),
                        Kind::Group => None,
                    },
                    group: c.group(),
                    last: newest.map(|s| {
                        let deleted = c.messages.iter().any(|d| {
                            d.msg.author == s.msg.author
                                && matches!(&d.body, Some(Body::Delete { of }) if *of == s.msg.id())
                        });
                        let text = if deleted {
                            "This message was deleted".to_owned()
                        } else {
                            preview(s.body.as_ref())
                        };
                        (text, s.msg.sent_at, s.msg.author == me)
                    }),
                    unread: c.unread(&me),
                    left: c.left(),
                    muted: c.muted(),
                    pinned: c.pinned(),
                    archived: c.archived(),
                    typing,
                }
            })
            .collect();
        out.sort_by_key(|c| {
            (
                !c.pinned,
                std::cmp::Reverse(c.last.as_ref().map_or(0, |l| l.1)),
            )
        });
        out
    }

    /// Unread messages in chats that aren't muted.
    pub fn unread(&self) -> usize {
        let me = self.me();
        self.lock()
            .conversations
            .values()
            .filter(|c| !c.muted() && !c.hidden())
            .map(|c| c.unread(&me))
            .sum()
    }

    /// A conversation's messages, oldest first.
    pub fn messages(&self, id: ConversationId) -> Vec<MessageView> {
        let me = self.me();
        let read_receipts = self.settings().read_receipts;
        let st = self.lock();
        let Some(c) = st.conversations.get(&id) else {
            return Vec::new();
        };
        // Others who should get messages here, and whose receipts count.
        let others: Vec<PublicKey> = match c.kind {
            Kind::Direct(p) => vec![p],
            Kind::Group => c
                .group()
                .map(|g| {
                    g.members
                        .iter()
                        .map(|m| m.key)
                        .filter(|k| *k != me)
                        .collect()
                })
                .unwrap_or_default(),
        };
        let readers: Vec<PublicKey> = others
            .iter()
            .copied()
            .filter(|k| self.0.gate.allows(k))
            .collect();
        let have: Vec<HashMap<PublicKey, u64>> =
            others.iter().map(|k| c.peer_vector(k, false)).collect();
        let read: Vec<HashMap<PublicKey, u64>> =
            readers.iter().map(|k| c.peer_vector(k, true)).collect();

        // Edits, deletions and reactions, by the message they're about.
        let mut edits: HashMap<MessageRef, (u64, String)> = HashMap::new();
        let mut deleted: Vec<MessageRef> = Vec::new();
        // Per message, per reacting author: their newest reaction.
        let mut reactions: HashMap<MessageRef, HashMap<PublicKey, (u64, String)>> = HashMap::new();
        for s in &c.messages {
            let m = &s.msg;
            match &s.body {
                Some(Body::Edit { of, text }) if of.author == m.author => {
                    let e = edits.entry(*of).or_insert((0, String::new()));
                    if m.seq > e.0 {
                        *e = (m.seq, text.clone());
                    }
                }
                Some(Body::Delete { of }) if of.author == m.author => deleted.push(*of),
                Some(Body::Reaction { to, emoji }) => {
                    let e = reactions
                        .entry(*to)
                        .or_default()
                        .entry(m.author)
                        .or_insert((0, String::new()));
                    if m.seq > e.0 {
                        *e = (m.seq, emoji.clone());
                    }
                }
                _ => {}
            }
        }
        let line = |r: &MessageRef| -> String {
            if deleted.contains(r) {
                return "This message was deleted".to_owned();
            }
            if let Some((_, t)) = edits.get(r) {
                return t.lines().next().unwrap_or_default().to_owned();
            }
            c.messages.iter().find(|s| s.msg.id() == *r).map_or_else(
                || "A message not on this device".to_owned(),
                |s| preview(s.body.as_ref()),
            )
        };

        let mut out: Vec<MessageView> = c
            .messages
            .iter()
            .filter(|s| s.shown())
            .map(|s| {
                let m = &s.msg;
                let id = m.id();
                let got =
                    |v: &HashMap<PublicKey, u64>| v.get(&m.author).is_some_and(|n| *n >= m.seq);
                let tick = if read_receipts && !read.is_empty() && read.iter().all(got) {
                    Tick::Read
                } else if have.iter().any(got) {
                    Tick::Delivered
                } else {
                    Tick::Waiting
                };
                let is_deleted = deleted.contains(&id);
                let content = if is_deleted {
                    Content::Deleted
                } else {
                    match &s.body {
                        Some(Body::Text { text, .. }) => Content::Text(
                            edits.get(&id).map_or_else(|| text.clone(), |e| e.1.clone()),
                        ),
                        Some(Body::Attachment(a)) => {
                            let mut a = a.clone();
                            if let Some((_, t)) = edits.get(&id) {
                                a.caption = Some(t.clone());
                            }
                            Content::File(a)
                        }
                        Some(Body::Group(e)) => Content::Event(e.clone()),
                        _ => Content::Unknown,
                    }
                };
                let mut grouped: Vec<Reaction> = Vec::new();
                if !is_deleted {
                    for (who, (_, emoji)) in reactions.get(&id).into_iter().flatten() {
                        if emoji.is_empty() {
                            continue;
                        }
                        match grouped.iter_mut().find(|r| r.emoji == *emoji) {
                            Some(r) => {
                                r.count += 1;
                                r.mine |= *who == me;
                                r.by.push(*who);
                            }
                            None => grouped.push(Reaction {
                                emoji: emoji.clone(),
                                count: 1,
                                mine: *who == me,
                                by: vec![*who],
                            }),
                        }
                    }
                }
                grouped.sort_by(|a, b| b.count.cmp(&a.count).then(a.emoji.cmp(&b.emoji)));
                MessageView {
                    id,
                    author: m.author,
                    mine: m.author == me,
                    sent_at: m.sent_at,
                    edited: !is_deleted && edits.contains_key(&id),
                    reactions: grouped,
                    reply: s
                        .body
                        .as_ref()
                        .and_then(Body::reply_to)
                        .filter(|_| !is_deleted)
                        .map(|r| (r, line(&r))),
                    content,
                    tick,
                }
            })
            .collect();
        out.sort_by_key(|m| (m.sent_at, *m.id.author.as_bytes(), m.id.seq));
        out
    }

    /// A file posted in a conversation, to fetch it on request.
    pub fn attachment(
        &self,
        id: ConversationId,
        msg: MessageRef,
    ) -> Option<(Attachment, Option<PublicKey>)> {
        let st = self.lock();
        let c = st.conversations.get(&id)?;
        let s = c.messages.iter().find(|s| s.msg.id() == msg)?;
        let Some(Body::Attachment(a)) = &s.body else {
            return None;
        };
        let via = (!self.0.gate.allows(&msg.author) && msg.author != self.me())
            .then(|| c.group().and_then(|g| self.relay_member(&g)))
            .flatten();
        Some((a.clone(), via))
    }
}
