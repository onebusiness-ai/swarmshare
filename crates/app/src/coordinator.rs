//! Client for the coordinator API, local registration state, and the contacts gate
//! that decides which peers this device will talk to.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use iroh::{PublicKey, SecretKey};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use swarmshare_proto::{
    ShareId,
    api::{
        API_PREFIX, AUTH_HEADER, AddContactRequest, AnnounceRequest, Contact, ContactsResponse,
        DeviceInfo, ErrorBody, MAX_DEVICE_NAME, MAX_OFFER_RECIPIENTS, Offer, OffersResponse,
        PeersResponse, RegisterRequest, SendOfferRequest, SendOfferResponse, ServerInfo,
        sign_request, validate_device_name,
    },
};
use tracing::{debug, warn};

/// Installs the process-wide TLS crypto provider used by the HTTP client.
///
/// We use *ring* (as iroh does) because it cross-compiles to every target without a C
/// toolchain. rustls deprecated it only to nudge towards post-quantum key exchange; this
/// connection carries no file data (that is end-to-end encrypted by iroh).
#[allow(deprecated)]
pub fn init_tls() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[derive(Clone)]
pub struct Coordinator {
    http: reqwest::Client,
    base: url::Url,
    key: SecretKey,
}

/// An error response from the coordinator.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.status.as_u16())
    }
}

impl std::error::Error for ApiError {}

impl Coordinator {
    pub fn new(base: &str, key: SecretKey) -> Result<Self> {
        init_tls();
        let mut base =
            url::Url::parse(base).with_context(|| format!("invalid coordinator URL {base:?}"))?;
        base.set_path("");
        let http = reqwest::Client::builder()
            .user_agent(concat!("swarmshare/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self { http, base, key })
    }

    pub fn url(&self) -> &str {
        self.base.as_str().trim_end_matches('/')
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<reqwest::Response> {
        let path = format!("{API_PREFIX}{path}");
        let body = body.unwrap_or_default();
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let auth = sign_request(&self.key, method.as_str(), &path, ts, &body);
        let url = self.base.join(&path)?;
        let mut req = self.http.request(method, url).header(AUTH_HEADER, auth);
        if !body.is_empty() {
            req = req
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body);
        }
        let res = req
            .send()
            .await
            .with_context(|| format!("cannot reach coordinator at {}", self.url()))?;
        if res.status().is_success() {
            return Ok(res);
        }
        let status = res.status();
        let message = match res.json::<ErrorBody>().await {
            Ok(e) => e.error,
            Err(_) => status.canonical_reason().unwrap_or("error").to_string(),
        };
        Err(ApiError { status, message }.into())
    }

    async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<T> {
        let body = body.map(serde_json::to_vec).transpose()?;
        Ok(self.send(method, path, body).await?.json().await?)
    }

    pub async fn info(&self) -> Result<ServerInfo> {
        self.json(Method::GET, "/info", None::<&()>).await
    }

    pub async fn register(&self, name: &str, token: Option<String>) -> Result<DeviceInfo> {
        let req = RegisterRequest {
            name: name.to_owned(),
            token,
        };
        self.json(Method::POST, "/register", Some(&req)).await
    }

    pub async fn me(&self) -> Result<DeviceInfo> {
        self.json(Method::GET, "/me", None::<&()>).await
    }

    pub async fn contacts(&self) -> Result<ContactsResponse> {
        self.json(Method::GET, "/contacts", None::<&()>).await
    }

    pub async fn add_contact(&self, device_id: &str) -> Result<Contact> {
        let req = AddContactRequest {
            device_id: device_id.to_owned(),
        };
        self.json(Method::POST, "/contacts", Some(&req)).await
    }

    pub async fn remove_contact(&self, device_id: &str) -> Result<()> {
        let id = swarmshare_proto::api::normalize_device_id(device_id)
            .context("that doesn't look like a Device ID")?;
        self.send(Method::DELETE, &format!("/contacts/{id}"), None)
            .await?;
        Ok(())
    }

    /// Puts an offer for `ticket` in the inboxes of the given contacts.
    /// Any number of recipients: the coordinator limits each request, so large groups are
    /// sent in several.
    pub async fn send_offer(&self, req: &SendOfferRequest) -> Result<SendOfferResponse> {
        let mut all = SendOfferResponse {
            delivered: Vec::new(),
            not_delivered: Vec::new(),
        };
        for to in req.to.chunks(MAX_OFFER_RECIPIENTS) {
            let part = SendOfferRequest {
                to: to.to_vec(),
                ..req.clone()
            };
            let res: SendOfferResponse = self.json(Method::POST, "/offers", Some(&part)).await?;
            all.delivered.extend(res.delivered);
            all.not_delivered.extend(res.not_delivered);
        }
        Ok(all)
    }

    /// Offers waiting for this device.
    pub async fn offers(&self) -> Result<Vec<Offer>> {
        let res: OffersResponse = self.json(Method::GET, "/offers", None::<&()>).await?;
        Ok(res.offers)
    }

    /// Dismisses an offer (as its recipient) or withdraws it (as its sender).
    pub async fn delete_offer(&self, id: &str) -> Result<()> {
        anyhow::ensure!(
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid offer id"
        );
        self.send(Method::DELETE, &format!("/offers/{id}"), None)
            .await?;
        Ok(())
    }

    /// Whether contacts may see when this device is online.
    pub async fn set_presence(&self, visible: bool) -> Result<()> {
        let body = serde_json::to_vec(&swarmshare_proto::api::PresenceRequest { visible })?;
        self.send(Method::POST, "/presence", Some(body)).await?;
        Ok(())
    }

    pub async fn announce(&self, share: ShareId, complete: bool) -> Result<()> {
        let body = serde_json::to_vec(&AnnounceRequest { share, complete })?;
        self.send(Method::POST, "/announce", Some(body)).await?;
        Ok(())
    }

    #[allow(dead_code)] // used by the swarm downloader in Phase 4
    pub async fn peers(&self, share: ShareId) -> Result<PeersResponse> {
        self.json(Method::GET, &format!("/peers/{share}"), None::<&()>)
            .await
    }
}

/// What this device remembers about its registration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    pub coordinator: String,
    pub device_id: String,
    pub name: String,
    pub relay_url: Option<String>,
}

impl Registration {
    fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("registration.json")
    }

    pub fn load(data_dir: &Path) -> Result<Option<Self>> {
        match std::fs::read(Self::path(data_dir)) {
            Ok(bytes) => Ok(Some(
                serde_json::from_slice(&bytes).context("registration.json is corrupted")?,
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        write_atomic(&Self::path(data_dir), &serde_json::to_vec_pretty(self)?)
    }
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn contacts_cache(data_dir: &Path) -> PathBuf {
    data_dir.join("contacts.json")
}

/// Fetches contacts, caching them so transfers keep working while the coordinator is down.
pub async fn fetch_contacts(coord: &Coordinator, data_dir: &Path) -> Result<ContactsResponse> {
    match coord.contacts().await {
        Ok(contacts) => {
            if let Err(e) = write_atomic(&contacts_cache(data_dir), &serde_json::to_vec(&contacts)?)
            {
                warn!("could not cache contacts: {e:#}");
            }
            Ok(contacts)
        }
        Err(e) if e.downcast_ref::<ApiError>().is_some() => Err(e),
        Err(e) => {
            let cached = std::fs::read(contacts_cache(data_dir))
                .ok()
                .and_then(|b| serde_json::from_slice::<ContactsResponse>(&b).ok());
            match cached {
                Some(c) => {
                    warn!("coordinator unreachable, using cached contacts: {e:#}");
                    Ok(c)
                }
                None => Err(e),
            }
        }
    }
}

/// Decides which remote devices this device will exchange data with.
#[derive(Clone, Debug)]
pub enum Gate {
    /// No restrictions (development / `--open`).
    Open,
    /// Only mutual contacts.
    Contacts(Arc<RwLock<HashSet<PublicKey>>>),
}

impl Gate {
    pub fn contacts(ids: impl IntoIterator<Item = PublicKey>) -> Self {
        Self::Contacts(Arc::new(RwLock::new(ids.into_iter().collect())))
    }

    pub fn allows(&self, peer: &PublicKey) -> bool {
        match self {
            Gate::Open => true,
            Gate::Contacts(set) => set.read().map(|s| s.contains(peer)).unwrap_or(false),
        }
    }

    pub fn replace(&self, ids: impl IntoIterator<Item = PublicKey>) {
        if let Gate::Contacts(set) = self
            && let Ok(mut s) = set.write()
        {
            *s = ids.into_iter().collect();
        }
    }

    /// Keeps the allowlist in sync with the coordinator, so removing a contact takes
    /// effect on running transfers within `every`.
    pub fn spawn_refresh(
        &self,
        coord: Coordinator,
        data_dir: PathBuf,
        every: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let gate = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                match fetch_contacts(&coord, &data_dir).await {
                    Ok(c) => gate.replace(c.mutual_endpoints()),
                    Err(e) => debug!("contact refresh failed: {e:#}"),
                }
            }
        })
    }
}

/// Fails with a helpful message when the device has not registered yet.
/// This device's registration. The first run registers automatically: the coordinator
/// assigns a unique Device ID and the computer's name is used as the device name.
pub async fn ensure_registered(
    coordinator: &str,
    token: Option<String>,
    data_dir: &Path,
    key: &SecretKey,
    announce: bool,
) -> Result<Registration> {
    if let Some(reg) = Registration::load(data_dir)? {
        return Ok(reg);
    }
    let coord = Coordinator::new(coordinator, key.clone())?;
    let info = coord
        .info()
        .await
        .with_context(|| format!("could not reach {} to set up this device", coord.url()))?;
    if info.registration_token_required && token.is_none() {
        bail!(
            "{} only accepts invited devices: set SWARMSHARE_REGISTRATION_TOKEN and try again",
            coord.url()
        );
    }
    let device = coord.register(&default_device_name(), token).await?;
    let reg = Registration {
        coordinator: coord.url().to_owned(),
        device_id: device.device_id,
        name: device.name,
        relay_url: info.relay_url,
    };
    reg.save(data_dir)?;
    if announce {
        eprintln!(
            "Set up this device as \"{}\". Your Device ID is {} (rename with: swarmshare rename <name>)\n",
            reg.name, reg.device_id
        );
    }
    Ok(reg)
}

/// A readable name for this computer, e.g. "Alex's MacBook Pro" or "DESKTOP-4F2K".
pub fn default_device_name() -> String {
    let run = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
    };
    let mut candidates: Vec<Option<String>> = Vec::new();
    if cfg!(target_os = "macos") {
        candidates.push(run("scutil", &["--get", "ComputerName"]));
    }
    candidates.push(std::env::var("COMPUTERNAME").ok());
    candidates.push(std::env::var("HOSTNAME").ok());
    candidates
        .push(run("hostname", &[]).map(|h| h.split('.').next().unwrap_or_default().to_owned()));
    candidates
        .into_iter()
        .flatten()
        .map(|n| clean_device_name(&n))
        .find(|n| validate_device_name(n).is_ok())
        .unwrap_or_else(|| "My device".into())
}

fn clean_device_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control())
        .take(MAX_DEVICE_NAME)
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_allows_only_listed_contacts() {
        let a = SecretKey::generate().public();
        let b = SecretKey::generate().public();
        let gate = Gate::contacts([a]);
        assert!(gate.allows(&a));
        assert!(!gate.allows(&b));
        gate.replace([b]);
        assert!(!gate.allows(&a) && gate.allows(&b));
        assert!(Gate::Open.allows(&a));
    }

    #[test]
    fn registration_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Registration::load(dir.path()).unwrap().is_none());
        let r = Registration {
            coordinator: "https://example.com".into(),
            device_id: "K7Q2-9XMA-3FDP".into(),
            name: "Laptop".into(),
            relay_url: None,
        };
        r.save(dir.path()).unwrap();
        assert_eq!(Registration::load(dir.path()).unwrap(), Some(r));
    }
}
