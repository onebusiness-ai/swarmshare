//! A replicated folder on disk: finding what changed, and writing what arrived.
//!
//! Nothing here is lost by SwarmShare: a file that is replaced or deleted goes to
//! `.swarmshare-versions` first, where it stays for [`KEEP_VERSIONS`].

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use swarmshare_proto::{
    Hash,
    sync::{BLOCK_SIZE, RecordKind, TEMP_PREFIX, VERSIONS_DIR, is_private, validate_path},
};

use super::index::Stat;

pub const KEEP_VERSIONS: Duration = Duration::from_secs(30 * 24 * 3600);

/// Files that belong to one computer and are never shared.
fn is_junk(name: &str) -> bool {
    matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini" | "Icon\r")
        || name.starts_with("~$") // Office lock files
        || name.starts_with("._") // macOS resource forks on other file systems
}

/// What a path's record says, for comparing with the disk.
#[derive(Debug, Clone)]
pub struct Known {
    pub kind: RecordKind,
    pub stat: Option<Stat>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Different from its record, or new.
    Changed {
        path: String,
        kind: RecordKind,
        modified: u64,
        stat: Option<Stat>,
    },
    /// The same content; only the timestamps moved.
    Touched {
        path: String,
        stat: Stat,
    },
    Missing {
        path: String,
    },
}

#[derive(Debug, Default)]
pub struct Scan {
    pub changes: Vec<Change>,
    /// Names that can't be shared (e.g. not allowed on Windows), and links.
    pub skipped: Vec<String>,
}

pub fn stat_of(meta: &fs::Metadata) -> Stat {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i128);
    Stat {
        size: meta.len(),
        mtime_ns,
    }
}

fn executable(meta: &fs::Metadata) -> Option<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

/// Hashes a file block by block. `None` if it changed while being read.
pub fn hash_file(path: &Path, expected: Stat) -> Result<Option<Vec<Hash>>> {
    let mut f = fs::File::open(path)?;
    let mut blocks = Vec::new();
    let mut buf = vec![0; BLOCK_SIZE as usize];
    loop {
        let mut filled = 0;
        while filled < buf.len() {
            let n = f.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }
        blocks.push(*blake3::hash(&buf[..filled]).as_bytes());
        if filled < buf.len() {
            break;
        }
    }
    let after = stat_of(&f.metadata()?);
    let read = f.stream_position()?;
    if after != expected || read != expected.size {
        return Ok(None);
    }
    Ok(Some(blocks))
}

fn secs(stat: &Stat) -> u64 {
    (stat.mtime_ns.max(0) / 1_000_000_000) as u64
}

/// Compares the folder with its records.
pub fn scan(root: &Path, known: &HashMap<String, Known>) -> Result<Scan> {
    let meta = fs::metadata(root)
        .with_context(|| format!("the folder {} can't be found", root.display()))?;
    ensure!(meta.is_dir(), "{} isn't a folder", root.display());
    let mut out = Scan::default();
    let mut seen = HashSet::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if !rel.is_empty() => {
                tracing::debug!("can't read {}: {e}", dir.display());
                // Don't take an unreadable folder's files for deleted.
                for k in known.keys().filter(|k| k.starts_with(&format!("{rel}/"))) {
                    seen.insert(k.clone());
                }
                continue;
            }
            Err(e) => return Err(e).context("reading the folder"),
        };
        for entry in entries {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                out.skipped.push(entry.path().display().to_string());
                continue;
            };
            let path = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if is_private(&path) || is_junk(&name) {
                continue;
            }
            let meta = fs::symlink_metadata(entry.path())?;
            if meta.file_type().is_symlink() || validate_path(&path).is_err() {
                out.skipped.push(path);
                continue;
            }
            let record = known.get(&path);
            if meta.is_dir() {
                seen.insert(path.clone());
                if !matches!(record.map(|k| &k.kind), Some(RecordKind::Dir)) {
                    out.changes.push(Change::Changed {
                        path: path.clone(),
                        kind: RecordKind::Dir,
                        modified: secs(&stat_of(&meta)),
                        stat: None,
                    });
                }
                stack.push((entry.path(), path));
                continue;
            }
            if !meta.is_file() {
                out.skipped.push(path);
                continue;
            }
            seen.insert(path.clone());
            let stat = stat_of(&meta);
            if let Some(k) = record
                && matches!(k.kind, RecordKind::File { .. })
                && k.stat == Some(stat)
            {
                continue;
            }
            let Some(blocks) = hash_file(&entry.path(), stat)? else {
                // Still being written; next time.
                continue;
            };
            let exec = executable(&meta);
            if let Some(Known {
                kind:
                    RecordKind::File {
                        blocks: b,
                        executable: e,
                        ..
                    },
                ..
            }) = record
                && *b == blocks
                && exec.is_none_or(|x| x == *e)
            {
                out.changes.push(Change::Touched { path, stat });
                continue;
            }
            let keep_exec = match record.map(|k| &k.kind) {
                Some(RecordKind::File { executable, .. }) => *executable,
                _ => false,
            };
            out.changes.push(Change::Changed {
                path,
                kind: RecordKind::File {
                    size: stat.size,
                    executable: exec.unwrap_or(keep_exec),
                    blocks,
                },
                modified: secs(&stat),
                stat: Some(stat),
            });
        }
    }
    let live = known
        .iter()
        .filter(|(_, k)| !matches!(k.kind, RecordKind::Deleted))
        .count();
    let missing: Vec<&String> = known
        .iter()
        .filter(|(p, k)| !matches!(k.kind, RecordKind::Deleted) && !seen.contains(*p))
        .map(|(p, _)| p)
        .collect();
    // An empty folder where there were files is more likely an unplugged drive or a
    // mistake than a wish to delete everything for everyone.
    if seen.is_empty() && live > 1 {
        bail!("the folder is empty; SwarmShare paused it so nothing is deleted for the others");
    }
    out.changes.extend(
        missing
            .into_iter()
            .map(|p| Change::Missing { path: p.clone() }),
    );
    Ok(out)
}

/// Where `path` is on disk.
pub fn local(root: &Path, path: &str) -> PathBuf {
    path.split('/')
        .fold(root.to_path_buf(), |p, part| p.join(part))
}

/// Refuses paths that would pass through a link (which could lead outside the folder), or
/// whose folders are files.
pub fn check_parents(root: &Path, path: &str) -> Result<()> {
    let mut at = root.to_path_buf();
    let parts: Vec<&str> = path.split('/').collect();
    for part in &parts[..parts.len() - 1] {
        at.push(part);
        match fs::symlink_metadata(&at) {
            Ok(m) if m.file_type().is_symlink() => bail!("{path:?} would go through a link"),
            Ok(m) if !m.is_dir() => bail!("{path:?}: {part:?} is a file, not a folder"),
            Ok(_) => {}
            Err(_) => return Ok(()), // created when needed
        }
    }
    if fs::symlink_metadata(&at.join(parts[parts.len() - 1]))
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        bail!("{path:?} is a link");
    }
    Ok(())
}

/// Moves a file into `.swarmshare-versions`, named with the time: "a/report~20261214-101500.docx".
pub fn keep_version(root: &Path, path: &str) -> Result<()> {
    let from = local(root, path);
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    let name = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => format!("{s}~{stamp}.{e}"),
        _ => format!("{name}~{stamp}"),
    };
    let mut to = local(&root.join(VERSIONS_DIR), dir).join(&name);
    fs::create_dir_all(to.parent().expect("has parent"))?;
    let mut n = 1;
    while to.exists() {
        n += 1;
        to.set_file_name(format!("{n}-{name}"));
    }
    fs::rename(&from, &to).with_context(|| format!("moving {path} aside"))
}

/// Deletes kept versions older than [`KEEP_VERSIONS`], judged by the time in their name.
pub fn prune_versions(root: &Path, now: SystemTime) -> Result<usize> {
    let dir = root.join(VERSIONS_DIR);
    let limit = chrono::DateTime::<chrono::Local>::from(now - KEEP_VERSIONS)
        .format("%Y%m%d-%H%M%S")
        .to_string();
    let mut removed = 0;
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                stack.push(e.path());
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let stamp = name
                .rsplit_once('~')
                .map(|(_, rest)| rest.get(..15).unwrap_or(""));
            if stamp.is_some_and(|s| s.len() == 15 && s < limit.as_str())
                && fs::remove_file(e.path()).is_ok()
            {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// Whether the file at `path` is still what this device last saw (or absent, if expected).
pub fn unchanged(root: &Path, path: &str, expected: Option<Stat>) -> bool {
    match fs::symlink_metadata(local(root, path)) {
        Ok(m) if m.is_file() => Some(stat_of(&m)) == expected,
        Ok(m) if m.is_dir() => expected.is_none(),
        Ok(_) => false,
        Err(_) => expected.is_none(),
    }
}

/// A file being received, in the folder itself so it can be renamed into place.
pub struct Incoming {
    path: PathBuf,
    file: fs::File,
}

impl Incoming {
    pub fn create(root: &Path) -> Result<Self> {
        let path = root.join(format!(
            "{TEMP_PREFIX}{}",
            data_encoding::HEXLOWER.encode(&iroh::SecretKey::generate().to_bytes()[..6])
        ));
        let file = fs::File::create(&path).context("creating a file in the folder")?;
        Ok(Self { path, file })
    }

    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        self.file.write_all(data)?;
        Ok(())
    }

    /// Puts it in place of `path`, moving whatever was there aside first. Returns its stat.
    pub fn finish(self, root: &Path, path: &str, modified: u64, exec: bool) -> Result<Stat> {
        self.file.sync_all()?;
        let mtime = UNIX_EPOCH + Duration::from_secs(modified);
        self.file
            .set_times(fs::FileTimes::new().set_modified(mtime).set_accessed(mtime))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if exec { 0o755 } else { 0o644 };
            self.file
                .set_permissions(fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = exec;
        let target = local(root, path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        if fs::symlink_metadata(&target).is_ok_and(|m| m.is_file()) {
            keep_version(root, path)?;
        }
        let tmp = self.path.clone();
        drop(self.file);
        fs::rename(&tmp, &target).with_context(|| format!("saving {path}"))?;
        Ok(stat_of(&fs::metadata(&target)?))
    }

    pub fn discard(self) {
        drop(self.file);
        let _ = fs::remove_file(&self.path);
    }
}

/// Reads a block out of a local file, if it's still there and still the same.
pub fn read_block(root: &Path, path: &str, index: usize, len: u64, hash: &Hash) -> Option<Vec<u8>> {
    let mut f = fs::File::open(local(root, path)).ok()?;
    f.seek(SeekFrom::Start(index as u64 * BLOCK_SIZE)).ok()?;
    let mut buf = vec![0; len as usize];
    f.read_exact(&mut buf).ok()?;
    (blake3::hash(&buf).as_bytes() == hash).then_some(buf)
}

/// Removes a folder if nothing is left in it; leaves it otherwise.
pub fn remove_dir_if_empty(root: &Path, path: &str) -> Result<()> {
    let dir = local(root, path);
    let empty = fs::read_dir(&dir).is_ok_and(|mut e| e.next().is_none());
    if empty {
        fs::remove_dir(&dir)?;
    }
    Ok(())
}

/// Removes temporary files left by a crash.
pub fn clean_temp(root: &Path) {
    if let Ok(entries) = fs::read_dir(root) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(TEMP_PREFIX) {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known_from(scan: &Scan) -> HashMap<String, Known> {
        scan.changes
            .iter()
            .filter_map(|c| match c {
                Change::Changed {
                    path, kind, stat, ..
                } => Some((
                    path.clone(),
                    Known {
                        kind: kind.clone(),
                        stat: *stat,
                    },
                )),
                _ => None,
            })
            .collect()
    }

    fn paths(scan: &Scan) -> Vec<String> {
        let mut v: Vec<String> = scan
            .changes
            .iter()
            .map(|c| match c {
                Change::Changed { path, .. } => format!("+{path}"),
                Change::Touched { path, .. } => format!("~{path}"),
                Change::Missing { path } => format!("-{path}"),
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn finds_additions_edits_and_deletions() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        fs::create_dir_all(root.join("sub/empty")).unwrap();
        fs::write(root.join("a.txt"), "hello").unwrap();
        fs::write(root.join("sub/b.bin"), vec![7u8; (BLOCK_SIZE + 5) as usize]).unwrap();
        fs::write(root.join(".DS_Store"), "x").unwrap();
        fs::create_dir_all(root.join(VERSIONS_DIR)).unwrap();
        fs::write(root.join(VERSIONS_DIR).join("old~1.txt"), "x").unwrap();
        let first = scan(root, &HashMap::new()).unwrap();
        assert_eq!(
            paths(&first),
            ["+a.txt", "+sub", "+sub/b.bin", "+sub/empty"]
        );
        let big = first
            .changes
            .iter()
            .find_map(|c| match c {
                Change::Changed {
                    path,
                    kind: RecordKind::File { blocks, size, .. },
                    ..
                } if path == "sub/b.bin" => Some((blocks.len(), *size)),
                _ => None,
            })
            .unwrap();
        assert_eq!(big, (2, BLOCK_SIZE + 5));

        let known = known_from(&first);
        assert!(scan(root, &known).unwrap().changes.is_empty());
        std::thread::sleep(Duration::from_millis(20));
        fs::write(root.join("a.txt"), "hello!").unwrap();
        fs::remove_file(root.join("sub/b.bin")).unwrap();
        assert_eq!(
            paths(&scan(root, &known).unwrap()),
            ["+a.txt", "-sub/b.bin"]
        );
    }

    #[test]
    fn same_bytes_with_a_new_time_is_not_a_change() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("a"), "same").unwrap();
        let known = known_from(&scan(d.path(), &HashMap::new()).unwrap());
        std::thread::sleep(Duration::from_millis(20));
        fs::write(d.path().join("a"), "same").unwrap();
        assert_eq!(paths(&scan(d.path(), &known).unwrap()), ["~a"]);
    }

    #[test]
    fn an_emptied_folder_pauses_instead_of_deleting_everything() {
        let d = tempfile::tempdir().unwrap();
        for n in ["a", "b", "c"] {
            fs::write(d.path().join(n), n).unwrap();
        }
        let known = known_from(&scan(d.path(), &HashMap::new()).unwrap());
        for n in ["a", "b", "c"] {
            fs::remove_file(d.path().join(n)).unwrap();
        }
        assert!(scan(d.path(), &known).is_err());
        assert!(scan(&d.path().join("gone"), &known).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn links_are_never_followed() {
        let d = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("link")).unwrap();
        let s = scan(d.path(), &HashMap::new()).unwrap();
        assert!(s.changes.is_empty());
        assert_eq!(s.skipped, ["link"]);
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_written_through_links() {
        let d = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("sub")).unwrap();
        assert!(check_parents(d.path(), "sub/x.txt").is_err());
        assert!(check_parents(d.path(), "sub").is_err());
        fs::write(d.path().join("file"), "x").unwrap();
        assert!(check_parents(d.path(), "file/x.txt").is_err());
        assert!(check_parents(d.path(), "new/deep/x.txt").is_ok());
    }

    #[test]
    fn replaced_files_are_kept_and_pruned_later() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        fs::create_dir_all(root.join("x")).unwrap();
        fs::write(root.join("x/r.txt"), "old").unwrap();
        let mut inc = Incoming::create(root).unwrap();
        inc.write(b"new").unwrap();
        let stat = inc.finish(root, "x/r.txt", 1_700_000_000, false).unwrap();
        assert_eq!(fs::read_to_string(root.join("x/r.txt")).unwrap(), "new");
        assert_eq!(secs(&stat), 1_700_000_000);
        let kept: Vec<_> = fs::read_dir(root.join(VERSIONS_DIR).join("x"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(kept.len(), 1);
        assert!(
            kept[0].starts_with("r~") && kept[0].ends_with(".txt"),
            "{kept:?}"
        );
        assert!(unchanged(root, "x/r.txt", Some(stat)));
        assert_eq!(prune_versions(root, SystemTime::now()).unwrap(), 0);
        let later = SystemTime::now() + KEEP_VERSIONS + Duration::from_secs(60);
        assert_eq!(prune_versions(root, later).unwrap(), 1);
        // No temporary files are left behind.
        assert_eq!(fs::read_dir(root).unwrap().count(), 2);
    }
}
