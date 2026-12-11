//! Maintainer tool: creates the release key and signs releases.
//!
//!   cargo run -p swarmshare-proto --example release -- keygen <key file>
//!   cargo run -p swarmshare-proto --example release -- sign <key file> <public key> <dir> <version>
//!
//! `sign` writes `<dir>/release.json` for the packages in `<dir>`. Publish it last, after
//! the packages: it is what tells installed apps to update.

use std::{io::Write, path::Path};

use anyhow::{Context, Result, bail, ensure};
use iroh_base::{PublicKey, SecretKey};
use swarmshare_proto::release::{Package, Release, SignedRelease, parse_version};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["keygen", file] => keygen(Path::new(file)),
        ["sign", key, public, dir, version] => {
            sign(Path::new(key), public, Path::new(dir), version)
        }
        _ => bail!(
            "usage: release keygen <key file> | release sign <key file> <public key> <dir> <version>"
        ),
    }
}

fn keygen(file: &Path) -> Result<()> {
    let key = SecretKey::generate();
    let mut options = std::fs::OpenOptions::new();
    // Never replaces an existing key.
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = options
        .open(file)
        .with_context(|| format!("creating {}", file.display()))?;
    writeln!(out, "{}", data_encoding::HEXLOWER.encode(&key.to_bytes()))?;
    println!("{}", key.public());
    Ok(())
}

fn sign(key_file: &Path, public: &str, dir: &Path, version: &str) -> Result<()> {
    parse_version(version)?;
    let text = std::fs::read_to_string(key_file)
        .with_context(|| format!("reading the release key {}", key_file.display()))?;
    let bytes: [u8; 32] = data_encoding::HEXLOWER
        .decode(text.trim().as_bytes())
        .ok()
        .and_then(|b| b.try_into().ok())
        .context("the release key file is damaged")?;
    let key = SecretKey::from_bytes(&bytes);
    let public: PublicKey = public.trim().parse().context("invalid public key")?;
    ensure!(
        key.public() == public,
        "this is not the key that released apps trust; they would refuse the update"
    );

    let prefix = format!("swarmshare-{version}-");
    let mut packages = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name == "release.json" {
            continue;
        }
        let target = name
            .strip_prefix(&prefix)
            .and_then(|r| r.strip_suffix(".tar.gz").or(r.strip_suffix(".exe")))
            .with_context(|| format!("{name} is not a package of version {version}"))?
            .to_owned();
        let bytes = std::fs::read(dir.join(&name))?;
        packages.push(Package {
            size: bytes.len() as u64,
            blake3: blake3::hash(&bytes).to_hex().to_string(),
            name,
            target,
        });
    }
    ensure!(!packages.is_empty(), "no packages in {}", dir.display());
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    let release = Release {
        version: version.to_owned(),
        packages,
    };
    for p in &release.packages {
        release.package(&p.target)?;
        println!("signed {}", p.name);
    }
    let signed = SignedRelease::sign(&key, serde_json::to_string(&release)?);
    std::fs::write(
        dir.join("release.json"),
        serde_json::to_vec_pretty(&signed)?,
    )?;
    Ok(())
}
