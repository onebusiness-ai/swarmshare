//! Self-update: fetches signed releases and replaces this program.
//!
//! Only builds compiled with `SWARMSHARE_UPDATE_KEY` (the official release key) update
//! themselves, so copies people build from source are left alone.
//!
//! A download waits in `<data dir>/update/` until the app restarts. It is verified again
//! right before installing, so nothing about that folder has to be trusted.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use iroh::PublicKey;
use swarmshare_proto::release::{
    MAX_PACKAGE, MAX_RELEASE_JSON, Package, RELEASE_PATH, Release, SignedRelease, parse_version,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The release key this build trusts (hex).
const KEY: Option<&str> = option_env!("SWARMSHARE_UPDATE_KEY");
/// Set by build.rs.
const TARGET: &str = env!("SWARMSHARE_TARGET");
/// Name of the program inside packages.
const PROGRAM: &str = "swarmshare";

static EXE: OnceLock<PathBuf> = OnceLock::new();

/// Call first thing: on Linux the program's path can't be found once it was replaced.
pub fn init() {
    if let Ok(exe) = std::env::current_exe() {
        // The macOS `swarmshare` command is a link into the app; update the app, not the
        // link. (Windows canonical paths confuse other programs, and need no resolving.)
        let exe = if cfg!(windows) {
            exe
        } else {
            exe.canonicalize().unwrap_or(exe)
        };
        let _ = EXE.set(exe);
    }
}

fn exe() -> Result<&'static Path> {
    EXE.get()
        .map(PathBuf::as_path)
        .context("can't tell where SwarmShare is installed")
}

fn key() -> Option<PublicKey> {
    KEY?.trim().parse().ok()
}

/// Whether this build can update itself.
pub fn supported() -> bool {
    key().is_some()
}

fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("update")
}

/// Remembers a version that couldn't be installed: `<version>\n<reason>`.
fn failed_file(data_dir: &Path) -> PathBuf {
    data_dir.join("update-failed.txt")
}

/// One update step at a time, across the app and the command line.
fn lock(data_dir: &Path) -> Result<std::fs::File> {
    let lock = std::fs::File::create(data_dir.join("update.lock"))?;
    ensure!(
        lock.try_lock().is_ok(),
        "another SwarmShare is updating right now"
    );
    Ok(lock)
}

/// The release in `json`, if it is properly signed and newer than `current`.
fn newer(json: &[u8], key: &PublicKey, current: &str) -> Result<Option<Release>> {
    let signed: SignedRelease = serde_json::from_slice(json).context("malformed release.json")?;
    let release: Release =
        serde_json::from_str(signed.verify(key)?).context("malformed release manifest")?;
    Ok((parse_version(&release.version)? > parse_version(current)?).then_some(release))
}

/// Looks for a newer version and downloads it. Returns the version that is now ready to
/// install, or `None` when up to date. A version that failed to install before is only
/// tried again with `retry`.
pub async fn fetch(base: &str, data_dir: &Path, retry: bool) -> Result<Option<String>> {
    let key = key().context("this copy of SwarmShare doesn't update itself")?;
    let _lock = lock(data_dir)?;
    let mut base = url::Url::parse(base).context("invalid coordinator URL")?;
    crate::coordinator::init_tls();
    let http = reqwest::Client::builder()
        .user_agent(concat!("swarmshare/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()?;

    base.set_path(RELEASE_PATH);
    let mut res = http
        .get(base.clone())
        .send()
        .await
        .context("can't reach the server")?;
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None); // a self-hosted server without downloads
    }
    res = res.error_for_status()?;
    let mut json = Vec::new();
    while let Some(part) = res.chunk().await? {
        ensure!(
            (json.len() + part.len()) as u64 <= MAX_RELEASE_JSON,
            "release.json is too large"
        );
        json.extend_from_slice(&part);
    }
    let Some(release) = newer(&json, &key, VERSION)? else {
        discard(data_dir);
        let _ = std::fs::remove_file(failed_file(data_dir));
        return Ok(None);
    };

    if let Ok(text) = std::fs::read_to_string(failed_file(data_dir))
        && let Some((version, reason)) = text.split_once('\n')
        && version == release.version
    {
        if !retry {
            bail!("version {version} couldn't be installed: {}", reason.trim());
        }
        let _ = std::fs::remove_file(failed_file(data_dir));
    }
    let package = release.package(TARGET)?.with_context(|| {
        format!(
            "version {} isn't available for this system",
            release.version
        )
    })?;
    if pending(data_dir).is_some_and(|(r, _)| r == release) {
        return Ok(Some(release.version));
    }
    // Find out before downloading, not after.
    check_writable()?;

    discard(data_dir);
    let dir = dir(data_dir);
    std::fs::create_dir_all(&dir)?;
    base.set_path(&format!("/downloads/{}", package.name));
    let mut res = http.get(base).send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(part) = res.chunk().await? {
        ensure!(
            (bytes.len() + part.len()) as u64 <= package.size,
            "{} does not match the signed release",
            package.name
        );
        bytes.extend_from_slice(&part);
    }
    package.check(&bytes)?;
    std::fs::write(dir.join(&package.name), &bytes)?;
    // Last: this is what makes the download count.
    crate::coordinator::write_atomic(&dir.join("release.json"), &json)?;
    Ok(Some(release.version))
}

/// The downloaded release waiting to be installed. Its package is not verified yet.
fn pending(data_dir: &Path) -> Option<(Release, Package)> {
    let json = std::fs::read(dir(data_dir).join("release.json")).ok()?;
    let release = newer(&json, &key()?, VERSION).ok()??;
    let package = release.package(TARGET).ok()??.clone();
    dir(data_dir)
        .join(&package.name)
        .is_file()
        .then_some((release, package))
}

pub fn has_pending(data_dir: &Path) -> bool {
    pending(data_dir).is_some()
}

/// Throws away a downloaded update.
pub fn discard(data_dir: &Path) {
    let _ = std::fs::remove_dir_all(dir(data_dir));
}

/// Installs the downloaded update over this program and returns its version. Either it
/// fully succeeds, or the current version stays in place.
pub fn apply(data_dir: &Path) -> Result<String> {
    let _lock = lock(data_dir)?;
    let (release, package) = pending(data_dir).context("no update is waiting")?;
    let result = install(data_dir, &release, &package);
    discard(data_dir);
    match result {
        Ok(()) => Ok(release.version),
        Err(e) => {
            // Don't download and fail again on every start.
            let _ = std::fs::write(
                failed_file(data_dir),
                format!("{}\n{e:#}\n", release.version),
            );
            Err(e.context(format!("couldn't update to version {}", release.version)))
        }
    }
}

fn install(data_dir: &Path, release: &Release, package: &Package) -> Result<()> {
    let path = dir(data_dir).join(&package.name);
    ensure!(
        std::fs::metadata(&path)?.len() == package.size,
        "the downloaded package is damaged"
    );
    let bytes = std::fs::read(&path)?;
    package.check(&bytes)?;
    let program = extract(&package.name, bytes)?;

    let exe = exe()?;
    // Next to the program, so that moving it into place can't be interrupted halfway.
    let staged = staged_path(exe);
    let _ = std::fs::remove_file(&staged);
    let result = write_program(&staged, &program)
        .and_then(|()| try_out(&staged, &release.version))
        .and_then(|()| replace(exe, &staged));
    if result.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    result?;
    register_version(exe, &release.version);
    Ok(())
}

fn staged_path(exe: &Path) -> PathBuf {
    exe.with_file_name(format!("swarmshare-update{}", std::env::consts::EXE_SUFFIX))
}

fn check_writable() -> Result<()> {
    let exe = exe()?;
    let probe = exe.with_file_name(".swarmshare-update-check");
    std::fs::File::create(&probe).with_context(|| {
        format!(
            "SwarmShare can't update itself in {}; please install the new version yourself",
            exe.parent().unwrap_or(exe).display()
        )
    })?;
    let _ = std::fs::remove_file(probe);
    Ok(())
}

/// Takes the program out of a (verified) package.
fn extract(name: &str, bytes: Vec<u8>) -> Result<Vec<u8>> {
    if name.ends_with(".exe") {
        return Ok(bytes);
    }
    ensure!(name.ends_with(".tar.gz"), "unexpected package type: {name}");
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
    for entry in archive.entries()? {
        let entry = entry?;
        if entry.path()?.as_ref() == Path::new(PROGRAM) && entry.header().entry_type().is_file() {
            let mut program = Vec::new();
            entry.take(MAX_PACKAGE).read_to_end(&mut program)?;
            return Ok(program);
        }
    }
    bail!("{name} does not contain {PROGRAM}")
}

fn write_program(path: &Path, program: &[u8]) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o755);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    file.write_all(program)?;
    file.sync_all()?;
    Ok(())
}

/// Runs the new program's `--version`, so that one that can't start on this computer is
/// never installed.
fn try_out(program: &Path, version: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut child = loop {
        match quiet(program)
            .arg("--version")
            .stdout(Stdio::piped())
            .spawn()
        {
            Ok(child) => break child,
            // Linux: another thread was just starting a program while ours was written.
            Err(e)
                if e.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e).context("the new version doesn't start"),
        }
    };
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("the new version doesn't start");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    ensure!(
        status.success(),
        "the new version doesn't start here ({status})"
    );
    let mut text = String::new();
    if let Some(out) = child.stdout.take() {
        out.take(1024).read_to_string(&mut text)?;
    }
    // Windows programs without a console may print nothing.
    ensure!(
        text.trim() == format!("{PROGRAM} {version}") || (cfg!(windows) && text.is_empty()),
        "the new version reports itself as {:?}",
        text.trim()
    );
    Ok(())
}

/// A helper command with no window and no output.
fn quiet(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[cfg(not(windows))]
fn replace(exe: &Path, staged: &Path) -> Result<()> {
    std::fs::rename(staged, exe).with_context(|| format!("replacing {}", exe.display()))
}

/// Windows won't overwrite a running program, but it can be renamed. [`cleanup`] deletes
/// the old one on the next start.
#[cfg(windows)]
fn replace(exe: &Path, staged: &Path) -> Result<()> {
    let old = old_path(exe);
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old).with_context(|| format!("replacing {}", exe.display()))?;
    if let Err(e) = std::fs::rename(staged, exe) {
        std::fs::rename(&old, exe).context("putting the old version back")?;
        return Err(e).with_context(|| format!("replacing {}", exe.display()));
    }
    Ok(())
}

fn old_path(exe: &Path) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_owned();
    name.push(".old");
    exe.with_file_name(name)
}

/// Removes what an earlier update left behind.
pub fn cleanup() {
    if let Ok(exe) = exe() {
        if cfg!(windows) {
            let _ = std::fs::remove_file(old_path(exe));
        }
        let _ = std::fs::remove_file(staged_path(exe));
    }
}

/// Tells the system about the new version. Best effort: the update itself is done.
#[cfg(target_os = "macos")]
fn register_version(exe: &Path, version: &str) {
    let Some(contents) = exe
        .parent()
        .filter(|p| p.ends_with("Contents/MacOS"))
        .and_then(Path::parent)
    else {
        return;
    };
    let plist = contents.join("Info.plist");
    for field in ["CFBundleShortVersionString", "CFBundleVersion"] {
        let _ = quiet("/usr/bin/plutil")
            .args(["-replace", field, "-string", version])
            .arg(&plist)
            .status();
    }
    if let Some(app) = contents.parent() {
        // Same as the installer: the bundle's signature covers the program.
        let _ = quiet("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(app)
            .status();
    }
}

#[cfg(windows)]
fn register_version(exe: &Path, version: &str) {
    // Settings > Apps, if this copy was put there by the installer.
    if exe.with_file_name("uninstall.ps1").is_file() {
        let _ = quiet("reg")
            .args([
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\SwarmShare",
                "/v",
                "DisplayVersion",
                "/d",
                version,
                "/f",
            ])
            .status();
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn register_version(_exe: &Path, _version: &str) {}

/// Starts the (updated) app. The caller exits right after.
/// Starts the (updated) app again; `background`: without its window, as it was.
pub fn relaunch(background: bool) -> Result<()> {
    Command::new(exe()?)
        .args(background.then_some(crate::background::BACKGROUND_ARG))
        .stdin(Stdio::null())
        .spawn()
        .context("restarting SwarmShare")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;

    fn signed(key: &SecretKey, version: &str) -> Vec<u8> {
        let release = Release {
            version: version.into(),
            packages: vec![],
        };
        let signed = SignedRelease::sign(key, serde_json::to_string(&release).unwrap());
        serde_json::to_vec(&signed).unwrap()
    }

    #[test]
    fn only_newer_signed_releases_count() {
        let key = SecretKey::generate();
        let public = key.public();
        let is_newer = |v: &str| newer(&signed(&key, v), &public, "0.9.0").unwrap().is_some();
        assert!(is_newer("0.10.0"));
        assert!(!is_newer("0.9.0"), "same version");
        assert!(!is_newer("0.8.9"), "never downgrade");
        assert!(newer(&signed(&key, "nonsense"), &public, "0.9.0").is_err());
        let stranger = SecretKey::generate();
        assert!(newer(&signed(&stranger, "9.0.0"), &public, "0.9.0").is_err());
        assert!(newer(b"{}", &public, "0.9.0").is_err());
    }

    #[test]
    fn extracts_only_the_program() {
        let pack = |name: &str| {
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::fast(),
            ));
            let mut header = tar::Header::new_gnu();
            header.set_size(3);
            header.set_mode(0o755);
            tar.append_data(&mut header, name, &b"abc"[..]).unwrap();
            tar.into_inner().unwrap().finish().unwrap()
        };
        assert_eq!(extract("x.tar.gz", pack("swarmshare")).unwrap(), b"abc");
        assert!(extract("x.tar.gz", pack("other")).is_err());
        assert!(extract("x.tar.gz", b"not gzip".to_vec()).is_err());
        assert_eq!(extract("x.exe", b"MZ".to_vec()).unwrap(), b"MZ");
        assert!(extract("x.zip", vec![]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_does_not_start_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good");
        write_program(&good, b"#!/bin/sh\necho swarmshare 1.2.3\n").unwrap();
        try_out(&good, "1.2.3").unwrap();
        assert!(try_out(&good, "1.2.4").is_err(), "wrong version");
        let bad = dir.path().join("bad");
        write_program(&bad, b"#!/bin/sh\nexit 1\n").unwrap();
        assert!(try_out(&bad, "1.2.3").is_err());
        let junk = dir.path().join("junk");
        write_program(&junk, b"\x7fELFjunk").unwrap();
        assert!(try_out(&junk, "1.2.3").is_err());
    }

    #[test]
    fn replacing_the_program() {
        let dir = tempfile::tempdir().unwrap();
        let (exe, staged) = (dir.path().join("app.exe"), dir.path().join("new.exe"));
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&staged, b"new").unwrap();
        replace(&exe, &staged).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        // A missing update leaves the program alone.
        assert!(replace(&exe, &staged).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
    }
}
