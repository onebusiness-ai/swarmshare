//! Replicated folders: wire types.
//!
//! A replicated folder lives on every member's device; there is no copy anywhere else.
//! Devices connect only to mutual contacts who are members, and changes travel member to
//! member, so a change can pass through devices that didn't make it. Two signatures make
//! that safe:
//!
//! - The owner signs the [`Membership`]: who is in the folder and who may change it.
//! - The device that made a change signs its [`FileRecord`]. Nobody passing it on can alter
//!   it, and records from members who may not edit are refused.
//!
//! Every record carries a [`VersionVector`], which tells "newer" apart from "changed at the
//! same time somewhere else" (a conflict). [`pick`] chooses the winner of a conflict the same
//! way on every device, so all of them end up agreeing.

use std::{cmp::Ordering, fmt, str::FromStr};

use anyhow::{Context, Result, bail, ensure};
use iroh_base::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    Hash, MAX_FRAME,
    folder::{MAX_DEPTH, MAX_PATH_LEN},
    validate_file_name,
};

/// ALPN for replicated folders. Bump the suffix on breaking changes.
pub const ALPN: &[u8] = b"swarmshare/sync/0";

/// Files are hashed and fetched in blocks of this size; the last one may be shorter.
pub const BLOCK_SIZE: u64 = 1024 * 1024;
/// Largest file: 256 GiB, so that a record fits in one message.
pub const MAX_BLOCKS: usize = 1 << 18;
/// Most members in a folder.
pub const MAX_MEMBERS: usize = 100;
pub const MAX_FOLDER_NAME: usize = 255;
/// Records per [`Message::Records`].
pub const MAX_RECORDS_PER_MESSAGE: usize = 1000;
/// Folders in one [`Message::Hello`].
pub const MAX_FOLDERS: usize = 10_000;
/// Most devices that have ever changed one file.
pub const MAX_VECTOR: usize = 256;

const MEMBERSHIP_DOMAIN: &[u8] = b"swarmshare/sync/membership/0\n";
const RECORD_DOMAIN: &[u8] = b"swarmshare/sync/record/0\n";

/// Identifies a folder on every member's device. Random.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FolderId(pub [u8; 16]);

impl FolderId {
    pub fn random() -> Self {
        let mut b = [0; 16];
        // A fresh key is 32 random bytes; half of one is plenty.
        b.copy_from_slice(&SecretKey::generate().to_bytes()[..16]);
        Self(b)
    }
}

impl fmt::Display for FolderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&data_encoding::HEXLOWER.encode(&self.0))
    }
}

impl fmt::Debug for FolderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FolderId({self})")
    }
}

impl FromStr for FolderId {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let b = data_encoding::HEXLOWER_PERMISSIVE
            .decode(s.as_bytes())
            .context("folder id is not hex")?;
        Ok(Self(
            b.try_into().ok().context("folder id must be 16 bytes")?,
        ))
    }
}

// ---------- signing ----------

/// A value with the signature of the device that vouches for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signed<T> {
    /// The value, encoded; exactly what was signed.
    bytes: Vec<u8>,
    signer: PublicKey,
    /// Ed25519, in two halves (serde has no 64-byte arrays).
    signature: ([u8; 32], [u8; 32]),
    #[serde(skip)]
    _kind: std::marker::PhantomData<T>,
}

/// What a signature covers is prefixed with the kind of value, so one kind can't pass for another.
pub(crate) trait Domain {
    const DOMAIN: &'static [u8];
}

impl Domain for Membership {
    const DOMAIN: &'static [u8] = MEMBERSHIP_DOMAIN;
}

impl Domain for FileRecord {
    const DOMAIN: &'static [u8] = RECORD_DOMAIN;
}

#[allow(private_bounds)]
impl<T: Serialize + DeserializeOwned + Domain> Signed<T> {
    pub fn sign(value: &T, key: &SecretKey) -> Result<Self> {
        let bytes = postcard::to_stdvec(value)?;
        let full = key.sign(&[T::DOMAIN, &bytes].concat()).to_bytes();
        let mut signature = ([0; 32], [0; 32]);
        signature.0.copy_from_slice(&full[..32]);
        signature.1.copy_from_slice(&full[32..]);
        Ok(Self {
            bytes,
            signer: key.public(),
            signature,
            _kind: std::marker::PhantomData,
        })
    }

    /// Checks the signature and returns the value. Who may sign what is for the caller.
    pub fn open(&self) -> Result<T> {
        self.signer
            .verify(
                &[T::DOMAIN, &self.bytes].concat(),
                &Signature::from_bytes(&{
                    let mut full = [0; Signature::LENGTH];
                    full[..32].copy_from_slice(&self.signature.0);
                    full[32..].copy_from_slice(&self.signature.1);
                    full
                }),
            )
            .ok()
            .context("bad signature")?;
        postcard::from_bytes(&self.bytes).context("malformed signed value")
    }

    /// Decodes without checking the signature: only for values this device stored itself
    /// after checking them.
    pub fn trusted(&self) -> Result<T> {
        postcard::from_bytes(&self.bytes).context("malformed signed value")
    }

    pub fn encoded_len(&self) -> usize {
        self.bytes.len() + 100
    }

    pub fn signer(&self) -> PublicKey {
        self.signer
    }

    /// Same bytes, same value: identical records compare equal.
    pub fn digest(&self) -> Hash {
        *blake3::hash(&self.bytes).as_bytes()
    }
}

// ---------- membership ----------

/// Who is in a folder. Only the owner signs it; a higher `version` replaces a lower one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Membership {
    pub folder: FolderId,
    pub name: String,
    pub owner: PublicKey,
    pub version: u64,
    /// Not including the owner, who can always edit.
    pub members: Vec<Member>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub device: PublicKey,
    pub can_edit: bool,
}

impl Membership {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.name.len() <= MAX_FOLDER_NAME,
            "the folder name is too long"
        );
        validate_file_name(&self.name)?;
        ensure!(self.members.len() <= MAX_MEMBERS, "too many members");
        let mut seen = std::collections::HashSet::new();
        for m in &self.members {
            ensure!(m.device != self.owner, "the owner is listed as a member");
            ensure!(seen.insert(m.device), "a member is listed twice");
        }
        Ok(())
    }

    pub fn is_member(&self, device: &PublicKey) -> bool {
        *device == self.owner || self.members.iter().any(|m| m.device == *device)
    }

    pub fn can_edit(&self, device: &PublicKey) -> bool {
        *device == self.owner
            || self
                .members
                .iter()
                .any(|m| m.device == *device && m.can_edit)
    }

    /// Everyone, owner first.
    pub fn devices(&self) -> impl Iterator<Item = PublicKey> + '_ {
        std::iter::once(self.owner).chain(self.members.iter().map(|m| m.device))
    }
}

impl Signed<Membership> {
    /// Opens a membership that must be signed by its owner.
    pub fn open_membership(&self) -> Result<Membership> {
        let m = self.open()?;
        ensure!(self.signer == m.owner, "membership not signed by its owner");
        m.validate()?;
        Ok(m)
    }
}

// ---------- versions ----------

/// Short name of a device within version vectors.
pub fn short_id(device: &PublicKey) -> u64 {
    u64::from_be_bytes(device.as_bytes()[..8].try_into().expect("8 bytes"))
}

/// How many changes each device has made to a file, sorted by device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VersionVector(Vec<(u64, u64)>);

/// How two versions relate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    Equal,
    /// The first has everything the second has, and more.
    Newer,
    Older,
    /// Each has changes the other hasn't seen: a conflict.
    Concurrent,
}

impl VersionVector {
    fn get(&self, device: u64) -> u64 {
        self.0
            .binary_search_by_key(&device, |e| e.0)
            .map_or(0, |i| self.0[i].1)
    }

    /// Counts one more change by `device`.
    pub fn bump(&mut self, device: u64) {
        match self.0.binary_search_by_key(&device, |e| e.0) {
            Ok(i) => self.0[i].1 += 1,
            Err(i) => self.0.insert(i, (device, 1)),
        }
    }

    /// Has everything both have seen.
    pub fn merge(&self, other: &Self) -> Self {
        let mut out = self.clone();
        for &(d, n) in &other.0 {
            match out.0.binary_search_by_key(&d, |e| e.0) {
                Ok(i) => out.0[i].1 = out.0[i].1.max(n),
                Err(i) => out.0.insert(i, (d, n)),
            }
        }
        out
    }

    pub fn compare(&self, other: &Self) -> Relation {
        let (mut more, mut less) = (false, false);
        let devices = self.0.iter().chain(&other.0).map(|e| e.0);
        for d in devices {
            match self.get(d).cmp(&other.get(d)) {
                Ordering::Greater => more = true,
                Ordering::Less => less = true,
                Ordering::Equal => {}
            }
        }
        match (more, less) {
            (false, false) => Relation::Equal,
            (true, false) => Relation::Newer,
            (false, true) => Relation::Older,
            (true, true) => Relation::Concurrent,
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(!self.0.is_empty(), "empty version");
        ensure!(self.0.len() <= MAX_VECTOR, "version too long");
        ensure!(
            self.0.windows(2).all(|w| w[0].0 < w[1].0) && self.0.iter().all(|e| e.1 > 0),
            "malformed version"
        );
        Ok(())
    }
}

// ---------- records ----------

/// The state of one path in a folder, as changed by `author`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRecord {
    pub folder: FolderId,
    /// Relative, `/`-separated.
    pub path: String,
    pub version: VersionVector,
    pub kind: RecordKind,
    /// When it changed, in Unix seconds, by the author's clock. Also the file's mtime.
    pub modified: u64,
    pub author: PublicKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RecordKind {
    File {
        size: u64,
        executable: bool,
        /// BLAKE3 of each [`BLOCK_SIZE`] block.
        blocks: Vec<Hash>,
    },
    Dir,
    Deleted,
}

impl RecordKind {
    pub fn block_len(size: u64, index: usize) -> u64 {
        (size - index as u64 * BLOCK_SIZE).min(BLOCK_SIZE)
    }
}

/// Checks a path from a peer: relative, safe on every system, not too deep or long.
pub fn validate_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty() && path.len() <= MAX_PATH_LEN,
        "bad path length"
    );
    let mut depth = 0;
    for part in path.split('/') {
        validate_file_name(part).with_context(|| format!("{path:?}"))?;
        depth += 1;
    }
    ensure!(depth <= MAX_DEPTH, "{path:?}: folders nested too deeply");
    ensure!(!is_private(path), "{path:?} is reserved for SwarmShare");
    Ok(())
}

/// Names SwarmShare keeps for itself inside a replicated folder.
pub const VERSIONS_DIR: &str = ".swarmshare-versions";
pub const TEMP_PREFIX: &str = ".swarmshare-tmp-";

/// Whether SwarmShare keeps `path` to itself (old versions, unfinished downloads).
pub fn is_private(path: &str) -> bool {
    let first = path.split('/').next().unwrap_or("");
    first.eq_ignore_ascii_case(VERSIONS_DIR)
        || path
            .rsplit('/')
            .next()
            .is_some_and(|n| n.starts_with(TEMP_PREFIX))
}

impl FileRecord {
    pub fn validate(&self) -> Result<()> {
        validate_path(&self.path)?;
        self.version.validate()?;
        if let RecordKind::File { size, blocks, .. } = &self.kind {
            ensure!(blocks.len() <= MAX_BLOCKS, "file too large");
            ensure!(
                blocks.len() as u64 == size.div_ceil(BLOCK_SIZE),
                "block count doesn't match the size"
            );
        }
        Ok(())
    }

    /// The same content, whatever the history.
    pub fn same_content(&self, other: &Self) -> bool {
        self.kind == other.kind
    }
}

impl Signed<FileRecord> {
    /// Opens a record for `folder`, signed by its author, who may edit it.
    pub fn open_record(&self, membership: &Membership) -> Result<FileRecord> {
        let r = self.open()?;
        ensure!(self.signer == r.author, "record not signed by its author");
        ensure!(r.folder == membership.folder, "record for another folder");
        r.validate()?;
        ensure!(
            membership.can_edit(&r.author),
            "{:?} was changed by a member who may not change the folder",
            r.path
        );
        Ok(r)
    }
}

/// Which of two versions changed at the same time wins. The same answer on every device:
/// something beats a deletion, then the later change, then a fixed order.
pub fn pick<'a>(
    a: (&'a FileRecord, &Signed<FileRecord>),
    b: (&'a FileRecord, &Signed<FileRecord>),
) -> &'a FileRecord {
    let rank = |r: &FileRecord, s: &Signed<FileRecord>| {
        (
            !matches!(r.kind, RecordKind::Deleted),
            r.modified,
            *r.author.as_bytes(),
            s.digest(),
        )
    };
    if rank(a.0, a.1) >= rank(b.0, b.1) {
        a.0
    } else {
        b.0
    }
}

// ---------- messages ----------

/// Sent on the one control stream each connection has, in both directions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Message {
    /// First message: the folders the sender is in and the peer is a member of.
    Hello { folders: Vec<FolderState> },
    /// A newer membership, or an invitation when the receiver doesn't know the folder yet.
    Membership(Signed<Membership>),
    /// Send records after this point in your history (0: everything).
    Want {
        folder: FolderId,
        epoch: u64,
        after: u64,
    },
    Records {
        folder: FolderId,
        records: Vec<Signed<FileRecord>>,
        /// The sender's history position after these.
        through: u64,
    },
    /// The sender left the folder, or declined the invitation.
    Leave { folder: FolderId },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderState {
    pub folder: FolderId,
    pub membership_version: u64,
    /// Changes when the sender's history starts over; positions from before mean nothing.
    pub epoch: u64,
}

/// The first frame of every stream says what it is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Open {
    /// The one control stream, opened by whoever connected; [`Message`]s follow both ways.
    Control,
    Block(BlockRequest),
}

/// Asked on a stream of its own; answered by [`BlockResponse`] and the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockRequest {
    pub folder: FolderId,
    pub hash: Hash,
    pub len: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockResponse {
    /// `len` bytes follow.
    Found,
    NotFound,
}

/// Bound for a [`Message`] frame.
pub const MAX_MESSAGE: usize = MAX_FRAME;

pub fn check_block_request(r: &BlockRequest) -> Result<()> {
    if r.len == 0 || u64::from(r.len) > BLOCK_SIZE {
        bail!("bad block size");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SecretKey {
        SecretKey::generate()
    }

    fn vv(entries: &[(u64, u64)]) -> VersionVector {
        let mut v = VersionVector::default();
        for &(d, n) in entries {
            for _ in 0..n {
                v.bump(d);
            }
        }
        v
    }

    #[test]
    fn versions_compare() {
        let a = vv(&[(1, 2), (2, 1)]);
        assert_eq!(a.compare(&a), Relation::Equal);
        assert_eq!(a.compare(&vv(&[(1, 1), (2, 1)])), Relation::Newer);
        assert_eq!(vv(&[(1, 1)]).compare(&a), Relation::Older);
        assert_eq!(vv(&[(1, 3)]).compare(&a), Relation::Concurrent);
        let m = a.merge(&vv(&[(1, 3), (5, 1)]));
        assert_eq!(m, vv(&[(1, 3), (2, 1), (5, 1)]));
        assert_eq!(m.compare(&a), Relation::Newer);
    }

    fn membership(owner: &SecretKey, others: &[(&SecretKey, bool)]) -> Membership {
        Membership {
            folder: FolderId([7; 16]),
            name: "Photos".into(),
            owner: owner.public(),
            version: 1,
            members: others
                .iter()
                .map(|(k, e)| Member {
                    device: k.public(),
                    can_edit: *e,
                })
                .collect(),
        }
    }

    fn record(author: &SecretKey, path: &str, modified: u64) -> FileRecord {
        FileRecord {
            folder: FolderId([7; 16]),
            path: path.into(),
            version: vv(&[(short_id(&author.public()), 1)]),
            kind: RecordKind::File {
                size: 3,
                executable: false,
                blocks: vec![[1; 32]],
            },
            modified,
            author: author.public(),
        }
    }

    #[test]
    fn only_the_owner_signs_membership() {
        let (owner, b) = (key(), key());
        let m = membership(&owner, &[(&b, true)]);
        assert_eq!(
            Signed::sign(&m, &owner).unwrap().open_membership().unwrap(),
            m
        );
        assert!(Signed::sign(&m, &b).unwrap().open_membership().is_err());
    }

    #[test]
    fn records_need_their_author_and_edit_rights() {
        let (owner, editor, reader, stranger) = (key(), key(), key(), key());
        let m = membership(&owner, &[(&editor, true), (&reader, false)]);
        let ok = Signed::sign(&record(&editor, "a.txt", 1), &editor).unwrap();
        assert_eq!(ok.open_record(&m).unwrap().path, "a.txt");
        for k in [&reader, &stranger] {
            let r = Signed::sign(&record(k, "a.txt", 1), k).unwrap();
            assert!(r.open_record(&m).is_err());
        }
        // Passing someone else's record off as your own doesn't work, nor does altering it.
        let forged = Signed::sign(&record(&editor, "a.txt", 1), &reader).unwrap();
        assert!(forged.open_record(&m).is_err());
        let mut altered = ok.clone();
        let last = altered.bytes.len() - 1;
        altered.bytes[last] ^= 1;
        assert!(altered.open_record(&m).is_err());
        // A membership signature isn't a record signature.
        let wrong: Signed<FileRecord> = Signed {
            bytes: Signed::sign(&m, &owner).unwrap().bytes,
            signer: owner.public(),
            signature: Signed::sign(&m, &owner).unwrap().signature,
            _kind: std::marker::PhantomData,
        };
        assert!(wrong.open_record(&m).is_err());
    }

    #[test]
    fn bad_paths_are_refused() {
        for p in [
            "",
            "/etc/passwd",
            "a/../b",
            "..",
            "a//b",
            "C:x",
            "a\\b",
            "con.txt",
            "x/",
            ".swarmshare-versions/a",
            ".SwarmShare-Versions",
            "d/.swarmshare-tmp-1",
        ] {
            assert!(validate_path(p).is_err(), "{p:?}");
        }
        for p in ["a", "a b/c.txt", "é/ü", ".hidden", "x/.swarmshare-versions"] {
            assert!(validate_path(p).is_ok(), "{p:?}");
        }
    }

    #[test]
    fn sizes_must_match_blocks() {
        let k = key();
        let mut r = record(&k, "a", 1);
        r.kind = RecordKind::File {
            size: BLOCK_SIZE + 1,
            executable: false,
            blocks: vec![[0; 32]],
        };
        assert!(r.validate().is_err());
        r.kind = RecordKind::File {
            size: 0,
            executable: false,
            blocks: vec![],
        };
        assert!(r.validate().is_ok());
    }

    #[test]
    fn everyone_picks_the_same_winner() {
        let (a, b) = (key(), key());
        let (ra, rb) = (record(&a, "x", 10), record(&b, "x", 20));
        let (sa, sb) = (
            Signed::sign(&ra, &a).unwrap(),
            Signed::sign(&rb, &b).unwrap(),
        );
        assert_eq!(pick((&ra, &sa), (&rb, &sb)), &rb);
        assert_eq!(pick((&rb, &sb), (&ra, &sa)), &rb);
        let mut gone = record(&b, "x", 99);
        gone.kind = RecordKind::Deleted;
        let sg = Signed::sign(&gone, &b).unwrap();
        assert_eq!(pick((&gone, &sg), (&ra, &sa)), &ra);
        // Same time: still one answer.
        let rc = record(&b, "x", 10);
        let sc = Signed::sign(&rc, &b).unwrap();
        assert_eq!(pick((&ra, &sa), (&rc, &sc)), pick((&rc, &sc), (&ra, &sa)));
    }
}
