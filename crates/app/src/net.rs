//! Endpoint setup, device identity and framed stream helpers.

use std::{fs, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use iroh::{
    Endpoint, RelayMap, RelayMode, RelayUrl, SecretKey,
    endpoint::{Connection, RecvStream, SendStream, presets},
};
use serde::{Serialize, de::DeserializeOwned};
use swarmshare_proto::{decode_frame, encode_frame};
use tracing::debug;

/// Loads the device key from `data_dir/device.key`, creating it on first run.
pub fn load_or_create_key(data_dir: &Path) -> Result<SecretKey> {
    let path = data_dir.join("device.key");
    if path.exists() {
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let bytes = data_encoding::HEXLOWER
            .decode(text.trim().as_bytes())
            .context("device.key is not valid hex")?;
        let bytes: [u8; 32] = bytes
            .try_into()
            .ok()
            .context("device.key has wrong length")?;
        return Ok(SecretKey::from_bytes(&bytes));
    }
    fs::create_dir_all(data_dir).with_context(|| format!("creating {}", data_dir.display()))?;
    let key = SecretKey::generate();
    write_private(
        &path,
        data_encoding::HEXLOWER.encode(&key.to_bytes()).as_bytes(),
    )?;
    debug!(path = %path.display(), "generated new device key");
    Ok(key)
}

fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(contents)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    fs::write(path, contents)?;
    Ok(())
}

pub async fn bind(key: SecretKey, relay: Option<RelayUrl>) -> Result<Endpoint> {
    let mut builder = Endpoint::builder(presets::N0).secret_key(key);
    if let Some(url) = relay {
        builder = builder.relay_mode(RelayMode::Custom(RelayMap::from_iter([url])));
    }
    // Developer tool: behave like a device whose network allows no direct connections.
    #[cfg(feature = "dev-screenshot")]
    if std::env::var_os("SWARMSHARE_DEV_RELAY_ONLY").is_some() {
        builder = builder.clear_ip_transports();
    }
    let endpoint = builder.bind().await.context("failed to bind endpoint")?;
    Ok(endpoint)
}

/// Waits until the endpoint is reachable via its relay, but not forever (e.g. offline LAN use).
pub async fn wait_online(endpoint: &Endpoint, max: Duration) {
    if tokio::time::timeout(max, endpoint.online()).await.is_err() {
        tracing::warn!(
            "relay not reachable after {max:?}; ticket will only contain direct addresses"
        );
    }
}

pub async fn write_frame<T: Serialize>(send: &mut SendStream, value: &T) -> Result<()> {
    send.write_all(&encode_frame(value)?).await?;
    Ok(())
}

pub async fn read_frame<T: DeserializeOwned>(recv: &mut RecvStream, max_len: usize) -> Result<T> {
    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    ensure!(len <= max_len, "peer sent oversized frame ({len} bytes)");
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body).await?;
    decode_frame(&body)
}

/// How a connection's data travels right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Straight between the two devices.
    Direct,
    /// Through the relay server, which forwards the encrypted packets and keeps nothing.
    Relay,
}

pub fn route(conn: &Connection) -> Option<Route> {
    conn.paths().iter().find(|p| p.is_selected()).map(|p| {
        if p.is_relay() {
            Route::Relay
        } else {
            Route::Direct
        }
    })
}

/// Human-readable description of the connection's current network path.
pub fn describe_path(conn: &Connection) -> String {
    match conn.paths().iter().find(|p| p.is_selected()) {
        Some(p) if p.is_relay() => format!("relayed via {:?} (rtt {:?})", p.remote_addr(), p.rtt()),
        Some(p) => format!("direct to {:?} (rtt {:?})", p.remote_addr(), p.rtt()),
        None => "no path selected".to_string(),
    }
}

/// Logs the connection path whenever it changes (e.g. relay → direct after hole punching).
pub fn spawn_path_logger(conn: Connection) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last = String::new();
        loop {
            let kind = conn
                .paths()
                .iter()
                .find(|p| p.is_selected())
                .map(|p| if p.is_relay() { "relay" } else { "direct" })
                .unwrap_or("none")
                .to_string();
            if kind != last {
                eprintln!(
                    "\nconnection to {}: {}",
                    conn.remote_id().fmt_short(),
                    describe_path(&conn)
                );
                last = kind;
            }
            tokio::select! {
                _ = conn.closed() => break,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    })
}
