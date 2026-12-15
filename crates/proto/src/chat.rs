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

/// Longest text, in bytes.
pub const MAX_TEXT: usize = 32 * 1024;
/// Longest encoded body (text plus a little room for the rest).
pub const MAX_BODY: usize = MAX_TEXT + 1024;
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

/// What a message says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Body {
    Text {
        text: String,
        reply_to: Option<MessageRef>,
    },
}

/// Points at a message: its author and number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MessageRef {
    pub author: PublicKey,
    pub seq: u64,
}

impl Body {
    pub fn validate(&self) -> Result<()> {
        match self {
            Body::Text { text, .. } => {
                ensure!(!text.trim().is_empty(), "empty message");
                ensure!(text.len() <= MAX_TEXT, "message too long");
            }
        }
        Ok(())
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
