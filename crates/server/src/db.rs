//! SQLite storage: devices, contact edges and tracker announcements.
//!
//! A contact is a directed edge `owner → target` (owner added target). Two devices are
//! mutual contacts when both edges exist.

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use iroh_base::PublicKey;
use rusqlite::{Connection, OptionalExtension, params};
use swarmshare_proto::{
    ShareId,
    api::{Contact, ContactState, DeviceInfo, OFFER_TTL_SECS, Offer, Peer, device_id_from_bits},
};

/// How long an announcement stays valid without a refresh.
pub const ANNOUNCE_TTL_SECS: u64 = 30 * 60;

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS devices (
    endpoint_id TEXT PRIMARY KEY,
    device_id   TEXT NOT NULL UNIQUE,
    name        TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    last_seen   INTEGER NOT NULL,
    disabled    INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS contacts (
    owner      TEXT NOT NULL REFERENCES devices(endpoint_id) ON DELETE CASCADE,
    target     TEXT NOT NULL REFERENCES devices(endpoint_id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (owner, target)
);
CREATE INDEX IF NOT EXISTS contacts_by_target ON contacts(target);
CREATE TABLE IF NOT EXISTS announces (
    endpoint_id TEXT NOT NULL REFERENCES devices(endpoint_id) ON DELETE CASCADE,
    share       TEXT NOT NULL,
    complete    INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (endpoint_id, share)
);
CREATE INDEX IF NOT EXISTS announces_by_share ON announces(share);
CREATE TABLE IF NOT EXISTS offers (
    id         TEXT PRIMARY KEY,
    sender     TEXT NOT NULL REFERENCES devices(endpoint_id) ON DELETE CASCADE,
    recipient  TEXT NOT NULL REFERENCES devices(endpoint_id) ON DELETE CASCADE,
    share      TEXT NOT NULL,
    ticket     TEXT NOT NULL,
    name       TEXT NOT NULL,
    size       INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    files      INTEGER,
    UNIQUE (sender, recipient, share)
);
CREATE INDEX IF NOT EXISTS offers_by_recipient ON offers(recipient);
";

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AddContact {
    Added(Contact),
    UnknownDevice,
    IsSelf,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        Self::init(Connection::open(path).with_context(|| format!("opening {}", path.display()))?)
    }

    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)?;
        // Added in 0.5; databases from before don't have it.
        if !conn.column_exists(None, "offers", "files")? {
            conn.execute("ALTER TABLE offers ADD COLUMN files INTEGER", [])?;
        }
        // Added in 1.0.
        if !conn.column_exists(None, "devices", "hide_presence")? {
            conn.execute(
                "ALTER TABLE devices ADD COLUMN hide_presence INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Runs `f` with the connection on the blocking thread pool.
    pub async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| anyhow::anyhow!("database mutex poisoned"))?;
            f(&mut guard)
        })
        .await?
    }
}

fn random_device_id() -> String {
    let mut buf = [0u8; 8];
    getrandom::fill(&mut buf).expect("OS random number generator failed");
    device_id_from_bits(u64::from_le_bytes(buf) & 0x0FFF_FFFF_FFFF_FFFF)
}

fn random_offer_id() -> String {
    let mut buf = [0u8; 12];
    getrandom::fill(&mut buf).expect("OS random number generator failed");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_key(s: &str) -> rusqlite::Result<PublicKey> {
    s.parse().map_err(|e| {
        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(format!("{e}"))))
    })
}

/// Registers a device or updates its name. Returns its info.
pub fn register(conn: &mut Connection, key: &PublicKey, name: &str) -> Result<DeviceInfo> {
    let id = key.to_string();
    let ts = now() as i64;
    let tx = conn.transaction()?;
    let existing: Option<String> = tx
        .query_row(
            "SELECT device_id FROM devices WHERE endpoint_id = ?1",
            [&id],
            |r| r.get(0),
        )
        .optional()?;
    let device_id = match existing {
        Some(device_id) => {
            tx.execute(
                "UPDATE devices SET name = ?2, last_seen = ?3 WHERE endpoint_id = ?1",
                params![id, name, ts],
            )?;
            device_id
        }
        None => loop {
            let device_id = random_device_id();
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO devices (endpoint_id, device_id, name, created_at, last_seen) VALUES (?1, ?2, ?3, ?4, ?4)",
                params![id, device_id, name, ts],
            )?;
            if inserted == 1 {
                break device_id;
            }
        },
    };
    tx.commit()?;
    Ok(DeviceInfo {
        device_id,
        name: name.to_owned(),
        endpoint_id: *key,
    })
}

/// Looks up an active device and marks it as seen.
pub fn active_device(conn: &mut Connection, key: &PublicKey) -> Result<Option<DeviceInfo>> {
    let id = key.to_string();
    let row = conn
        .query_row(
            "SELECT device_id, name FROM devices WHERE endpoint_id = ?1 AND disabled = 0",
            [&id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    if row.is_some() {
        conn.execute(
            "UPDATE devices SET last_seen = ?2 WHERE endpoint_id = ?1",
            params![id, now() as i64],
        )?;
    }
    Ok(row.map(|(device_id, name)| DeviceInfo {
        device_id,
        name,
        endpoint_id: *key,
    }))
}

pub fn is_active(conn: &Connection, key: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM devices WHERE endpoint_id = ?1 AND disabled = 0",
            [key],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

pub fn add_contact(conn: &mut Connection, me: &PublicKey, device_id: &str) -> Result<AddContact> {
    let target: Option<String> = conn
        .query_row(
            "SELECT endpoint_id FROM devices WHERE device_id = ?1 AND disabled = 0",
            [device_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(target) = target else {
        return Ok(AddContact::UnknownDevice);
    };
    let me_s = me.to_string();
    if target == me_s {
        return Ok(AddContact::IsSelf);
    }
    conn.execute(
        "INSERT OR IGNORE INTO contacts (owner, target, created_at) VALUES (?1, ?2, ?3)",
        params![me_s, target, now() as i64],
    )?;
    let contact = list_contacts(conn, me)?
        .into_iter()
        .find(|c| c.device_id == device_id)
        .context("contact missing after insert")?;
    Ok(AddContact::Added(contact))
}

/// Removes the relationship in both directions (also declines an incoming request).
pub fn remove_contact(conn: &mut Connection, me: &PublicKey, device_id: &str) -> Result<bool> {
    let me_s = me.to_string();
    // Pending offers between the two go too.
    conn.execute(
        "DELETE FROM offers WHERE
            (sender = ?1 AND recipient = (SELECT endpoint_id FROM devices WHERE device_id = ?2)) OR
            (recipient = ?1 AND sender = (SELECT endpoint_id FROM devices WHERE device_id = ?2))",
        params![me_s, device_id],
    )?;
    let n = conn.execute(
        "DELETE FROM contacts WHERE
            (owner = ?1 AND target = (SELECT endpoint_id FROM devices WHERE device_id = ?2)) OR
            (target = ?1 AND owner = (SELECT endpoint_id FROM devices WHERE device_id = ?2))",
        params![me_s, device_id],
    )?;
    Ok(n > 0)
}

pub fn set_presence(conn: &Connection, me: &PublicKey, visible: bool) -> Result<()> {
    conn.execute(
        "UPDATE devices SET hide_presence = ?2 WHERE endpoint_id = ?1",
        rusqlite::params![me.to_string(), i64::from(!visible)],
    )?;
    Ok(())
}

pub fn list_contacts(conn: &Connection, me: &PublicKey) -> Result<Vec<Contact>> {
    let me_s = me.to_string();
    let mut stmt = conn.prepare(
        "SELECT d.device_id, d.name, d.endpoint_id,
                (SELECT created_at FROM contacts WHERE owner = ?1 AND target = d.endpoint_id) AS i_added,
                (SELECT created_at FROM contacts WHERE owner = d.endpoint_id AND target = ?1) AS they_added,
                d.last_seen, d.hide_presence,
                (SELECT hide_presence FROM devices WHERE endpoint_id = ?1) AS i_hide
         FROM devices d
         WHERE d.disabled = 0 AND d.endpoint_id != ?1 AND (
               d.endpoint_id IN (SELECT target FROM contacts WHERE owner = ?1)
            OR d.endpoint_id IN (SELECT owner FROM contacts WHERE target = ?1))
         ORDER BY d.name COLLATE NOCASE, d.device_id",
    )?;
    let rows = stmt.query_map([&me_s], |r| {
        let device_id: String = r.get(0)?;
        let name: String = r.get(1)?;
        let endpoint: String = r.get(2)?;
        let i_added: Option<i64> = r.get(3)?;
        let they_added: Option<i64> = r.get(4)?;
        let last_seen: i64 = r.get(5)?;
        let they_hide: bool = r.get::<_, i64>(6)? != 0;
        let i_hide: bool = r.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0;
        let state = match (i_added, they_added) {
            (Some(_), Some(_)) => ContactState::Mutual,
            (Some(_), None) => ContactState::Outgoing,
            _ => ContactState::Incoming,
        };
        Ok(Contact {
            device_id,
            state,
            // Don't reveal who owns a Device ID until they've added you.
            name: (state != ContactState::Outgoing).then_some(name),
            endpoint_id: if state == ContactState::Mutual {
                Some(parse_key(&endpoint)?)
            } else {
                None
            },
            // The later of the two: a mutual contact dates from the second device's add.
            created_at: i_added.max(they_added).map(|t| t as u64),
            // Whether someone is around is only for people they added too, and only between
            // devices that both show it.
            last_seen: (state == ContactState::Mutual && !they_hide && !i_hide)
                .then_some(last_seen as u64),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn announce(
    conn: &mut Connection,
    me: &PublicKey,
    share: &ShareId,
    complete: bool,
) -> Result<()> {
    conn.execute(
        "INSERT INTO announces (endpoint_id, share, complete, updated_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(endpoint_id, share) DO UPDATE SET complete = excluded.complete, updated_at = excluded.updated_at",
        params![me.to_string(), share.to_string(), complete, now() as i64],
    )?;
    Ok(())
}

/// Devices holding `share` that are mutual contacts of `me`.
pub fn peers(conn: &Connection, me: &PublicKey, share: &ShareId) -> Result<Vec<Peer>> {
    let mut stmt = conn.prepare(
        "SELECT d.device_id, d.endpoint_id, a.complete
         FROM announces a JOIN devices d ON d.endpoint_id = a.endpoint_id
         WHERE a.share = ?2 AND a.updated_at >= ?3 AND d.disabled = 0
           AND EXISTS(SELECT 1 FROM contacts WHERE owner = ?1 AND target = d.endpoint_id)
           AND EXISTS(SELECT 1 FROM contacts WHERE owner = d.endpoint_id AND target = ?1)
         ORDER BY a.complete DESC, a.updated_at DESC
         LIMIT 200",
    )?;
    let cutoff = now().saturating_sub(ANNOUNCE_TTL_SECS) as i64;
    let rows = stmt.query_map(params![me.to_string(), share.to_string(), cutoff], |r| {
        Ok(Peer {
            device_id: r.get(0)?,
            endpoint_id: parse_key(&r.get::<_, String>(1)?)?,
            complete: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// An offer to store: already validated by the API layer.
pub struct NewOffer<'a> {
    pub share: &'a ShareId,
    pub ticket: &'a str,
    pub name: &'a str,
    pub size: u64,
    pub files: Option<u32>,
}

/// Delivers an offer to each recipient that is a mutual contact of `me`. Re-offering the
/// same share to the same device refreshes the existing offer. Returns (delivered, not delivered).
pub fn send_offer(
    conn: &mut Connection,
    me: &PublicKey,
    to: &[String],
    offer: &NewOffer<'_>,
) -> Result<(Vec<String>, Vec<String>)> {
    let me_s = me.to_string();
    let ts = now() as i64;
    let tx = conn.transaction()?;
    let (mut delivered, mut not_delivered) = (Vec::new(), Vec::new());
    for device_id in to {
        let recipient: Option<String> = tx
            .query_row(
                "SELECT d.endpoint_id FROM devices d
                 WHERE d.device_id = ?2 AND d.disabled = 0 AND d.endpoint_id != ?1
                   AND EXISTS(SELECT 1 FROM contacts WHERE owner = ?1 AND target = d.endpoint_id)
                   AND EXISTS(SELECT 1 FROM contacts WHERE owner = d.endpoint_id AND target = ?1)",
                params![me_s, device_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(recipient) = recipient else {
            not_delivered.push(device_id.clone());
            continue;
        };
        tx.execute(
            "INSERT INTO offers (id, sender, recipient, share, ticket, name, size, created_at, files)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(sender, recipient, share) DO UPDATE SET
                ticket = excluded.ticket, name = excluded.name, size = excluded.size,
                created_at = excluded.created_at, files = excluded.files",
            params![
                random_offer_id(),
                me_s,
                recipient,
                offer.share.to_string(),
                offer.ticket,
                offer.name,
                offer.size as i64,
                ts,
                offer.files
            ],
        )?;
        delivered.push(device_id.clone());
    }
    tx.commit()?;
    Ok((delivered, not_delivered))
}

/// Unexpired offers to `me` from devices that are still mutual contacts, newest first.
pub fn list_offers(conn: &Connection, me: &PublicKey) -> Result<Vec<Offer>> {
    let mut stmt = conn.prepare(
        "SELECT o.id, d.device_id, d.name, o.ticket, o.name, o.size, o.created_at, o.files
         FROM offers o JOIN devices d ON d.endpoint_id = o.sender
         WHERE o.recipient = ?1 AND o.created_at >= ?2 AND d.disabled = 0
           AND EXISTS(SELECT 1 FROM contacts WHERE owner = ?1 AND target = o.sender)
           AND EXISTS(SELECT 1 FROM contacts WHERE owner = o.sender AND target = ?1)
         ORDER BY o.created_at DESC
         LIMIT 200",
    )?;
    let cutoff = now().saturating_sub(OFFER_TTL_SECS) as i64;
    let rows = stmt.query_map(params![me.to_string(), cutoff], |r| {
        Ok(Offer {
            id: r.get(0)?,
            from_device_id: r.get(1)?,
            from_name: r.get(2)?,
            ticket: r.get(3)?,
            name: r.get(4)?,
            size: r.get::<_, i64>(5)? as u64,
            created_at: r.get::<_, i64>(6)? as u64,
            files: r.get(7)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Deletes an offer; either its sender or its recipient may do so.
pub fn delete_offer(conn: &mut Connection, me: &PublicKey, id: &str) -> Result<bool> {
    let me_s = me.to_string();
    let n = conn.execute(
        "DELETE FROM offers WHERE id = ?1 AND (sender = ?2 OR recipient = ?2)",
        params![id, me_s],
    )?;
    Ok(n > 0)
}

pub fn prune_offers(conn: &mut Connection) -> Result<usize> {
    let cutoff = now().saturating_sub(OFFER_TTL_SECS) as i64;
    Ok(conn.execute("DELETE FROM offers WHERE created_at < ?1", [cutoff])?)
}

pub fn prune_announces(conn: &mut Connection) -> Result<usize> {
    let cutoff = now().saturating_sub(ANNOUNCE_TTL_SECS) as i64;
    Ok(conn.execute("DELETE FROM announces WHERE updated_at < ?1", [cutoff])?)
}

#[cfg(test)]
mod tests {
    use iroh_base::SecretKey;

    use super::*;

    fn device(conn: &mut Connection, name: &str) -> DeviceInfo {
        register(conn, &SecretKey::generate().public(), name).unwrap()
    }

    #[test]
    fn mutual_contacts_lifecycle() {
        let db = Db::in_memory().unwrap();
        let mut conn = db.conn.lock().unwrap();
        let a = device(&mut conn, "Alice");
        let b = device(&mut conn, "Bob");

        let AddContact::Added(c) = add_contact(&mut conn, &a.endpoint_id, &b.device_id).unwrap()
        else {
            panic!()
        };
        assert_eq!(c.state, ContactState::Outgoing);
        assert_eq!(
            (c.name, c.endpoint_id),
            (None, None),
            "outgoing hides identity"
        );

        let bob_view = list_contacts(&conn, &b.endpoint_id).unwrap();
        assert_eq!(bob_view[0].state, ContactState::Incoming);
        assert_eq!(bob_view[0].name.as_deref(), Some("Alice"));
        assert_eq!(bob_view[0].endpoint_id, None);
        assert_eq!(
            bob_view[0].last_seen, None,
            "presence only for mutual contacts"
        );

        add_contact(&mut conn, &b.endpoint_id, &a.device_id).unwrap();
        let a_view = list_contacts(&conn, &a.endpoint_id).unwrap();
        assert_eq!(a_view[0].state, ContactState::Mutual);
        assert_eq!(a_view[0].endpoint_id, Some(b.endpoint_id));
        assert!(a_view[0].last_seen.is_some_and(|t| t + 60 > now()));

        // Bob hides his: Alice doesn't see it, and Bob doesn't see hers either.
        set_presence(&conn, &b.endpoint_id, false).unwrap();
        assert_eq!(
            list_contacts(&conn, &a.endpoint_id).unwrap()[0].last_seen,
            None
        );
        assert_eq!(
            list_contacts(&conn, &b.endpoint_id).unwrap()[0].last_seen,
            None
        );
        set_presence(&conn, &b.endpoint_id, true).unwrap();
        assert!(
            list_contacts(&conn, &a.endpoint_id).unwrap()[0]
                .last_seen
                .is_some()
        );

        assert!(remove_contact(&mut conn, &b.endpoint_id, &a.device_id).unwrap());
        assert!(
            list_contacts(&conn, &a.endpoint_id).unwrap().is_empty(),
            "removal is two-way"
        );
    }

    #[test]
    fn contacts_carry_their_date() {
        let db = Db::in_memory().unwrap();
        let mut conn = db.conn.lock().unwrap();
        let a = device(&mut conn, "Alice");
        let b = device(&mut conn, "Bob");
        let backdate = |conn: &Connection, owner: &DeviceInfo, at: i64| {
            conn.execute(
                "UPDATE contacts SET created_at = ?2 WHERE owner = ?1",
                params![owner.endpoint_id.to_string(), at],
            )
            .unwrap();
        };
        let date = |conn: &Connection, d: &DeviceInfo| {
            list_contacts(conn, &d.endpoint_id).unwrap()[0].created_at
        };

        add_contact(&mut conn, &a.endpoint_id, &b.device_id).unwrap();
        backdate(&conn, &a, 100);
        assert_eq!((date(&conn, &a), date(&conn, &b)), (Some(100), Some(100)));

        add_contact(&mut conn, &b.endpoint_id, &a.device_id).unwrap();
        backdate(&conn, &b, 200);
        assert_eq!((date(&conn, &a), date(&conn, &b)), (Some(200), Some(200)));

        // Adding someone again doesn't reset the date.
        add_contact(&mut conn, &a.endpoint_id, &b.device_id).unwrap();
        assert_eq!(date(&conn, &a), Some(200));
    }

    #[test]
    fn old_databases_are_upgraded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&SCHEMA.replace("    files      INTEGER,\n", ""))
            .unwrap();
        assert!(!conn.column_exists(None, "offers", "files").unwrap());
        drop(conn);
        for _ in 0..2 {
            let db = Db::open(&path).unwrap();
            let conn = db.conn.lock().unwrap();
            assert!(conn.column_exists(None, "offers", "files").unwrap());
        }
    }

    #[test]
    fn add_contact_edge_cases() {
        let db = Db::in_memory().unwrap();
        let mut conn = db.conn.lock().unwrap();
        let a = device(&mut conn, "A");
        assert_eq!(
            add_contact(&mut conn, &a.endpoint_id, &a.device_id).unwrap(),
            AddContact::IsSelf
        );
        assert_eq!(
            add_contact(&mut conn, &a.endpoint_id, "0000-0000-0000").unwrap(),
            AddContact::UnknownDevice
        );
    }

    #[test]
    fn reregister_keeps_device_id() {
        let db = Db::in_memory().unwrap();
        let mut conn = db.conn.lock().unwrap();
        let key = SecretKey::generate().public();
        let first = register(&mut conn, &key, "old").unwrap();
        let second = register(&mut conn, &key, "new").unwrap();
        assert_eq!(first.device_id, second.device_id);
        assert_eq!(second.name, "new");
    }

    #[test]
    fn peers_only_returns_mutual_contacts() {
        let db = Db::in_memory().unwrap();
        let mut conn = db.conn.lock().unwrap();
        let (a, b, c) = (
            device(&mut conn, "A"),
            device(&mut conn, "B"),
            device(&mut conn, "C"),
        );
        let share = ShareId([7; 32]);
        // A <-> B mutual; C only added A (one-way).
        add_contact(&mut conn, &a.endpoint_id, &b.device_id).unwrap();
        add_contact(&mut conn, &b.endpoint_id, &a.device_id).unwrap();
        add_contact(&mut conn, &c.endpoint_id, &a.device_id).unwrap();
        announce(&mut conn, &b.endpoint_id, &share, true).unwrap();
        announce(&mut conn, &c.endpoint_id, &share, true).unwrap();

        let found = peers(&conn, &a.endpoint_id, &share).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].endpoint_id, b.endpoint_id);
        assert!(peers(&conn, &c.endpoint_id, &share).unwrap().is_empty());
    }
}
