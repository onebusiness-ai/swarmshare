//! Wire types shared by the swarmshare client and coordinator.
//!
//! Phase 0 scope: a single-file share described by a [`Manifest`], addressed by a
//! [`ShareId`] (BLAKE3 of the encoded manifest), and fetched chunk by chunk with
//! [`Request`] messages over QUIC streams.
//!
//! The [`api`] module holds the coordinator's HTTP API types and request signing.

pub mod api;
pub mod chat;
pub mod folder;
pub mod release;
pub mod screen;
pub mod sync;

use std::{fmt, str::FromStr};

use anyhow::{Context, Result, bail, ensure};
use iroh_base::EndpointAddr;
use serde::{Deserialize, Serialize};

/// ALPN for the peer-to-peer transfer protocol. Bump the suffix on breaking changes.
pub const ALPN: &[u8] = b"swarmshare/transfer/0";

/// Default chunk size: 1 MiB.
pub const DEFAULT_CHUNK_SIZE: u32 = 1024 * 1024;

/// Upper bound on any control message (requests, manifest frames).
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

/// Hard limit on chunk size a peer may announce.
pub const MAX_CHUNK_SIZE: u32 = 16 * 1024 * 1024;

pub type Hash = [u8; 32];

/// Content address of a share: BLAKE3 of the postcard-encoded [`Manifest`].
///
/// Serialized as raw bytes in binary formats and as a hex string in JSON.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShareId(pub Hash);

impl FromStr for ShareId {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let bytes = data_encoding::HEXLOWER_PERMISSIVE
            .decode(s.as_bytes())
            .context("share id is not hex")?;
        Ok(Self(
            bytes.try_into().ok().context("share id must be 32 bytes")?,
        ))
    }
}

impl Serialize for ShareId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        if s.is_human_readable() {
            s.serialize_str(&self.to_string())
        } else {
            self.0.serialize(s)
        }
    }
}

impl<'de> Deserialize<'de> for ShareId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        if d.is_human_readable() {
            let s = String::deserialize(d)?;
            s.parse().map_err(serde::de::Error::custom)
        } else {
            Hash::deserialize(d).map(Self)
        }
    }
}

impl fmt::Display for ShareId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&data_encoding::HEXLOWER.encode(&self.0))
    }
}

impl fmt::Debug for ShareId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ShareId({self})")
    }
}

/// Describes one shared file or folder and the BLAKE3 hash of each of its chunks.
///
/// `version` tells them apart: [`Manifest::VERSION`] is a file, which every release can
/// receive, and [`Manifest::FOLDER_VERSION`] a folder (since 0.5), which older releases
/// refuse cleanly. See [`folder`] for what is different.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u16,
    /// File or folder name only, no directories. Validated with [`Manifest::validate`].
    pub name: String,
    pub size: u64,
    pub chunk_size: u32,
    /// The chunks of the data. Folders have one more: the encoded
    /// [`FileList`](folder::FileList), whose length isn't part of `size`.
    pub chunks: Vec<Hash>,
}

impl Manifest {
    pub const VERSION: u16 = 1;
    pub const FOLDER_VERSION: u16 = 2;

    pub fn is_folder(&self) -> bool {
        self.version == Self::FOLDER_VERSION
    }

    /// The hashes of the data chunks, leaving out a folder's file list.
    pub fn data_chunks(&self) -> &[Hash] {
        &self.chunks[..Self::chunk_count(self.size, self.chunk_size) as usize]
    }

    /// Index and hash of a folder's file list.
    pub fn list_chunk(&self) -> Option<(u64, Hash)> {
        let hash = *self.chunks.last().filter(|_| self.is_folder())?;
        Some((self.chunks.len() as u64 - 1, hash))
    }

    pub fn id(&self) -> ShareId {
        ShareId(*blake3::hash(&self.encode()).as_bytes())
    }

    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("manifest serialization cannot fail")
    }

    pub fn chunk_count(size: u64, chunk_size: u32) -> u64 {
        size.div_ceil(chunk_size as u64)
    }

    /// Byte length of chunk `index`.
    pub fn chunk_len(&self, index: u64) -> u64 {
        let start = index * self.chunk_size as u64;
        (self.size - start).min(self.chunk_size as u64)
    }

    /// Rejects manifests that are inconsistent or would be unsafe to write to disk.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == Self::VERSION || self.is_folder(),
            "it was sent by a newer version of SwarmShare; update to receive it"
        );
        ensure!(
            self.chunk_size > 0 && self.chunk_size <= MAX_CHUNK_SIZE,
            "invalid chunk size {}",
            self.chunk_size
        );
        ensure!(
            self.chunks.len() as u64
                == Self::chunk_count(self.size, self.chunk_size) + u64::from(self.is_folder()),
            "chunk count does not match file size"
        );
        validate_file_name(&self.name)
    }
}

/// A file name that is safe to create inside a download directory on every OS.
pub fn validate_file_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name.len() <= 255,
        "invalid file name length"
    );
    ensure!(name != "." && name != "..", "invalid file name {name:?}");
    if let Some(c) = name.chars().find(|c| {
        matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control()
    }) {
        bail!("file name {name:?} contains forbidden character {c:?}");
    }
    ensure!(
        !name.ends_with(['.', ' ']),
        "file name {name:?} ends with dot or space"
    );
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    const RESERVED: &[&str] = &["CON", "PRN", "AUX", "NUL"];
    let reserved = RESERVED.contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    ensure!(!reserved, "file name {name:?} is reserved on Windows");
    Ok(())
}

/// Everything a receiver needs to fetch a share: who to dial and what to ask for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    pub provider: EndpointAddr,
    pub share: ShareId,
}

impl Ticket {
    const PREFIX: &'static str = "ss1";
}

impl fmt::Display for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes = postcard::to_stdvec(self).map_err(|_| fmt::Error)?;
        write!(
            f,
            "{}{}",
            Self::PREFIX,
            data_encoding::BASE32_NOPAD
                .encode(&bytes)
                .to_ascii_lowercase()
        )
    }
}

impl FromStr for Ticket {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let body = s
            .trim()
            .strip_prefix(Self::PREFIX)
            .context("not a swarmshare ticket (expected 'ss1' prefix)")?;
        let bytes = data_encoding::BASE32_NOPAD
            .decode(body.to_ascii_uppercase().as_bytes())
            .context("ticket is not valid base32")?;
        postcard::from_bytes(&bytes).context("ticket is corrupted")
    }
}

/// Requests sent by a downloader, one per bidirectional stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Responds with a [`Response`] frame followed by nothing.
    GetManifest { share: ShareId },
    /// Responds with a [`Response`] frame followed by the raw chunk bytes.
    GetChunk { share: ShareId, index: u64 },
    /// Which chunks the provider holds: [`Response::Have`]. Added in 0.8; older providers
    /// fail the stream, and only ever serve complete shares.
    GetHave { share: ShareId },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Manifest(Manifest),
    /// Raw chunk bytes of the given length follow this frame on the stream.
    Chunk {
        len: u64,
    },
    NotFound,
    Error(String),
    /// One bit per data chunk, lowest bit of the first byte first (see [`have_bits`]).
    Have(Vec<u8>),
}

/// Packs which chunks are held into bits, for [`Response::Have`].
pub fn have_bits(have: impl IntoIterator<Item = bool>) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, h) in have.into_iter().enumerate() {
        if i % 8 == 0 {
            out.push(0);
        }
        if h {
            *out.last_mut().expect("pushed") |= 1 << (i % 8);
        }
    }
    out
}

/// Unpacks [`have_bits`] for a share with `chunks` data chunks.
pub fn have_from_bits(bits: &[u8], chunks: usize) -> Result<Vec<bool>> {
    ensure!(
        bits.len() == chunks.div_ceil(8),
        "wrong number of chunk bits"
    );
    Ok((0..chunks)
        .map(|i| bits[i / 8] & (1 << (i % 8)) != 0)
        .collect())
}

/// Encodes a value as a `u32` big-endian length prefix followed by postcard bytes.
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let body = postcard::to_stdvec(value)?;
    ensure!(body.len() <= MAX_FRAME, "frame too large");
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Decodes the body of a frame whose length prefix has already been read.
pub fn decode_frame<'a, T: Deserialize<'a>>(body: &'a [u8]) -> Result<T> {
    postcard::from_bytes(body).context("malformed frame")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn have_bits_round_trip() {
        let have = [
            true, false, true, true, false, false, false, true, true, false,
        ];
        let bits = have_bits(have);
        assert_eq!(bits.len(), 2);
        assert_eq!(have_from_bits(&bits, 10).unwrap(), have);
        assert!(have_from_bits(&bits, 17).is_err());
        assert!(have_bits([]).is_empty());
    }

    #[test]
    fn requests_from_older_apps_still_decode() {
        // 0.7 knows only the first two requests; their encoding must not change.
        let r = Request::GetChunk {
            share: ShareId([3; 32]),
            index: 5,
        };
        assert_eq!(postcard::to_stdvec(&r).unwrap()[0], 1);
        assert_eq!(
            postcard::to_stdvec(&Request::GetHave {
                share: ShareId([3; 32])
            })
            .unwrap()[0],
            2
        );
    }

    fn sample_manifest() -> Manifest {
        Manifest {
            version: Manifest::VERSION,
            name: "video.mp4".into(),
            size: 2 * DEFAULT_CHUNK_SIZE as u64 + 10,
            chunk_size: DEFAULT_CHUNK_SIZE,
            chunks: vec![[1; 32], [2; 32], [3; 32]],
        }
    }

    #[test]
    fn manifest_validates_and_has_stable_id() {
        let m = sample_manifest();
        m.validate().unwrap();
        assert_eq!(m.id(), m.clone().id());
        assert_eq!(m.chunk_len(2), 10);
        let mut other = m.clone();
        other.chunks[0] = [9; 32];
        assert_ne!(m.id(), other.id());
    }

    #[test]
    fn folder_manifests_end_with_the_file_list() {
        let mut m = sample_manifest();
        assert_eq!(m.list_chunk(), None);
        m.version = Manifest::FOLDER_VERSION;
        assert!(m.validate().is_err(), "file list missing");
        m.chunks.push([4; 32]);
        m.validate().unwrap();
        assert_eq!(m.data_chunks().len(), 3);
        assert_eq!(m.list_chunk(), Some((3, [4; 32])));
        m.version = 3;
        assert!(m.validate().is_err());
    }

    #[test]
    fn manifest_rejects_bad_chunk_count() {
        let mut m = sample_manifest();
        m.chunks.pop();
        assert!(m.validate().is_err());
    }

    #[test]
    fn rejects_unsafe_file_names() {
        for bad in [
            "", ".", "..", "../x", "a/b", "a\\b", "C:x", "CON", "con.txt", "COM1", "lpt9.log",
            "x.", "x ",
        ] {
            assert!(
                validate_file_name(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
        for good in [
            "report.pdf",
            "COMPANY.txt",
            "notes",
            "con-artist.md",
            "日本語.txt",
        ] {
            validate_file_name(good).unwrap();
        }
    }

    #[test]
    fn ticket_roundtrip() {
        let key = iroh_base::SecretKey::generate();
        let ticket = Ticket {
            provider: EndpointAddr::from(key.public()),
            share: sample_manifest().id(),
        };
        let s = ticket.to_string();
        assert!(s.starts_with("ss1"));
        assert_eq!(s.parse::<Ticket>().unwrap(), ticket);
        assert_eq!(
            s.to_uppercase()
                .replace("SS1", "ss1")
                .parse::<Ticket>()
                .unwrap(),
            ticket
        );
        assert!("ss1notbase32!".parse::<Ticket>().is_err());
    }
}
