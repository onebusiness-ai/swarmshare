//! Chat: wire types.
//!
//! Messages go device to device between mutual contacts; no server ever holds one. The author
//! signs each [`ChatMessage`], so a message can be passed on (in groups, by members) without
//! anyone being able to change it. `(author, seq)` identifies a message: `seq` counts up from
//! 1 per author and conversation, so what a device is missing is a small [`Vector`].
//!
//! The body is encoded on its own ([`Body`]): a device that meets a kind of body it doesn't
//! know yet still checks, stores and passes on the message, and shows that it needs a newer
//! version.

use std::{fmt, str::FromStr};

use anyhow::{Context, Result, bail, ensure};
use iroh_base::PublicKey;
use serde::{Deserialize, Serialize};

use crate::{
    MAX_FRAME,
    sync::{Domain, Signed},
};

/// ALPN for chat. Bump the suffix on breaking changes.
pub const ALPN: &[u8] = b"swarmshare/chat/0";

const MESSAGE_DOMAIN: &[u8] = b"swarmshare/chat/message/0\n";
const DIRECT_DOMAIN: &[u8] = b"swarmshare/chat/direct/0\n";
const GROUP_ID_DOMAIN: &[u8] = b"swarmshare/chat/group-id/0\n";
const GROUP_DOMAIN: &[u8] = b"swarmshare/chat/group/0\n";

/// Longest text, in bytes.
pub const MAX_TEXT: usize = 32 * 1024;
/// Largest thumbnail picture, in bytes.
pub const MAX_THUMBNAIL: usize = 48 * 1024;
/// Longest encoded body (text, or a thumbnail and a caption, plus room for the rest).
pub const MAX_BODY: usize = MAX_TEXT + MAX_THUMBNAIL + 4096;
/// Longest reaction (one emoji, possibly several code points).
pub const MAX_EMOJI: usize = 32;
/// Longest group name, in bytes.
pub const MAX_GROUP_NAME: usize = 100;
/// Members of a group.
pub const MAX_MEMBERS: usize = 256;
/// Longest ticket in an attachment.
pub const MAX_TICKET: usize = 2048;
/// Group descriptions in one [`Wire::Groups`].
pub const MAX_GROUPS: usize = 1000;
/// Messages per [`Wire::Messages`] frame.
pub const MAX_BATCH: usize = 500;
/// Conversations in one [`Wire::Hello`].
pub const MAX_CONVERSATIONS: usize = 10_000;
/// Authors in one [`Vector`].
pub const MAX_AUTHORS: usize = 300;
/// Bound for a [`Wire`] frame.
pub const MAX_WIRE: usize = MAX_FRAME;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ConversationId(pub [u8; 16]);

impl ConversationId {
    /// The one conversation between two devices: both work out the same id on their own.
    pub fn direct(a: &PublicKey, b: &PublicKey) -> Self {
        let (lo, hi) = if a.as_bytes() <= b.as_bytes() {
            (a, b)
        } else {
            (b, a)
        };
        let hash = blake3::hash(&[DIRECT_DOMAIN, lo.as_bytes(), hi.as_bytes()].concat());
        let mut id = [0; 16];
        id.copy_from_slice(&hash.as_bytes()[..16]);
        Self(id)
    }

    /// A group's id: made from its owner and a random number, so only the owner can describe
    /// it (see [`GroupInfo`]).
    pub fn group(owner: &PublicKey, nonce: &[u8; 16]) -> Self {
        let hash = blake3::hash(&[GROUP_ID_DOMAIN, owner.as_bytes(), nonce].concat());
        let mut id = [0; 16];
        id.copy_from_slice(&hash.as_bytes()[..16]);
        Self(id)
    }
}

impl fmt::Display for ConversationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&data_encoding::HEXLOWER.encode(&self.0))
    }
}

impl fmt::Debug for ConversationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ConversationId({self})")
    }
}

impl FromStr for ConversationId {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let bytes = data_encoding::HEXLOWER_PERMISSIVE
            .decode(s.as_bytes())
            .context("conversation id is not hex")?;
        Ok(Self(bytes.try_into().ok().context("wrong length")?))
    }
}

/// One message, as its author signed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub conversation: ConversationId,
    pub author: PublicKey,
    /// 1, 2, 3… per author and conversation.
    pub seq: u64,
    /// Unix milliseconds, by the author's clock.
    pub sent_at: u64,
    /// A [`Body`], encoded on its own (see the module docs).
    pub body: Vec<u8>,
}

impl Domain for ChatMessage {
    const DOMAIN: &'static [u8] = MESSAGE_DOMAIN;
}

/// What a message says. New kinds go at the end: older apps keep and pass on what they can't
/// read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Body {
    Text {
        text: String,
        reply_to: Option<MessageRef>,
    },
    /// A file or folder, fetched device to device with the ticket.
    Attachment(Attachment),
    /// An emoji on a message; an empty one takes the author's reaction back.
    Reaction { to: MessageRef, emoji: String },
    /// New text for one of the author's own messages.
    Edit { of: MessageRef, text: String },
    /// Deletes one of the author's own messages for everyone.
    Delete { of: MessageRef },
    /// A change to a group, shown as a line in the chat. Who's in the group comes from the
    /// owner's [`GroupInfo`], never from these.
    Group(GroupEvent),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub name: String,
    pub size: u64,
    /// For a folder: how many files it has.
    pub files: Option<u32>,
    /// A [`crate::Ticket`] to fetch it from the author (or, in groups, from other members).
    pub ticket: String,
    /// A small JPEG for pictures.
    pub thumbnail: Option<Thumbnail>,
    pub caption: Option<String>,
    pub reply_to: Option<MessageRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thumbnail {
    pub width: u16,
    pub height: u16,
    pub jpeg: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroupEvent {
    Created {
        name: String,
    },
    Renamed {
        name: String,
    },
    Added {
        members: Vec<PublicKey>,
    },
    Removed {
        member: PublicKey,
    },
    /// The author left.
    Left,
}

/// Points at a message: its author and number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MessageRef {
    pub author: PublicKey,
    pub seq: u64,
}

impl Body {
    pub fn validate(&self) -> Result<()> {
        let text_ok = |text: &str| -> Result<()> {
            ensure!(!text.trim().is_empty(), "empty message");
            ensure!(text.len() <= MAX_TEXT, "message too long");
            Ok(())
        };
        match self {
            Body::Text { text, .. } | Body::Edit { text, .. } => text_ok(text)?,
            Body::Attachment(a) => {
                crate::validate_file_name(&a.name)?;
                ensure!(a.ticket.len() <= MAX_TICKET, "ticket too long");
                a.ticket.parse::<crate::Ticket>()?;
                if let Some(t) = &a.thumbnail {
                    ensure!(t.jpeg.len() <= MAX_THUMBNAIL, "thumbnail too large");
                    ensure!(
                        (1..=1024).contains(&t.width) && (1..=1024).contains(&t.height),
                        "odd thumbnail size"
                    );
                }
                if let Some(c) = &a.caption {
                    ensure!(c.len() <= MAX_TEXT, "caption too long");
                }
            }
            Body::Reaction { emoji, .. } => {
                ensure!(emoji.len() <= MAX_EMOJI, "reaction too long");
                ensure!(!emoji.chars().any(char::is_control), "odd reaction");
            }
            Body::Delete { .. } => {}
            Body::Group(e) => match e {
                GroupEvent::Created { name } | GroupEvent::Renamed { name } => {
                    validate_group_name(name)?
                }
                GroupEvent::Added { members } => {
                    ensure!(members.len() <= MAX_MEMBERS, "too many members")
                }
                GroupEvent::Removed { .. } | GroupEvent::Left => {}
            },
        }
        Ok(())
    }

    /// The message this one answers, if any.
    pub fn reply_to(&self) -> Option<MessageRef> {
        match self {
            Body::Text { reply_to, .. } => *reply_to,
            Body::Attachment(a) => a.reply_to,
            _ => None,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        Ok(postcard::to_stdvec(self)?)
    }
}

impl ChatMessage {
    pub fn id(&self) -> MessageRef {
        MessageRef {
            author: self.author,
            seq: self.seq,
        }
    }

    /// The body, if this version knows its kind and it's valid.
    pub fn body(&self) -> Result<Body> {
        let body: Body = postcard::from_bytes(&self.body).context("unknown kind of message")?;
        body.validate()?;
        Ok(body)
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.seq >= 1, "message numbers start at 1");
        ensure!(self.body.len() <= MAX_BODY, "message too long");
        Ok(())
    }
}

impl Signed<ChatMessage> {
    /// Checks the signature, that the signer is the author, the limits, and that the author
    /// may write in this conversation. The body is checked when it's read ([`ChatMessage::body`]).
    pub fn open_message(&self, may_write: impl Fn(&PublicKey) -> bool) -> Result<ChatMessage> {
        let m = self.open()?;
        ensure!(self.signer() == m.author, "signed by someone else");
        m.validate()?;
        if !may_write(&m.author) {
            bail!("the author isn't in this conversation");
        }
        Ok(m)
    }
}

pub fn validate_group_name(name: &str) -> Result<()> {
    ensure!(!name.trim().is_empty(), "a group needs a name");
    ensure!(name.len() <= MAX_GROUP_NAME, "group name too long");
    ensure!(!name.chars().any(char::is_control), "odd group name");
    Ok(())
}

/// Who's in a group, as its owner says. Signed by the owner; a higher version replaces a
/// lower one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupInfo {
    pub conversation: ConversationId,
    /// With the owner, makes the conversation id (see [`ConversationId::group`]).
    pub nonce: [u8; 16],
    pub owner: PublicKey,
    pub version: u64,
    pub name: String,
    /// Each with the name its device shows to contacts (never a contact-book name).
    pub members: Vec<Member>,
    /// Former members, so they learn they were removed.
    pub removed: Vec<PublicKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub key: PublicKey,
    pub name: String,
}

impl Domain for GroupInfo {
    const DOMAIN: &'static [u8] = GROUP_DOMAIN;
}

impl GroupInfo {
    pub fn is_member(&self, key: &PublicKey) -> bool {
        self.members.iter().any(|m| m.key == *key)
    }

    pub fn member_name(&self, key: &PublicKey) -> Option<&str> {
        self.members
            .iter()
            .find(|m| m.key == *key)
            .map(|m| m.name.as_str())
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            ConversationId::group(&self.owner, &self.nonce) == self.conversation,
            "group id doesn't match its owner"
        );
        validate_group_name(&self.name)?;
        ensure!(self.members.len() <= MAX_MEMBERS, "too many members");
        ensure!(self.removed.len() <= MAX_MEMBERS, "too many former members");
        let mut seen = std::collections::HashSet::new();
        for m in &self.members {
            ensure!(seen.insert(m.key), "a member twice");
            ensure!(
                m.name.len() <= crate::api::MAX_DEVICE_NAME,
                "member name too long"
            );
            ensure!(!m.name.chars().any(char::is_control), "odd member name");
        }
        ensure!(
            !self.removed.iter().any(|k| seen.contains(k)),
            "removed and still a member"
        );
        Ok(())
    }
}

impl Signed<GroupInfo> {
    /// Checks the signature, that the owner signed it, and that it's well formed.
    pub fn open_group(&self) -> Result<GroupInfo> {
        let g = self.open()?;
        ensure!(self.signer() == g.owner, "not signed by the group's owner");
        g.validate()?;
        Ok(g)
    }
}

/// Per author, the highest message number held with none missing before it.
pub type Vector = Vec<(PublicKey, u64)>;

/// Sent on the one control stream each connection has, in both directions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Wire {
    /// First message: the conversations both are in, with what the sender has of each.
    Hello {
        conversations: Vec<(ConversationId, Vector)>,
    },
    /// Messages the receiver doesn't have yet (or new ones, as they're written).
    Messages {
        conversation: ConversationId,
        items: Vec<Signed<ChatMessage>>,
    },
    /// What the sender holds now, after storing what it got: the "delivered" tick.
    Ack {
        conversation: ConversationId,
        have: Vector,
    },
    /// The messages the sender has read, per author: the "read" tick.
    Read {
        conversation: ConversationId,
        read: Vector,
    },
    /// Group descriptions, sent before the hello and whenever one changes.
    Groups { items: Vec<Signed<GroupInfo>> },
    /// The sender is typing in this conversation (sent every few seconds while it lasts).
    Typing { conversation: ConversationId },
}

impl Wire {
    /// Bounds a received message's lists before anything looks at them.
    pub fn check(&self) -> Result<()> {
        let vector = |v: &Vector| -> Result<()> {
            ensure!(v.len() <= MAX_AUTHORS, "too many authors");
            Ok(())
        };
        match self {
            Wire::Hello { conversations } => {
                ensure!(
                    conversations.len() <= MAX_CONVERSATIONS,
                    "too many conversations"
                );
                for (_, v) in conversations {
                    vector(v)?;
                }
            }
            Wire::Messages { items, .. } => {
                ensure!(items.len() <= MAX_BATCH, "too many messages");
            }
            Wire::Ack { have: v, .. } | Wire::Read { read: v, .. } => vector(v)?,
            Wire::Groups { items } => ensure!(items.len() <= MAX_GROUPS, "too many groups"),
            Wire::Typing { .. } => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use iroh_base::SecretKey;

    use super::*;

    fn text(t: &str) -> Vec<u8> {
        Body::Text {
            text: t.into(),
            reply_to: None,
        }
        .encode()
        .unwrap()
    }

    fn message(key: &SecretKey, conversation: ConversationId, seq: u64) -> ChatMessage {
        ChatMessage {
            conversation,
            author: key.public(),
            seq,
            sent_at: 1_765_800_000_000,
            body: text("hello"),
        }
    }

    #[test]
    fn both_sides_find_the_same_direct_conversation() {
        let (a, b, c) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        assert_eq!(
            ConversationId::direct(&a, &b),
            ConversationId::direct(&b, &a)
        );
        assert_ne!(
            ConversationId::direct(&a, &b),
            ConversationId::direct(&a, &c)
        );
        let id = ConversationId::direct(&a, &b);
        assert_eq!(id.to_string().parse::<ConversationId>().unwrap(), id);
    }

    #[test]
    fn messages_are_checked() {
        let (a, b) = (SecretKey::generate(), SecretKey::generate());
        let id = ConversationId::direct(&a.public(), &b.public());
        let members = [a.public(), b.public()];
        let may = |k: &PublicKey| members.contains(k);

        let signed = Signed::sign(&message(&a, id, 1), &a).unwrap();
        let m = signed.open_message(may).unwrap();
        assert_eq!(
            m.body().unwrap(),
            Body::Text {
                text: "hello".into(),
                reply_to: None
            }
        );

        // Signed by someone else than the author it names.
        let forged = Signed::sign(&message(&a, id, 2), &b).unwrap();
        assert!(forged.open_message(may).is_err());
        // An outsider.
        let c = SecretKey::generate();
        let outsider = Signed::sign(&message(&c, id, 1), &c).unwrap();
        assert!(outsider.open_message(may).is_err());
        // Number 0, a body that's too long.
        assert!(
            Signed::sign(&message(&a, id, 0), &a)
                .unwrap()
                .open_message(may)
                .is_err()
        );
        let mut long = message(&a, id, 3);
        long.body = vec![0; MAX_BODY + 1];
        assert!(Signed::sign(&long, &a).unwrap().open_message(may).is_err());
        // Empty or oversized text is refused when made.
        assert!(
            Body::Text {
                text: " \n".into(),
                reply_to: None
            }
            .encode()
            .is_err()
        );
        assert!(
            Body::Text {
                text: "x".repeat(MAX_TEXT + 1),
                reply_to: None
            }
            .encode()
            .is_err()
        );
    }

    #[test]
    fn an_unknown_kind_of_body_still_travels() {
        let a = SecretKey::generate();
        let id = ConversationId::direct(&a.public(), &a.public());
        let mut m = message(&a, id, 1);
        m.body = vec![9, 1, 2, 3]; // a kind from a newer version
        let signed = Signed::sign(&m, &a).unwrap();
        let opened = signed.open_message(|_| true).unwrap();
        assert!(opened.body().is_err());
    }

    #[test]
    fn only_the_owner_describes_a_group() {
        let (owner, other) = (SecretKey::generate(), SecretKey::generate());
        let nonce = [7; 16];
        let info = GroupInfo {
            conversation: ConversationId::group(&owner.public(), &nonce),
            nonce,
            owner: owner.public(),
            version: 1,
            name: "Family".into(),
            members: vec![
                Member {
                    key: owner.public(),
                    name: "Ann".into(),
                },
                Member {
                    key: other.public(),
                    name: "Bo".into(),
                },
            ],
            removed: vec![],
        };
        let ok = Signed::sign(&info, &owner).unwrap().open_group().unwrap();
        assert!(ok.is_member(&other.public()));
        // Signed by a member who isn't the owner.
        assert!(Signed::sign(&info, &other).unwrap().open_group().is_err());
        // Someone claiming ownership of another's group.
        let mut stolen = info.clone();
        stolen.owner = other.public();
        assert!(Signed::sign(&stolen, &other).unwrap().open_group().is_err());
        // A member twice; removed but still there; no name.
        let mut twice = info.clone();
        twice.members.push(twice.members[0].clone());
        assert!(Signed::sign(&twice, &owner).unwrap().open_group().is_err());
        let mut both = info.clone();
        both.removed.push(other.public());
        assert!(Signed::sign(&both, &owner).unwrap().open_group().is_err());
        let mut unnamed = info;
        unnamed.name = " ".into();
        assert!(
            Signed::sign(&unnamed, &owner)
                .unwrap()
                .open_group()
                .is_err()
        );
    }

    #[test]
    fn other_kinds_of_body_are_checked() {
        let k = SecretKey::generate().public();
        let to = MessageRef { author: k, seq: 1 };
        let ok = |b: Body| b.encode().is_ok();
        assert!(ok(Body::Reaction {
            to,
            emoji: "👍".into()
        }));
        assert!(ok(Body::Reaction {
            to,
            emoji: String::new()
        }));
        assert!(!ok(Body::Reaction {
            to,
            emoji: "x".repeat(MAX_EMOJI + 1)
        }));
        assert!(!ok(Body::Edit {
            of: to,
            text: "".into()
        }));
        assert!(ok(Body::Delete { of: to }));
        let ticket = crate::Ticket {
            provider: iroh_base::EndpointAddr::new(k),
            share: crate::ShareId([1; 32]),
        }
        .to_string();
        let file = |name: &str, ticket: &str, jpeg: usize| {
            Body::Attachment(Attachment {
                name: name.into(),
                size: 10,
                files: None,
                ticket: ticket.into(),
                thumbnail: Some(Thumbnail {
                    width: 10,
                    height: 10,
                    jpeg: vec![0; jpeg],
                }),
                caption: None,
                reply_to: None,
            })
        };
        assert!(ok(file("photo.jpg", &ticket, 100)));
        assert!(!ok(file("../photo.jpg", &ticket, 100)));
        assert!(!ok(file("photo.jpg", "not a ticket", 100)));
        assert!(!ok(file("photo.jpg", &ticket, MAX_THUMBNAIL + 1)));
        // The largest allowed attachment fits in a message.
        let mut big = file("photo.jpg", &ticket, MAX_THUMBNAIL);
        if let Body::Attachment(a) = &mut big {
            a.caption = Some("x".repeat(MAX_TEXT));
        }
        assert!(big.encode().unwrap().len() <= MAX_BODY);
    }

    #[test]
    fn wire_lists_are_bounded() {
        let id = ConversationId([0; 16]);
        let k = SecretKey::generate().public();
        let ok = Wire::Ack {
            conversation: id,
            have: vec![(k, 1)],
        };
        assert!(ok.check().is_ok());
        let big = Wire::Read {
            conversation: id,
            read: vec![(k, 1); MAX_AUTHORS + 1],
        };
        assert!(big.check().is_err());
    }
}
