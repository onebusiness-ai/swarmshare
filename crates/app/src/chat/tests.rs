//! Chats between real endpoints on this machine.

use std::sync::Mutex;

use iroh::{EndpointAddr, protocol::Router};

use swarmshare_proto::chat::{GroupInfo, Member};

use super::*;
use crate::test_util::local_addr;

struct Device {
    chats: Chats,
    gate: Gate,
    id: PublicKey,
    router: Option<Router>,
    key: SecretKey,
    _data: tempfile::TempDir,
}

type Book = Arc<Mutex<HashMap<PublicKey, EndpointAddr>>>;

fn device() -> Device {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let data = tempfile::tempdir().unwrap();
    let key = SecretKey::generate();
    let gate = Gate::contacts([]);
    let chats = Chats::new(
        key.clone(),
        data.path().to_owned(),
        gate.clone(),
        Arc::new(|| {}),
    );
    Device {
        chats,
        gate,
        id: key.public(),
        router: None,
        key,
        _data: data,
    }
}

/// Brings a device online.
async fn online(d: &mut Device, book: &Book) {
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(d.key.clone())
        .bind()
        .await
        .unwrap();
    book.lock()
        .unwrap()
        .insert(endpoint.id(), local_addr(&endpoint));
    let router = Router::builder(endpoint.clone())
        .accept(ALPN, d.chats.clone())
        .spawn();
    let b = book.clone();
    d.chats.start(
        endpoint,
        Arc::new(move |p| {
            b.lock()
                .unwrap()
                .get(&p)
                .cloned()
                .unwrap_or(EndpointAddr::new(p))
        }),
    );
    d.router = Some(router);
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
            d.chats.poke();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn texts(d: &Device, id: ConversationId) -> Vec<String> {
    d.chats
        .messages(id)
        .into_iter()
        .filter_map(|m| match m.content {
            Content::Text(t) => Some(t),
            _ => None,
        })
        .collect()
}

fn ticks(d: &Device, id: ConversationId) -> Vec<Tick> {
    d.chats
        .messages(id)
        .into_iter()
        .filter(|m| m.mine)
        .map(|m| m.tick)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn two_contacts_chat_with_ticks() {
    let book = Book::default();
    let (mut a, mut b) = (device(), device());
    befriend(&a, &b);
    online(&mut a, &book).await;
    online(&mut b, &book).await;

    let id = a.chats.direct(b.id).unwrap();
    a.chats.send_text(id, "hi Bo", None).unwrap();
    a.chats.send_text(id, "how are you?", None).unwrap();
    until("delivered", &[&a, &b], || {
        texts(&b, id) == ["hi Bo", "how are you?"] && ticks(&a, id) == [Tick::Delivered; 2]
    })
    .await;
    assert_eq!(b.chats.unread(), 2);
    let incoming = b.chats.take_incoming();
    assert_eq!(incoming.len(), 2);
    assert_eq!(incoming[0].from, a.id);

    // Bo reads and answers.
    b.chats.mark_read(id);
    assert_eq!(b.chats.unread(), 0);
    b.chats.send_text(id, "fine, thanks", None).unwrap();
    until("read and answered", &[&a, &b], || {
        ticks(&a, id) == [Tick::Read; 2]
            && texts(&a, id) == ["hi Bo", "how are you?", "fine, thanks"]
    })
    .await;
    assert_eq!(a.chats.conversations()[0].unread, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn messages_wait_until_the_contact_comes_online() {
    let book = Book::default();
    let (mut a, mut b) = (device(), device());
    befriend(&a, &b);
    online(&mut a, &book).await;
    let id = a.chats.direct(b.id).unwrap();
    a.chats.send_text(id, "are you there?", None).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(ticks(&a, id), [Tick::Waiting]);

    online(&mut b, &book).await;
    until("delivered once online", &[&a, &b], || {
        texts(&b, id) == ["are you there?"] && ticks(&a, id) == [Tick::Delivered]
    })
    .await;

    // History survives a restart.
    let again = Chats::new(
        b.key.clone(),
        b._data.path().to_owned(),
        b.gate.clone(),
        Arc::new(|| {}),
    );
    assert_eq!(
        again
            .messages(id)
            .into_iter()
            .filter_map(|m| match m.content {
                Content::Text(t) => Some(t),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["are you there?"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn strangers_cant_chat() {
    let book = Book::default();
    let (mut a, mut c) = (device(), device());
    // Only `c` thinks they're contacts.
    let mut ids = HashSet::new();
    ids.insert(a.id);
    c.gate.replace(ids);
    online(&mut a, &book).await;
    online(&mut c, &book).await;
    let id = c.chats.direct(a.id).unwrap();
    c.chats.send_text(id, "let me in", None).unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    c.chats.poke();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(a.chats.conversations().is_empty());
    assert_eq!(ticks(&c, id), [Tick::Waiting]);
}

#[tokio::test(flavor = "multi_thread")]
async fn forged_and_foreign_messages_are_refused() {
    let (a, b) = (device(), device());
    let stranger = SecretKey::generate();
    let id = ConversationId::direct(&a.id, &b.id);
    let (out, _rx) = mpsc::unbounded_channel();
    let mut link = Link::default();
    let message = |author: &SecretKey, signer: &SecretKey, conversation| {
        let m = ChatMessage {
            conversation,
            author: author.public(),
            seq: 1,
            sent_at: now_ms(),
            body: Body::Text {
                text: "hi".into(),
                reply_to: None,
            }
            .encode()
            .unwrap(),
        };
        Signed::sign(&m, signer).unwrap()
    };
    // From b's connection: a message by a stranger in a and b's chat is dropped.
    a.chats
        .handle(
            b.id,
            Wire::Messages {
                conversation: id,
                items: vec![message(&stranger, &stranger, id)],
            },
            &out,
            &mut link,
        )
        .unwrap();
    assert!(a.chats.messages(id).is_empty());
    // b's message, signed by the stranger.
    let r = a.chats.handle(
        b.id,
        Wire::Messages {
            conversation: id,
            items: vec![message(&b.key, &stranger, id)],
        },
        &out,
        &mut link,
    );
    assert!(r.is_err());
    // b writing into another conversation.
    let other = ConversationId::direct(&a.id, &stranger.public());
    let r = a.chats.handle(
        b.id,
        Wire::Messages {
            conversation: other,
            items: vec![message(&b.key, &b.key, other)],
        },
        &out,
        &mut link,
    );
    assert!(r.is_err());
    assert!(a.chats.messages(id).is_empty());
    // The real thing is stored.
    a.chats
        .handle(
            b.id,
            Wire::Messages {
                conversation: id,
                items: vec![message(&b.key, &b.key, id)],
            },
            &out,
            &mut link,
        )
        .unwrap();
    assert_eq!(a.chats.messages(id).len(), 1);
}

fn member(d: &Device, name: &str) -> Member {
    Member {
        key: d.id,
        name: name.into(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn groups_reach_members_who_arent_each_others_contacts() {
    let book = Book::default();
    let (mut a, mut b, mut c) = (device(), device(), device());
    // Ann knows Bo and Cy; Bo and Cy don't know each other.
    befriend(&a, &b);
    befriend(&a, &c);
    for d in [&mut a, &mut b, &mut c] {
        online(d, &book).await;
    }
    a.chats.set_my_name("Ann");
    let id = a
        .chats
        .create_group("Trip", vec![member(&b, "Bo"), member(&c, "Cy")])
        .unwrap();
    until("everyone has the group", &[&a, &b, &c], || {
        [&b, &c].iter().all(|d| {
            d.chats
                .conversations()
                .iter()
                .any(|v| v.id == id && v.group.is_some())
        })
    })
    .await;
    let g = b.chats.conversations()[0].group.clone().unwrap();
    assert_eq!(g.name, "Trip");
    assert_eq!(g.member_name(&a.id), Some("Ann"));

    // Bo writes; Cy gets it through Ann.
    b.chats.send_text(id, "Who brings the tent?", None).unwrap();
    until("passed on", &[&a, &b, &c], || {
        texts(&c, id).contains(&"Who brings the tent?".to_owned())
    })
    .await;
    let incoming = c.chats.take_incoming();
    let m = incoming.iter().find(|m| m.from == b.id).unwrap();
    assert_eq!(m.group.as_deref(), Some("Trip"));
    assert_eq!(m.from_name.as_deref(), Some("Bo"));

    // Cy answers to it, reacts, then edits and deletes his own.
    let bo_msg = c
        .chats
        .messages(id)
        .into_iter()
        .find(|m| m.author == b.id)
        .unwrap()
        .id;
    c.chats.send_text(id, "I do", Some(bo_msg)).unwrap();
    c.chats.react(id, bo_msg, "👍").unwrap();
    let cy_msg = c
        .chats
        .messages(id)
        .into_iter()
        .find(|m| m.author == c.id && matches!(m.content, Content::Text(_)))
        .unwrap()
        .id;
    c.chats.edit(id, cy_msg, "I do, and the stove").unwrap();
    until(
        "Bo sees the answer, the reaction and the edit",
        &[&a, &b, &c],
        || {
            let ms = b.chats.messages(id);
            let answer = ms.iter().find(|m| m.id == cy_msg);
            let asked = ms.iter().find(|m| m.id == bo_msg);
            answer.is_some_and(|m| {
                m.edited
                    && matches!(&m.content, Content::Text(t) if t == "I do, and the stove")
                    && m.reply.as_ref().is_some_and(|r| r.0 == bo_msg)
            }) && asked.is_some_and(|m| m.reactions.iter().any(|r| r.emoji == "👍" && r.count == 1))
        },
    )
    .await;
    // Bo can't edit Cy's message.
    assert!(b.chats.edit(id, cy_msg, "hacked").is_err());
    c.chats.delete_for_everyone(id, cy_msg).unwrap();
    until("deleted everywhere", &[&a, &b, &c], || {
        [&a, &b].iter().all(|d| {
            d.chats
                .messages(id)
                .iter()
                .any(|m| m.id == cy_msg && matches!(m.content, Content::Deleted))
        })
    })
    .await;

    // Cy leaves: Ann takes him out, and his later messages are refused by the others.
    c.chats.leave_group(id).unwrap();
    until("Cy is out", &[&a, &b, &c], || {
        [&a, &b].iter().all(|d| {
            d.chats
                .conversations()
                .iter()
                .find(|v| v.id == id)
                .and_then(|v| v.group.clone())
                .is_some_and(|g| !g.is_member(&c.id) && g.removed.contains(&c.id))
        })
    })
    .await;
    assert!(c.chats.conversations().iter().any(|v| v.id == id && v.left));
    assert!(
        c.chats.send_text(id, "still here?", None).is_err() || {
            tokio::time::sleep(Duration::from_secs(2)).await;
            !texts(&b, id).contains(&"still here?".to_owned())
        }
    );

    // Only the owner changes the group.
    assert!(b.chats.rename_group(id, "Mine now").is_err());
    a.chats.rename_group(id, "Trip 2027").unwrap();
    until("renamed", &[&a, &b], || {
        b.chats
            .conversations()
            .iter()
            .any(|v| v.group.as_ref().is_some_and(|g| g.name == "Trip 2027"))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_group_from_a_stranger_is_refused() {
    let (a, b) = (device(), device());
    let stranger = SecretKey::generate();
    // A group description the stranger signed, naming a; passed on by b (a contact).
    befriend(&a, &b);
    let nonce = [3; 16];
    let info = GroupInfo {
        conversation: ConversationId::group(&stranger.public(), &nonce),
        nonce,
        owner: stranger.public(),
        version: 1,
        name: "Prizes".into(),
        members: vec![
            Member {
                key: stranger.public(),
                name: "x".into(),
            },
            member(&a, "A"),
            member(&b, "B"),
        ],
        removed: vec![],
    };
    let (out, _rx) = mpsc::unbounded_channel();
    a.chats
        .handle(
            b.id,
            Wire::Groups {
                items: vec![Signed::sign(&info, &stranger).unwrap()],
            },
            &out,
            &mut Link::default(),
        )
        .unwrap();
    assert!(a.chats.conversations().is_empty());
}
