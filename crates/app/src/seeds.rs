//! Files this device received and keeps offering to contacts who download them too.
//!
//! A record per share remembers where it was saved and its manifest, so it can be offered
//! again after a restart without reading it all to hash it. Chunks are still checked when
//! read, so a file changed since then simply stops being served.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use swarmshare_proto::{Manifest, ShareId, folder::FileList};
use tracing::debug;

use crate::{fileio, send::Provider};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Seed {
    pub path: PathBuf,
    pub manifest: Manifest,
    /// For a folder: the encoded file list.
    pub list: Option<Vec<u8>>,
}

fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("seeds")
}

fn file(data_dir: &Path, share: &ShareId) -> PathBuf {
    dir(data_dir).join(share.to_string())
}

pub fn save(data_dir: &Path, seed: &Seed) -> Result<()> {
    std::fs::create_dir_all(dir(data_dir))?;
    crate::coordinator::write_atomic(
        &file(data_dir, &seed.manifest.id()),
        &postcard::to_stdvec(seed)?,
    )
}

pub fn remove(data_dir: &Path, share: &ShareId) {
    let _ = std::fs::remove_file(file(data_dir, share));
}

pub fn remove_all(data_dir: &Path) {
    let _ = std::fs::remove_dir_all(dir(data_dir));
}

/// Starts serving a received file or folder. Fails if it is gone or no longer fits.
pub fn serve(provider: &Provider, seed: &Seed) -> Result<()> {
    seed.manifest.validate()?;
    let list = match &seed.list {
        Some(bytes) => {
            let list = FileList::decode(bytes)?;
            list.validate(seed.manifest.size)?;
            Some(list)
        }
        None => None,
    };
    let store = fileio::open_received(&seed.path, &seed.manifest, list.as_ref())
        .with_context(|| seed.path.display().to_string())?;
    let files = list.as_ref().map(|l| l.file_count() as u32);
    provider.add_store(
        seed.manifest.clone(),
        Arc::new(store),
        seed.list.clone(),
        files,
        None,
    );
    Ok(())
}

/// Serves every received file still in place; forgets those that are gone. Returns the
/// shares now served.
pub fn serve_all(data_dir: &Path, provider: &Provider) -> Vec<ShareId> {
    let Ok(entries) = std::fs::read_dir(dir(data_dir)) else {
        return Vec::new();
    };
    let mut served = Vec::new();
    for e in entries.flatten() {
        let seed = std::fs::read(e.path())
            .ok()
            .and_then(|b| postcard::from_bytes::<Seed>(&b).ok());
        match seed.map(|s| serve(provider, &s).map(|()| s.manifest.id())) {
            Some(Ok(id)) => served.push(id),
            Some(Err(err)) => {
                debug!("no longer offering a received file: {err:#}");
                let _ = std::fs::remove_file(e.path());
            }
            None => {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    served
}
