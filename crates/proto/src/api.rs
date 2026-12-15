//! Coordinator HTTP API: request/response types, Device IDs, and request signing.
//!
//! Every authenticated request carries an [`AUTH_HEADER`] of the form
//! `<endpoint_id>.<unix_seconds>.<signature_hex>`, where the signature is the device's
//! Ed25519 signature over [`auth_message`]. The device key is the same key that
//! identifies it on the P2P network, so no passwords or sessions exist.

use anyhow::{Context, Result, bail, ensure};
use iroh_base::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};

use crate::ShareId;

pub const API_PREFIX: &str = "/api/v1";
pub const AUTH_HEADER: &str = "x-swarmshare-auth";
/// How far a request timestamp may differ from the server clock.
pub const AUTH_MAX_SKEW_SECS: u64 = 300;
pub const DEFAULT_COORDINATOR: &str = "https://swarmshare.onebusiness.ai";
pub const MAX_DEVICE_NAME: usize = 64;

/// The bytes a device signs to authenticate one HTTP request.
pub fn auth_message(method: &str, path_and_query: &str, timestamp: u64, body: &[u8]) -> Vec<u8> {
    format!(
        "swarmshare-auth-v1\n{}\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        path_and_query,
        timestamp,
        blake3::hash(body).to_hex()
    )
    .into_bytes()
}

/// Builds the [`AUTH_HEADER`] value for a request.
pub fn sign_request(
    key: &SecretKey,
    method: &str,
    path_and_query: &str,
    timestamp: u64,
    body: &[u8],
) -> String {
    let sig = key.sign(&auth_message(method, path_and_query, timestamp, body));
    format!(
        "{}.{}.{}",
        key.public(),
        timestamp,
        data_encoding::HEXLOWER.encode(&sig.to_bytes())
    )
}

/// Checks an [`AUTH_HEADER`] value and returns the authenticated device key.
pub fn verify_request(
    header: &str,
    method: &str,
    path_and_query: &str,
    body: &[u8],
    now: u64,
) -> Result<PublicKey> {
    let mut parts = header.trim().splitn(3, '.');
    let (Some(id), Some(ts), Some(sig)) = (parts.next(), parts.next(), parts.next()) else {
        bail!("malformed auth header");
    };
    let key: PublicKey = id.parse().context("invalid endpoint id")?;
    let ts: u64 = ts.parse().context("invalid timestamp")?;
    ensure!(
        now.abs_diff(ts) <= AUTH_MAX_SKEW_SECS,
        "request timestamp outside allowed window (check the device clock)"
    );
    let sig = data_encoding::HEXLOWER_PERMISSIVE
        .decode(sig.as_bytes())
        .context("signature is not hex")?;
    let sig: [u8; Signature::LENGTH] = sig.try_into().ok().context("signature has wrong length")?;
    key.verify(
        &auth_message(method, path_and_query, ts, body),
        &Signature::from_bytes(&sig),
    )
    .ok()
    .context("bad signature")?;
    Ok(key)
}

/// Crockford base32 alphabet (no I, L, O, U).
const DEVICE_ID_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const DEVICE_ID_LEN: usize = 12;

/// Formats 60 random bits as a Device ID like `K7Q2-9XMA-3FDP`.
pub fn device_id_from_bits(bits: u64) -> String {
    let mut out = String::with_capacity(DEVICE_ID_LEN + 2);
    for i in 0..DEVICE_ID_LEN {
        if i > 0 && i % 4 == 0 {
            out.push('-');
        }
        let idx = (bits >> (5 * (DEVICE_ID_LEN - 1 - i))) & 0x1F;
        out.push(DEVICE_ID_ALPHABET[idx as usize] as char);
    }
    out
}

/// Normalizes user input to canonical Device ID form, forgiving case, separators and
/// look-alike characters (O→0, I/L→1). Returns `None` if it can't be a Device ID.
pub fn normalize_device_id(input: &str) -> Option<String> {
    let mut chars = String::with_capacity(DEVICE_ID_LEN);
    for c in input.chars() {
        let c = match c.to_ascii_uppercase() {
            '-' | ' ' | '_' => continue,
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        };
        if !DEVICE_ID_ALPHABET.contains(&(c as u8)) || !c.is_ascii() {
            return None;
        }
        chars.push(c);
    }
    if chars.len() != DEVICE_ID_LEN {
        return None;
    }
    Some(
        chars
            .as_bytes()
            .chunks(4)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join("-"),
    )
}

/// Device names are shown to contacts; keep them short and printable.
pub fn validate_device_name(name: &str) -> Result<()> {
    let name = name.trim();
    ensure!(!name.is_empty(), "device name is empty");
    ensure!(
        name.chars().count() <= MAX_DEVICE_NAME,
        "device name is longer than {MAX_DEVICE_NAME} characters"
    );
    ensure!(
        !name.chars().any(char::is_control),
        "device name contains control characters"
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub version: String,
    /// Relay clients should use, if the coordinator runs one.
    pub relay_url: Option<String>,
    /// Whether registration needs a token.
    pub registration_token_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// `POST /presence`: whether contacts may see when this device is online. A device that hides
/// its own presence doesn't see its contacts' either. Coordinators before 1.0 don't have it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceRequest {
    pub visible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub device_id: String,
    pub name: String,
    pub endpoint_id: PublicKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddContactRequest {
    pub device_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactState {
    /// Both devices added each other: they can see each other and transfer.
    Mutual,
    /// I added them; waiting for them to add me back.
    Outgoing,
    /// They added me; I haven't added them back.
    Incoming,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    pub device_id: String,
    pub state: ContactState,
    /// Hidden for outgoing requests until they add you back.
    pub name: Option<String>,
    /// Only revealed for mutual contacts.
    pub endpoint_id: Option<PublicKey>,
    /// Unix seconds: when the two devices connected, or when a pending request was made.
    /// Missing from coordinators older than 0.4.
    #[serde(default)]
    pub created_at: Option<u64>,
    /// Unix seconds: when the contact's device last reached the coordinator (a running app
    /// does every few seconds). Only for mutual contacts; missing from coordinators older
    /// than 0.10.3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactsResponse {
    pub contacts: Vec<Contact>,
}

impl ContactsResponse {
    pub fn mutual_endpoints(&self) -> impl Iterator<Item = PublicKey> + '_ {
        self.contacts
            .iter()
            .filter(|c| c.state == ContactState::Mutual)
            .filter_map(|c| c.endpoint_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnounceRequest {
    pub share: ShareId,
    /// True when this device holds the complete share.
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    pub device_id: String,
    pub endpoint_id: PublicKey,
    pub complete: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeersResponse {
    pub peers: Vec<Peer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
}

/// Most devices one offer can be addressed to.
pub const MAX_OFFER_RECIPIENTS: usize = 50;
/// Longest ticket the coordinator stores (tickets carry a few addresses; ~300 bytes is typical).
pub const MAX_TICKET_LEN: usize = 4096;
/// How long an unanswered offer stays in the recipient's inbox.
pub const OFFER_TTL_SECS: u64 = 7 * 24 * 3600;

/// "I'm sharing this file with you": delivered to the inboxes of mutual contacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendOfferRequest {
    /// Device IDs of the recipients. Only mutual contacts receive the offer.
    pub to: Vec<String>,
    /// The ticket (`ss1...`) the recipients download with. Its provider must be the sender.
    pub ticket: String,
    pub name: String,
    pub size: u64,
    /// For a folder: how many files are in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendOfferResponse {
    /// Device IDs the offer was delivered to.
    pub delivered: Vec<String>,
    /// Device IDs that are not (or no longer) mutual contacts.
    pub not_delivered: Vec<String>,
}

/// An offer waiting in this device's inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub id: String,
    pub from_device_id: String,
    pub from_name: String,
    pub ticket: String,
    pub name: String,
    pub size: u64,
    /// For a folder: how many files are in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<u32>,
    /// Unix seconds.
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OffersResponse {
    pub offers: Vec<Offer>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_verify_roundtrip() {
        let key = SecretKey::generate();
        let h = sign_request(&key, "post", "/api/v1/contacts", 1000, b"{}");
        assert_eq!(
            verify_request(&h, "POST", "/api/v1/contacts", b"{}", 1100).unwrap(),
            key.public()
        );
    }

    #[test]
    fn verify_rejects_tampering_and_skew() {
        let key = SecretKey::generate();
        let h = sign_request(&key, "POST", "/api/v1/contacts", 1000, b"{}");
        assert!(
            verify_request(&h, "POST", "/api/v1/contacts", b"{\"x\":1}", 1000).is_err(),
            "body"
        );
        assert!(
            verify_request(&h, "POST", "/api/v1/other", b"{}", 1000).is_err(),
            "path"
        );
        assert!(
            verify_request(&h, "DELETE", "/api/v1/contacts", b"{}", 1000).is_err(),
            "method"
        );
        assert!(
            verify_request(
                &h,
                "POST",
                "/api/v1/contacts",
                b"{}",
                1000 + AUTH_MAX_SKEW_SECS + 1
            )
            .is_err(),
            "skew"
        );
        let other = SecretKey::generate();
        let forged = h.replacen(&key.public().to_string(), &other.public().to_string(), 1);
        assert!(
            verify_request(&forged, "POST", "/api/v1/contacts", b"{}", 1000).is_err(),
            "key swap"
        );
        assert!(verify_request("garbage", "POST", "/", b"", 0).is_err());
    }

    #[test]
    fn device_ids_format_and_normalize() {
        let id = device_id_from_bits(0x0FFF_FFFF_FFFF_FFFF);
        assert_eq!(id, "ZZZZ-ZZZZ-ZZZZ");
        assert_eq!(device_id_from_bits(0), "0000-0000-0000");
        assert_eq!(
            normalize_device_id("k7q2 9xma 3fdp").as_deref(),
            Some("K7Q2-9XMA-3FDP")
        );
        assert_eq!(
            normalize_device_id("K7Q2-9XMA-3FDP").as_deref(),
            Some("K7Q2-9XMA-3FDP")
        );
        assert_eq!(
            normalize_device_id("O1IL-0000-0000").as_deref(),
            Some("0111-0000-0000")
        );
        assert_eq!(normalize_device_id("K7Q2-9XMA-3FD"), None);
        assert_eq!(normalize_device_id("K7Q2-9XMA-3FDU"), None);
        assert_eq!(normalize_device_id("K7Q2-9XMA-3FDPX"), None);
    }

    #[test]
    fn share_id_json_is_hex() {
        let id = ShareId([0xAB; 32]);
        let json = serde_json::to_string(&AnnounceRequest {
            share: id,
            complete: true,
        })
        .unwrap();
        assert!(json.contains(&"ab".repeat(32)), "{json}");
        let back: AnnounceRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.share, id);
    }

    #[test]
    fn device_names() {
        validate_device_name("Alex's MacBook").unwrap();
        assert!(validate_device_name("  ").is_err());
        assert!(validate_device_name(&"x".repeat(65)).is_err());
        assert!(validate_device_name("bad\nname").is_err());
    }
}
