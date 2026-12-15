//! Chats between real endpoints on this machine.

use std::sync::Mutex;

use iroh::{EndpointAddr, protocol::Router};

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
        .filter_map(|m| m.text)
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
    a.chats.send_text(id, "hi Bo").unwrap();
    a.chats.send_text(id, "how are you?").unwrap();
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
    b.chats.send_text(id, "fine, thanks").unwrap();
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
    a.chats.send_text(id, "are you there?").unwrap();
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
            .filter_map(|m| m.text)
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
    c.chats.send_text(id, "let me in").unwrap();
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
    // From b's connection: a message by a stranger in a and b's chat.
    let r = a.chats.handle(
        b.id,
        Wire::Messages {
            conversation: id,
            items: vec![message(&stranger, &stranger, id)],
        },
        &out,
        &mut link,
    );
    assert!(r.is_err());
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
