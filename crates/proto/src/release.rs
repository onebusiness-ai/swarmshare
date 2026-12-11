//! Signed release manifests, which the app trusts to update itself.
//!
//! `release.json` sits next to the packages on the download server. The server is not
//! trusted: the manifest is signed with a release key that never leaves the maintainer's
//! machine, and it pins the exact bytes of every package.

use anyhow::{Context, Result, ensure};
use iroh_base::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};

use crate::Hash;

/// Where the manifest is served, relative to the coordinator.
pub const RELEASE_PATH: &str = "/downloads/release.json";
/// Larger manifests are refused.
pub const MAX_RELEASE_JSON: u64 = 256 * 1024;
/// Larger packages are refused.
pub const MAX_PACKAGE: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    /// `major.minor.patch`.
    pub version: String,
    pub packages: Vec<Package>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Package {
    /// File name, `swarmshare-<version>-<target>.<ext>`.
    pub name: String,
    /// Rust target triple, or `universal-apple-darwin`.
    pub target: String,
    pub size: u64,
    /// BLAKE3, hex.
    pub blake3: String,
}

/// The contents of `release.json`: the manifest as a string, so the signature covers its
/// exact bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedRelease {
    pub release: String,
    /// Ed25519 over [`message`], hex.
    pub signature: String,
}

fn message(release: &str) -> Vec<u8> {
    // The prefix keeps release signatures and device signatures apart.
    [b"swarmshare-release-v1\n", release.as_bytes()].concat()
}

impl SignedRelease {
    /// Signs an already serialized [`Release`].
    pub fn sign(key: &SecretKey, release: String) -> Self {
        let sig = key.sign(&message(&release));
        Self {
            signature: data_encoding::HEXLOWER.encode(&sig.to_bytes()),
            release,
        }
    }

    /// The manifest text, if `key` signed it.
    pub fn verify(&self, key: &PublicKey) -> Result<&str> {
        let sig = data_encoding::HEXLOWER
            .decode(self.signature.as_bytes())
            .context("the release signature is not hex")?;
        let sig: [u8; Signature::LENGTH] = sig
            .try_into()
            .ok()
            .context("the release signature has the wrong length")?;
        key.verify(&message(&self.release), &Signature::from_bytes(&sig))
            .ok()
            .context("the release is not signed with the SwarmShare release key")?;
        Ok(&self.release)
    }
}

impl Release {
    /// The package for a build target. Its name is checked to be a plain file name of
    /// this version.
    pub fn package(&self, target: &str) -> Result<Option<&Package>> {
        let Some(p) = self.packages.iter().find(|p| p.target == target) else {
            return Ok(None);
        };
        let prefix = format!("swarmshare-{}-{target}.", self.version);
        ensure!(
            p.name
                .strip_prefix(&prefix)
                .is_some_and(|ext| matches!(ext, "tar.gz" | "exe")),
            "unexpected package name {:?}",
            p.name
        );
        ensure!(p.size <= MAX_PACKAGE, "the package is too large");
        Ok(Some(p))
    }
}

impl Package {
    pub fn check(&self, bytes: &[u8]) -> Result<()> {
        let hash: Hash = *blake3::hash(bytes).as_bytes();
        ensure!(
            bytes.len() as u64 == self.size && data_encoding::HEXLOWER.encode(&hash) == self.blake3,
            "{} does not match the signed release",
            self.name
        );
        Ok(())
    }
}

/// Parses `major.minor.patch`, strictly.
pub fn parse_version(v: &str) -> Result<(u32, u32, u32)> {
    let parts: Vec<u32> = v
        .split('.')
        .map(|p| {
            ensure!(
                p.bytes().all(|b| b.is_ascii_digit()),
                "invalid version {v:?}"
            );
            p.parse().with_context(|| format!("invalid version {v:?}"))
        })
        .collect::<Result<_>>()?;
    ensure!(parts.len() == 3, "invalid version {v:?}");
    Ok((parts[0], parts[1], parts[2]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release() -> Release {
        Release {
            version: "1.2.3".into(),
            packages: vec![Package {
                name: "swarmshare-1.2.3-x86_64-pc-windows-gnu.exe".into(),
                target: "x86_64-pc-windows-gnu".into(),
                size: 3,
                blake3: blake3::hash(b"abc").to_hex().to_string(),
            }],
        }
    }

    #[test]
    fn only_the_release_key_is_accepted() {
        let key = SecretKey::generate();
        let text = serde_json::to_string(&release()).unwrap();
        let signed = SignedRelease::sign(&key, text.clone());
        assert_eq!(signed.verify(&key.public()).unwrap(), text);
        assert!(signed.verify(&SecretKey::generate().public()).is_err());

        let mut tampered = signed.clone();
        tampered.release = text.replace("1.2.3", "9.9.9");
        assert!(tampered.verify(&key.public()).is_err());

        // A signature made for something else doesn't count.
        let other = SignedRelease {
            signature: data_encoding::HEXLOWER.encode(&key.sign(text.as_bytes()).to_bytes()),
            release: text,
        };
        assert!(other.verify(&key.public()).is_err());
    }

    #[test]
    fn packages_are_pinned() {
        let mut r = release();
        let p = r.package("x86_64-pc-windows-gnu").unwrap().unwrap().clone();
        p.check(b"abc").unwrap();
        assert!(p.check(b"abd").is_err());
        assert!(p.check(b"abcd").is_err());
        assert!(r.package("riscv").unwrap().is_none());
        for bad in [
            "../swarmshare-1.2.3-x86_64-pc-windows-gnu.exe",
            "swarmshare-1.2.3-x86_64-pc-windows-gnu./../x",
            "swarmshare-1.2.2-x86_64-pc-windows-gnu.exe",
        ] {
            r.packages[0].name = bad.into();
            assert!(r.package("x86_64-pc-windows-gnu").is_err(), "{bad}");
        }
    }

    #[test]
    fn versions_are_strict() {
        assert!(parse_version("0.10.0").unwrap() > parse_version("0.9.9").unwrap());
        for bad in [
            "1.0",
            "1.0.0.0",
            "1.0.0-beta",
            "1..0",
            "+1.0.0",
            "",
            "v1.0.0",
        ] {
            assert!(parse_version(bad).is_err(), "{bad}");
        }
    }
}
