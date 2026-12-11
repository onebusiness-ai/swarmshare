//! Serving side: answers manifest and chunk requests for shared files.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::Result;
use iroh::{
    EndpointId,
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
use swarmshare_proto::{Manifest, Request, Response, ShareId};
use tracing::{debug, info, warn};

use crate::{coordinator::Gate, fileio, net};

/// QUIC close code sent to devices that aren't mutual contacts.
pub const CLOSE_NOT_A_CONTACT: u32 = 403;

/// Requests are tiny; anything bigger is a misbehaving peer.
const MAX_REQUEST: usize = 4 * 1024;

/// Serves any number of shared files to mutual contacts over one endpoint.
#[derive(Debug, Clone)]
pub struct Provider {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    gate: Gate,
    shares: RwLock<HashMap<ShareId, Arc<Share>>>,
}

/// One shared file or folder, with counters for the UI.
#[derive(Debug)]
pub struct Share {
    pub id: ShareId,
    pub manifest: Manifest,
    store: fileio::Store,
    /// For a folder: the encoded file list.
    list: Option<Vec<u8>>,
    /// For a folder: how many files it has.
    pub files: Option<u32>,
    /// Links in a folder, which aren't sent.
    pub skipped: usize,
    /// Bytes sent to peers, counting re-sends.
    served: AtomicU64,
    /// Devices that have requested this share.
    peers: Mutex<HashSet<EndpointId>>,
}

impl Share {
    pub fn served_bytes(&self) -> u64 {
        self.served.load(Ordering::Relaxed)
    }

    pub fn peer_count(&self) -> usize {
        self.peers.lock().expect("poisoned").len()
    }
}

impl Provider {
    pub fn new(gate: Gate) -> Self {
        Self {
            inner: Arc::new(Inner {
                gate,
                shares: RwLock::default(),
            }),
        }
    }

    /// Hashes `path` (a file or folder) and starts serving it. Sharing the same content twice returns the
    /// existing share.
    pub async fn add(&self, path: &Path) -> Result<Arc<Share>> {
        let path = path.to_owned();
        let share = tokio::task::spawn_blocking(move || -> Result<Share> {
            let source = fileio::open_source(&path)?;
            let (list, files) = match source.list {
                Some((list, files)) => (Some(list), u32::try_from(files).ok()),
                None => (None, None),
            };
            Ok(Share {
                id: source.manifest.id(),
                manifest: source.manifest,
                store: source.store,
                list,
                files,
                skipped: source.skipped,
                served: AtomicU64::new(0),
                peers: Mutex::default(),
            })
        })
        .await??;
        let mut shares = self.inner.shares.write().expect("poisoned");
        Ok(shares
            .entry(share.id)
            .or_insert_with(|| Arc::new(share))
            .clone())
    }

    /// Stops serving a share. Downloads in progress fail with "not sharing".
    pub fn remove(&self, id: &ShareId) -> bool {
        self.inner
            .shares
            .write()
            .expect("poisoned")
            .remove(id)
            .is_some()
    }

    pub fn get(&self, id: &ShareId) -> Option<Arc<Share>> {
        self.inner.shares.read().expect("poisoned").get(id).cloned()
    }

    pub fn shares(&self) -> Vec<Arc<Share>> {
        self.inner
            .shares
            .read()
            .expect("poisoned")
            .values()
            .cloned()
            .collect()
    }

    async fn handle_connection(&self, conn: Connection) -> Result<()> {
        let peer = conn.remote_id();
        if !self.inner.gate.allows(&peer) {
            warn!(peer = %peer.fmt_short(), "rejected connection: not a mutual contact");
            conn.close(CLOSE_NOT_A_CONTACT.into(), b"not a contact");
            return Ok(());
        }
        info!(peer = %peer.fmt_short(), "peer connected");
        let logger = net::spawn_path_logger(conn.clone());
        while let Ok((send, recv)) = conn.accept_bi().await {
            // Contacts can be removed mid-transfer; re-check on every request.
            if !self.inner.gate.allows(&peer) {
                warn!(peer = %peer.fmt_short(), "contact removed, closing connection");
                conn.close(CLOSE_NOT_A_CONTACT.into(), b"not a contact");
                break;
            }
            let this = self.clone();
            tokio::spawn(async move {
                if let Err(e) = this.handle_stream(peer, send, recv).await {
                    debug!("stream error: {e:#}");
                }
            });
        }
        logger.abort();
        info!(peer = %peer.fmt_short(), "peer disconnected");
        Ok(())
    }

    async fn handle_stream(
        &self,
        peer: EndpointId,
        mut send: SendStream,
        mut recv: RecvStream,
    ) -> Result<()> {
        let request: Request = net::read_frame(&mut recv, MAX_REQUEST).await?;
        let share = match &request {
            Request::GetManifest { share } | Request::GetChunk { share, .. } => self.get(share),
        };
        match (request, share) {
            (Request::GetManifest { .. }, Some(share)) => {
                share.peers.lock().expect("poisoned").insert(peer);
                net::write_frame(&mut send, &Response::Manifest(share.manifest.clone())).await?;
            }
            (Request::GetChunk { index, .. }, Some(share))
                if share.manifest.list_chunk().is_some_and(|(i, _)| i == index) =>
            {
                let list = share.list.as_deref().unwrap_or_default();
                let len = list.len() as u64;
                net::write_frame(&mut send, &Response::Chunk { len }).await?;
                send.write_all(list).await?;
            }
            (Request::GetChunk { index, .. }, Some(share))
                if index < share.manifest.data_chunks().len() as u64 =>
            {
                let s = share.clone();
                let data = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                    let data = s.store.read_chunk(&s.manifest, index)?;
                    // Detect the source file changing after we hashed it.
                    anyhow::ensure!(
                        fileio::hash_chunk(&data) == s.manifest.chunks[index as usize],
                        "source file changed since sharing started (chunk {index})"
                    );
                    Ok(data)
                })
                .await?;
                match data {
                    Ok(data) => {
                        net::write_frame(
                            &mut send,
                            &Response::Chunk {
                                len: data.len() as u64,
                            },
                        )
                        .await?;
                        send.write_all(&data).await?;
                        share.served.fetch_add(data.len() as u64, Ordering::Relaxed);
                    }
                    Err(e) => {
                        warn!("{e:#}");
                        net::write_frame(&mut send, &Response::Error(e.to_string())).await?;
                    }
                }
            }
            _ => net::write_frame(&mut send, &Response::NotFound).await?,
        }
        send.finish()?;
        Ok(())
    }
}

impl ProtocolHandler for Provider {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.handle_connection(connection)
            .await
            .map_err(|e| AcceptError::from_err(std::io::Error::other(e)))
    }
}
