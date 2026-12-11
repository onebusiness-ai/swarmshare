//! Lists release binaries from the downloads directory, with SHA-256 checksums.
//!
//! Files are expected to follow `swarmshare-<version>-<target>.<ext>`, for example
//! `swarmshare-0.1.0-x86_64-pc-windows-msvc.zip` or `swarmshare-0.1.0-universal-apple-darwin.tar.gz`.

use std::{
    cmp::Ordering,
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

use anyhow::Result;
use serde::Serialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Download {
    pub name: String,
    pub url: String,
    pub version: String,
    pub os: &'static str,
    pub arch: &'static str,
    /// `app` = desktop app + command line; `cli` = command line only (static musl
    /// builds for Alpine/BusyBox and servers, which can't open a window).
    pub variant: &'static str,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Serialize)]
pub struct Listing {
    pub latest: Option<String>,
    pub files: Vec<Download>,
}

/// Caches checksums by (name, size, mtime) so large files are hashed once.
#[derive(Default)]
pub struct Catalog {
    dir: PathBuf,
    cache: Mutex<HashMap<String, (u64, SystemTime, String)>>,
}

impl Catalog {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            cache: Mutex::default(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Blocking: scans the directory and hashes new or changed files.
    pub fn list(&self) -> Result<Listing> {
        let mut files = Vec::new();
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Listing {
                    latest: None,
                    files,
                });
            }
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            let meta = entry.metadata()?;
            if !meta.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(parsed) = parse_name(&name) else {
                continue;
            };
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let sha256 = self.checksum(&entry.path(), &name, meta.len(), mtime)?;
            files.push(Download {
                url: format!("/downloads/{name}"),
                name,
                version: parsed.version,
                os: parsed.os,
                arch: parsed.arch,
                variant: parsed.variant,
                size: meta.len(),
                sha256,
            });
        }
        files.sort_by(|a, b| cmp_version(&b.version, &a.version).then_with(|| a.name.cmp(&b.name)));
        let latest = files.first().map(|f| f.version.clone());
        Ok(Listing { latest, files })
    }

    fn checksum(&self, path: &Path, name: &str, size: u64, mtime: SystemTime) -> Result<String> {
        if let Some((s, m, sum)) = self.cache.lock().unwrap().get(name)
            && *s == size
            && *m == mtime
        {
            return Ok(sum.clone());
        }
        let mut file = std::fs::File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let sum = hex::encode(hasher.finalize());
        self.cache
            .lock()
            .unwrap()
            .insert(name.to_owned(), (size, mtime, sum.clone()));
        Ok(sum)
    }
}

struct Parsed {
    version: String,
    os: &'static str,
    arch: &'static str,
    variant: &'static str,
}

const EXTENSIONS: &[&str] = &[
    ".tar.gz",
    ".tar.xz",
    ".zip",
    ".msi",
    ".exe",
    ".dmg",
    ".pkg",
    ".AppImage",
    ".deb",
    ".rpm",
];

fn parse_name(name: &str) -> Option<Parsed> {
    let rest = name.strip_prefix("swarmshare-")?;
    let ext = EXTENSIONS.iter().find(|e| rest.ends_with(*e))?;
    let stem = &rest[..rest.len() - ext.len()];
    let (version, target) = stem.split_once('-')?;
    if !version.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let os = if target.contains("windows") {
        "windows"
    } else if target.contains("apple-darwin") || target.contains("macos") {
        "macos"
    } else if target.contains("linux") {
        "linux"
    } else {
        return None;
    };
    let arch = if target.starts_with("universal") {
        "universal"
    } else if target.starts_with("x86_64") || target.starts_with("amd64") {
        "x64"
    } else if target.starts_with("aarch64") || target.starts_with("arm64") {
        "arm64"
    } else {
        return None;
    };
    let variant = if target.contains("musl") {
        "cli"
    } else {
        "app"
    };
    Some(Parsed {
        version: version.to_owned(),
        os,
        arch,
        variant,
    })
}

/// Compares dotted versions numerically (`0.10.0` > `0.9.3`); pre-release suffixes sort lower.
fn cmp_version(a: &str, b: &str) -> Ordering {
    let split = |v: &str| -> (Vec<u64>, bool) {
        let (core, pre) = match v.split_once(['-', '+']) {
            Some((c, _)) => (c, true),
            None => (v, false),
        };
        (
            core.split('.').map(|p| p.parse().unwrap_or(0)).collect(),
            pre,
        )
    };
    let (av, apre) = split(a);
    let (bv, bpre) = split(b);
    av.cmp(&bv).then(bpre.cmp(&apre))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_names() {
        let p = parse_name("swarmshare-0.1.0-x86_64-pc-windows-msvc.zip").unwrap();
        assert_eq!(
            (p.version.as_str(), p.os, p.arch),
            ("0.1.0", "windows", "x64")
        );
        let p = parse_name("swarmshare-1.2.3-universal-apple-darwin.tar.gz").unwrap();
        assert_eq!((p.os, p.arch), ("macos", "universal"));
        let p = parse_name("swarmshare-1.2.3-aarch64-unknown-linux-musl.tar.xz").unwrap();
        assert_eq!((p.os, p.arch, p.variant), ("linux", "arm64", "cli"));
        let p = parse_name("swarmshare-1.2.3-x86_64-unknown-linux-gnu.tar.gz").unwrap();
        assert_eq!((p.os, p.arch, p.variant), ("linux", "x64", "app"));
        assert!(parse_name("swarmshare-1.0.0-x86_64-pc-windows-msvc.zip.sha256").is_none());
        assert!(parse_name("other-1.0.0-x86_64-pc-windows-msvc.zip").is_none());
        assert!(parse_name("swarmshare-latest-x86_64-pc-windows-msvc.zip").is_none());
    }

    #[test]
    fn version_ordering() {
        assert_eq!(cmp_version("0.10.0", "0.9.3"), Ordering::Greater);
        assert_eq!(cmp_version("1.0.0-beta.1", "1.0.0"), Ordering::Less);
        assert_eq!(cmp_version("1.0.0", "1.0.0"), Ordering::Equal);
    }

    #[test]
    fn lists_and_hashes_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path()
                .join("swarmshare-0.1.0-x86_64-unknown-linux-musl.tar.gz"),
            b"old",
        )
        .unwrap();
        std::fs::write(
            dir.path()
                .join("swarmshare-0.2.0-x86_64-pc-windows-msvc.zip"),
            b"abc",
        )
        .unwrap();
        std::fs::write(dir.path().join("README.txt"), b"ignored").unwrap();
        let catalog = Catalog::new(dir.path().to_owned());
        let listing = catalog.list().unwrap();
        assert_eq!(listing.latest.as_deref(), Some("0.2.0"));
        assert_eq!(listing.files.len(), 2);
        assert_eq!(
            listing.files[0].sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            listing.files[0].url,
            "/downloads/swarmshare-0.2.0-x86_64-pc-windows-msvc.zip"
        );
    }

    #[test]
    fn missing_dir_is_empty() {
        let catalog = Catalog::new("/definitely/not/here".into());
        assert!(catalog.list().unwrap().files.is_empty());
    }
}
