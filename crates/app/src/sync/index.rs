//! One replicated folder's state on this device: the records it has applied, the ones it
//! still has to fetch, and how far each member has been told.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use iroh::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use swarmshare_proto::sync::{
    FileRecord, FolderId, Membership, RecordKind, Relation, Signed, pick, short_id,
};
use swarmshare_proto::{Hash, folder::MAX_ENTRIES};

/// A record and where it sits in this device's history.
#[derive(Debug, Clone)]
pub struct Entry {
    pub signed: Signed<FileRecord>,
    pub record: FileRecord,
    pub seq: u64,
}

/// A newer version this device has accepted but not yet written to disk.
#[derive(Debug, Clone)]
pub struct Needed {
    pub signed: Signed<FileRecord>,
    pub record: FileRecord,
    /// Members known to have it.
    pub sources: Vec<PublicKey>,
    /// Before writing it, keep the file on disk under this name (a lost conflict).
    pub keep_local_as: Option<String>,
}

/// What a file looked like on disk when it last matched its record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stat {
    pub size: u64,
    pub mtime_ns: i128,
}

/// How far a member has been told about this device's changes.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct PeerPos {
    pub epoch: u64,
    pub through: u64,
}

#[derive(Debug)]
pub struct Folder {
    pub id: FolderId,
    pub root: PathBuf,
    pub membership: Membership,
    pub signed_membership: Signed<Membership>,
    /// Changes whenever this device's history starts over (a new or rebuilt index).
    pub epoch: u64,
    pub seq: u64,
    pub records: BTreeMap<String, Entry>,
    pub needed: BTreeMap<String, Needed>,
    pub stats: HashMap<String, Stat>,
    /// History position -> path, to serve changes in order.
    by_seq: BTreeMap<u64, String>,
    /// Where each block can be read on this device (checked when read).
    blocks: HashMap<Hash, (String, u32)>,
    /// What each member has told this device so far.
    pub received: HashMap<PublicKey, PeerPos>,
    /// Removed from the folder by its owner: nothing more is exchanged.
    pub removed: bool,
}

/// What became of a record from a member.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Already known, or older.
    Ignored,
    /// To be fetched.
    Needed,
    /// Recorded without anything to fetch (same content).
    Recorded,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    root: PathBuf,
    membership: Signed<Membership>,
    epoch: u64,
    seq: u64,
    records: Vec<(Signed<FileRecord>, u64)>,
    needed: Vec<(Signed<FileRecord>, Vec<PublicKey>, Option<String>)>,
    stats: Vec<(String, Stat)>,
    received: Vec<(PublicKey, PeerPos)>,
    removed: bool,
}

impl Folder {
    pub fn new(root: PathBuf, signed_membership: Signed<Membership>) -> Result<Self> {
        let membership = signed_membership.open_membership()?;
        Ok(Self {
            id: membership.folder,
            root,
            membership,
            signed_membership,
            epoch: u64::from_le_bytes(
                SecretKey::generate().to_bytes()[..8]
                    .try_into()
                    .expect("8 bytes"),
            ),
            seq: 0,
            records: BTreeMap::new(),
            by_seq: BTreeMap::new(),
            blocks: HashMap::new(),
            needed: BTreeMap::new(),
            stats: HashMap::new(),
            received: HashMap::new(),
            removed: false,
        })
    }

    pub fn file(data_dir: &Path, id: &FolderId) -> PathBuf {
        data_dir.join("sync").join(format!("{id}.state"))
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let saved = Saved {
            root: self.root.clone(),
            membership: self.signed_membership.clone(),
            epoch: self.epoch,
            seq: self.seq,
            records: self
                .records
                .values()
                .map(|e| (e.signed.clone(), e.seq))
                .collect(),
            needed: self
                .needed
                .values()
                .map(|n| (n.signed.clone(), n.sources.clone(), n.keep_local_as.clone()))
                .collect(),
            stats: self.stats.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            received: self.received.iter().map(|(k, v)| (*k, *v)).collect(),
            removed: self.removed,
        };
        let path = Self::file(data_dir, &self.id);
        std::fs::create_dir_all(path.parent().expect("has parent"))?;
        crate::coordinator::write_atomic(&path, &postcard::to_stdvec(&saved)?)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let saved: Saved = postcard::from_bytes(
            &std::fs::read(path).with_context(|| format!("reading {}", path.display()))?,
        )
        .context("damaged folder state")?;
        let membership = saved.membership.trusted()?;
        let mut records = BTreeMap::new();
        for (signed, seq) in saved.records {
            let record = signed.trusted()?;
            records.insert(
                record.path.clone(),
                Entry {
                    signed,
                    record,
                    seq,
                },
            );
        }
        let mut needed = BTreeMap::new();
        for (signed, sources, keep_local_as) in saved.needed {
            let record = signed.trusted()?;
            needed.insert(
                record.path.clone(),
                Needed {
                    signed,
                    record,
                    sources,
                    keep_local_as,
                },
            );
        }
        let mut folder = Self {
            id: membership.folder,
            root: saved.root,
            membership,
            signed_membership: saved.membership,
            epoch: saved.epoch,
            seq: saved.seq,
            records: BTreeMap::new(),
            by_seq: BTreeMap::new(),
            blocks: HashMap::new(),
            needed,
            stats: saved.stats.into_iter().collect(),
            received: saved.received.into_iter().collect(),
            removed: saved.removed,
        };
        for e in records.into_values() {
            folder.index(&e.record, e.seq);
            folder.records.insert(e.record.path.clone(), e);
        }
        Ok(folder)
    }

    fn index(&mut self, record: &FileRecord, seq: u64) {
        self.by_seq.insert(seq, record.path.clone());
        if let RecordKind::File { blocks, .. } = &record.kind {
            for (i, h) in blocks.iter().enumerate() {
                self.blocks.insert(*h, (record.path.clone(), i as u32));
            }
        }
    }

    /// Where a block might be found on this device: path, index.
    pub fn find_block(&self, hash: &Hash) -> Option<(String, usize, u64)> {
        let (path, i) = self.blocks.get(hash)?;
        match &self.records.get(path)?.record.kind {
            RecordKind::File { size, blocks, .. } if blocks.get(*i as usize) == Some(hash) => {
                Some((
                    path.clone(),
                    *i as usize,
                    RecordKind::block_len(*size, *i as usize),
                ))
            }
            _ => None,
        }
    }

    /// Takes a newer membership from the same owner. Returns whether it changed.
    pub fn update_membership(&mut self, signed: &Signed<Membership>) -> Result<bool> {
        let m = signed.open_membership()?;
        ensure!(m.folder == self.id, "membership for another folder");
        ensure!(
            m.owner == self.membership.owner,
            "membership from someone else"
        );
        if m.version <= self.membership.version {
            return Ok(false);
        }
        self.membership = m;
        self.signed_membership = signed.clone();
        Ok(true)
    }

    /// The newest version this device knows of, applied or not.
    fn latest(&self, path: &str) -> Option<(&FileRecord, &Signed<FileRecord>)> {
        self.needed
            .get(path)
            .map(|n| (&n.record, &n.signed))
            .or_else(|| self.records.get(path).map(|e| (&e.record, &e.signed)))
    }

    /// Records a change made on this device. A newer version waiting to be written is
    /// weighed against it afterwards: this change was made without seeing it.
    pub fn local_change(
        &mut self,
        key: &SecretKey,
        path: &str,
        kind: RecordKind,
        modified: u64,
    ) -> Result<()> {
        let mut version = self
            .records
            .get(path)
            .map(|e| e.record.version.clone())
            .unwrap_or_default();
        version.bump(short_id(&key.public()));
        let record = FileRecord {
            folder: self.id,
            path: path.to_owned(),
            version,
            kind,
            modified,
            author: key.public(),
        };
        let signed = Signed::sign(&record, key)?;
        let pending = self.needed.remove(path);
        self.applied(signed, record);
        if let Some(n) = pending {
            let from = n.sources.first().copied().unwrap_or(n.record.author);
            self.receive(key, from, n.signed)?;
            if let Some(m) = self.needed.get_mut(path) {
                m.sources = n.sources;
            }
        }
        Ok(())
    }

    /// Stores a record as applied and makes it next in this device's history.
    pub fn applied(&mut self, signed: Signed<FileRecord>, record: FileRecord) {
        self.seq += 1;
        if let Some(old) = self.records.get(&record.path) {
            self.by_seq.remove(&old.seq);
        }
        self.index(&record, self.seq);
        self.records.insert(
            record.path.clone(),
            Entry {
                signed,
                record,
                seq: self.seq,
            },
        );
    }

    /// Handles a record a member sent. `me` decides conflicts only if it may edit.
    pub fn receive(
        &mut self,
        key: &SecretKey,
        from: PublicKey,
        signed: Signed<FileRecord>,
    ) -> Result<Outcome> {
        let remote = signed.open_record(&self.membership)?;
        let path = remote.path.clone();
        ensure!(
            self.records.contains_key(&path)
                || self.needed.contains_key(&path)
                || self.records.len() + self.needed.len() < MAX_ENTRIES,
            "the folder has too many files"
        );
        let Some((local, local_signed)) = self.latest(&path) else {
            return Ok(self.need(signed, remote, from, None));
        };
        match remote.version.compare(&local.version) {
            Relation::Older => Ok(Outcome::Ignored),
            Relation::Equal => {
                if let Some(n) = self.needed.get_mut(&path)
                    && !n.sources.contains(&from)
                {
                    n.sources.push(from);
                }
                Ok(Outcome::Ignored)
            }
            Relation::Newer => {
                if self
                    .records
                    .get(&path)
                    .is_some_and(|e| e.record.same_content(&remote))
                {
                    self.needed.remove(&path);
                    self.applied(signed, remote);
                    return Ok(Outcome::Recorded);
                }
                Ok(self.need(signed, remote, from, None))
            }
            Relation::Concurrent => {
                let local = local.clone();
                let local_signed = local_signed.clone();
                let remote_wins = pick((&remote, &signed), (&local, &local_signed)) == &remote;
                let i_edit = self.membership.can_edit(&key.public());
                if local.same_content(&remote) || !i_edit {
                    // Everyone settles on the same one; nothing on disk changes.
                    if !remote_wins {
                        return Ok(Outcome::Ignored);
                    }
                    if self
                        .records
                        .get(&path)
                        .is_some_and(|e| e.record.same_content(&remote))
                    {
                        self.needed.remove(&path);
                        self.applied(signed, remote);
                        return Ok(Outcome::Recorded);
                    }
                    return Ok(self.need(signed, remote, from, None));
                }
                // A real conflict. Every device picks the same winner. Where this device's
                // version wins, nothing changes here: the other side, seeing this record,
                // keeps its own file as a conflict copy, which it then shares. (Answering with
                // a merged record instead would hide the conflict from the other side: it
                // would see a plain newer version and only keep its file in
                // .swarmshare-versions.)
                if !remote_wins {
                    return Ok(Outcome::Ignored);
                }
                // This device's version loses: one version that covers both, with the
                // winner's content, and the losing file on this device kept beside it.
                let winner = &remote;
                let mut version = local.version.merge(&remote.version);
                version.bump(short_id(&key.public()));
                let merged = FileRecord {
                    folder: self.id,
                    path: path.clone(),
                    version,
                    kind: winner.kind.clone(),
                    modified: winner.modified,
                    author: key.public(),
                };
                let merged_signed = Signed::sign(&merged, key)?;
                let applied_here = self.records.get(&path).map(|e| e.record.clone());
                if applied_here
                    .as_ref()
                    .is_some_and(|r| r.same_content(&merged))
                {
                    self.needed.remove(&path);
                    self.applied(merged_signed, merged);
                    return Ok(Outcome::Recorded);
                }
                // Keep what's on disk if it's a file that would be lost.
                let keep = applied_here
                    .filter(|r| matches!(r.kind, RecordKind::File { .. }))
                    .map(|r| conflict_name(&path, &r));
                Ok(self.need(merged_signed, merged, from, keep))
            }
        }
    }

    fn need(
        &mut self,
        signed: Signed<FileRecord>,
        record: FileRecord,
        from: PublicKey,
        keep_local_as: Option<String>,
    ) -> Outcome {
        // An unknown deletion needs nothing.
        if matches!(record.kind, RecordKind::Deleted) && !self.records.contains_key(&record.path) {
            self.needed.remove(&record.path);
            self.applied(signed, record);
            return Outcome::Recorded;
        }
        let path = record.path.clone();
        let keep_local_as =
            keep_local_as.or_else(|| self.needed.get(&path).and_then(|n| n.keep_local_as.clone()));
        self.needed.insert(
            path,
            Needed {
                signed,
                record,
                sources: vec![from],
                keep_local_as,
            },
        );
        Outcome::Needed
    }

    /// This device's records after `after`, in order.
    pub fn records_after(&self, after: u64) -> impl Iterator<Item = (u64, &Signed<FileRecord>)> {
        self.by_seq
            .range(after + 1..)
            .map(|(seq, path)| (*seq, &self.records[path].signed))
    }

    /// Files and folders this device has, not deleted.
    pub fn live(&self) -> impl Iterator<Item = &FileRecord> {
        self.records
            .values()
            .map(|e| &e.record)
            .filter(|r| !matches!(r.kind, RecordKind::Deleted))
    }
}

/// "report.docx" -> "report (conflict 2026-12-14 a1b2c3).docx": the day of the losing
/// change and a short code for the device that made it, so every device picks the same name.
pub fn conflict_name(path: &str, loser: &FileRecord) -> String {
    let (dir, name) = match path.rsplit_once('/') {
        Some((d, n)) => (Some(d), n),
        None => (None, path),
    };
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e)),
        _ => (name, None),
    };
    let day = chrono::DateTime::from_timestamp(loser.modified as i64, 0)
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    let who = data_encoding::HEXLOWER.encode(&loser.author.as_bytes()[..3]);
    let name = match ext {
        Some(e) => format!("{stem} (conflict {day} {who}).{e}"),
        None => format!("{stem} (conflict {day} {who})"),
    };
    match dir {
        Some(d) => format!("{d}/{name}"),
        None => name,
    }
}

#[cfg(test)]
mod tests {
    use swarmshare_proto::sync::{Member, VersionVector};

    use super::*;

    struct Net {
        owner: SecretKey,
        a: SecretKey,
        reader: SecretKey,
        membership: Signed<Membership>,
    }

    fn net() -> Net {
        let (owner, a, reader) = (
            SecretKey::generate(),
            SecretKey::generate(),
            SecretKey::generate(),
        );
        let m = Membership {
            folder: FolderId([1; 16]),
            name: "Shared".into(),
            owner: owner.public(),
            version: 1,
            members: vec![
                Member {
                    device: a.public(),
                    can_edit: true,
                },
                Member {
                    device: reader.public(),
                    can_edit: false,
                },
            ],
        };
        let membership = Signed::sign(&m, &owner).unwrap();
        Net {
            owner,
            a,
            reader,
            membership,
        }
    }

    fn folder(n: &Net) -> Folder {
        Folder::new("/tmp/x".into(), n.membership.clone()).unwrap()
    }

    fn file(byte: u8) -> RecordKind {
        RecordKind::File {
            size: 1,
            executable: false,
            blocks: vec![[byte; 32]],
        }
    }

    fn last(f: &Folder, path: &str) -> Signed<FileRecord> {
        f.records[path].signed.clone()
    }

    /// Applies whatever was needed, as if downloaded.
    fn settle(f: &mut Folder) {
        for (_, n) in std::mem::take(&mut f.needed) {
            f.applied(n.signed, n.record);
        }
    }

    #[test]
    fn newer_versions_flow_and_old_ones_are_ignored() {
        let n = net();
        let (mut owner, mut a) = (folder(&n), folder(&n));
        owner.local_change(&n.owner, "x.txt", file(1), 10).unwrap();
        let v1 = last(&owner, "x.txt");
        assert_eq!(
            a.receive(&n.a, n.owner.public(), v1.clone()).unwrap(),
            Outcome::Needed
        );
        settle(&mut a);
        a.local_change(&n.a, "x.txt", file(2), 20).unwrap();
        let v2 = last(&a, "x.txt");
        assert_eq!(
            owner.receive(&n.owner, n.a.public(), v2).unwrap(),
            Outcome::Needed
        );
        settle(&mut owner);
        assert_eq!(
            owner.receive(&n.owner, n.a.public(), v1).unwrap(),
            Outcome::Ignored
        );
        assert_eq!(owner.records["x.txt"].record.kind, file(2));
    }

    #[test]
    fn readers_cannot_change_anything() {
        let n = net();
        let mut owner = folder(&n);
        let mut r = folder(&n);
        r.local_change(&n.reader, "evil.txt", file(9), 1).unwrap();
        assert!(
            owner
                .receive(&n.owner, n.reader.public(), last(&r, "evil.txt"))
                .is_err()
        );
        assert!(owner.records.is_empty() && owner.needed.is_empty());
    }

    #[test]
    fn conflicts_keep_both_and_converge() {
        let n = net();
        let (mut owner, mut a, mut reader) = (folder(&n), folder(&n), folder(&n));
        owner
            .local_change(&n.owner, "doc.txt", file(1), 10)
            .unwrap();
        let base = last(&owner, "doc.txt");
        for (f, k) in [(&mut a, &n.a), (&mut reader, &n.reader)] {
            f.receive(k, n.owner.public(), base.clone()).unwrap();
            settle(f);
        }
        // Both edit while apart; the owner's edit is later.
        a.local_change(&n.a, "doc.txt", file(2), 20).unwrap();
        owner
            .local_change(&n.owner, "doc.txt", file(3), 30)
            .unwrap();
        let (from_a, from_owner) = (last(&a, "doc.txt"), last(&owner, "doc.txt"));

        // `a` loses: it keeps its own text under a conflict name.
        assert_eq!(
            a.receive(&n.a, n.owner.public(), from_owner.clone())
                .unwrap(),
            Outcome::Needed
        );
        let keep = a.needed["doc.txt"].keep_local_as.clone().unwrap();
        assert!(
            keep.starts_with("doc (conflict ") && keep.ends_with(".txt"),
            "{keep}"
        );
        assert_eq!(a.needed["doc.txt"].record.kind, file(3));
        // The owner wins: nothing changes there, so `a` sees the conflict itself, whichever
        // record arrives first.
        assert_eq!(
            owner
                .receive(&n.owner, n.a.public(), from_a.clone())
                .unwrap(),
            Outcome::Ignored
        );
        assert_eq!(owner.records["doc.txt"].record.kind, file(3));
        assert_eq!(last(&owner, "doc.txt"), from_owner);
        settle(&mut a);
        // `a`'s merged version covers both, with the owner's content: the owner takes it
        // without fetching anything, and the owner's record is old news to `a`.
        let ma = last(&a, "doc.txt");
        assert_eq!(
            owner.receive(&n.owner, n.a.public(), ma).unwrap(),
            Outcome::Recorded
        );
        assert_eq!(
            a.receive(&n.a, n.owner.public(), from_owner.clone())
                .unwrap(),
            Outcome::Ignored
        );
        // The reader, seeing both edits, takes the same winner without signing anything.
        reader.receive(&n.reader, n.a.public(), from_a).unwrap();
        settle(&mut reader);
        reader
            .receive(&n.reader, n.owner.public(), from_owner)
            .unwrap();
        settle(&mut reader);
        assert_eq!(reader.records["doc.txt"].record.kind, file(3));
    }

    #[test]
    fn a_local_edit_made_before_a_newer_one_arrived_is_a_conflict() {
        let n = net();
        let (mut owner, mut a) = (folder(&n), folder(&n));
        owner.local_change(&n.owner, "f", file(1), 10).unwrap();
        a.receive(&n.a, n.owner.public(), last(&owner, "f"))
            .unwrap();
        settle(&mut a);
        owner.local_change(&n.owner, "f", file(2), 30).unwrap();
        a.receive(&n.a, n.owner.public(), last(&owner, "f"))
            .unwrap();
        // Before it's written, `a` notices its own edit on disk.
        a.local_change(&n.a, "f", file(3), 20).unwrap();
        let n2 = &a.needed["f"];
        assert_eq!(n2.record.kind, file(2));
        assert!(n2.keep_local_as.is_some());
        assert_eq!(n2.sources, [n.owner.public()]);
    }

    #[test]
    fn edits_beat_deletions() {
        let n = net();
        let (mut owner, mut a) = (folder(&n), folder(&n));
        owner.local_change(&n.owner, "f", file(1), 10).unwrap();
        a.receive(&n.a, n.owner.public(), last(&owner, "f"))
            .unwrap();
        settle(&mut a);
        owner
            .local_change(&n.owner, "f", RecordKind::Deleted, 50)
            .unwrap();
        a.local_change(&n.a, "f", file(2), 20).unwrap();
        owner
            .receive(&n.owner, n.a.public(), last(&a, "f"))
            .unwrap();
        settle(&mut owner);
        assert_eq!(owner.records["f"].record.kind, file(2));
    }

    #[test]
    fn history_is_served_in_order_and_survives_a_restart() {
        let n = net();
        let mut f = folder(&n);
        for (i, p) in ["a", "b", "c"].iter().enumerate() {
            f.local_change(&n.owner, p, file(i as u8), 1).unwrap();
        }
        f.local_change(&n.owner, "a", RecordKind::Deleted, 2)
            .unwrap();
        let after: Vec<String> = f
            .records_after(1)
            .map(|(_, s)| s.trusted().unwrap().path)
            .collect();
        assert_eq!(after, ["b", "c", "a"]);
        let dir = tempfile::tempdir().unwrap();
        f.save(dir.path()).unwrap();
        let g = Folder::load(&Folder::file(dir.path(), &f.id)).unwrap();
        assert_eq!((g.seq, g.epoch, g.records.len()), (f.seq, f.epoch, 3));
        assert_eq!(g.records_after(0).count(), 3);
        assert_eq!(g.find_block(&[1; 32]).unwrap().0, "b");
    }

    #[test]
    fn membership_only_moves_forward_with_the_same_owner() {
        let n = net();
        let mut f = folder(&n);
        let mut m = n.membership.open_membership().unwrap();
        m.version = 2;
        m.members.clear();
        assert!(
            f.update_membership(&Signed::sign(&m, &n.owner).unwrap())
                .unwrap()
        );
        assert!(!f.update_membership(&n.membership).unwrap());
        m.owner = n.a.public();
        m.version = 9;
        assert!(
            f.update_membership(&Signed::sign(&m, &n.a).unwrap())
                .is_err()
        );
    }

    #[test]
    fn conflict_names() {
        let k = SecretKey::generate();
        let r = FileRecord {
            folder: FolderId([0; 16]),
            path: "x".into(),
            version: VersionVector::default(),
            kind: RecordKind::Dir,
            modified: 1_765_700_000,
            author: k.public(),
        };
        let who = data_encoding::HEXLOWER.encode(&k.public().as_bytes()[..3]);
        assert_eq!(
            conflict_name("a/b.tar.gz", &r),
            format!("a/b.tar (conflict 2025-12-14 {who}).gz")
        );
        assert_eq!(
            conflict_name(".env", &r),
            format!(".env (conflict 2025-12-14 {who})")
        );
    }
}
