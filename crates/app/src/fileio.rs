//! Positional file I/O that works the same on Unix and Windows, plus chunk hashing.

use std::{
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use swarmshare_proto::{
    DEFAULT_CHUNK_SIZE, Hash, Manifest,
    folder::{Entry, EntryKind, FileList, MAX_DEPTH, MAX_ENTRIES},
    validate_file_name,
};

#[cfg(unix)]
pub fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(unix)]
pub fn write_all_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
}

#[cfg(windows)]
pub fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_write(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn hash_chunk(data: &[u8]) -> Hash {
    *blake3::hash(data).as_bytes()
}

/// Where a share's bytes live: one file, or all the files of a folder in a row.
#[derive(Debug)]
pub enum Store {
    File(File),
    /// Sorted by `start`; empty files are left out. Files are opened as needed, since a
    /// folder can hold more than a process may keep open (and Windows can't rename a
    /// folder while a file in it is open).
    Folder(Vec<Span>),
}

/// One file's place in a folder's stream.
#[derive(Debug)]
pub struct Span {
    path: PathBuf,
    start: u64,
    len: u64,
}

impl Store {
    pub fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        match self {
            Store::File(file) => read_exact_at(file, buf, offset),
            Store::Folder(spans) => each_piece(spans, offset, buf.len(), |span, at, range| {
                read_exact_at(&File::open(&span.path)?, &mut buf[range], at)
            }),
        }
    }

    pub fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        match self {
            Store::File(file) => write_all_at(file, buf, offset),
            Store::Folder(spans) => each_piece(spans, offset, buf.len(), |span, at, range| {
                let file = OpenOptions::new().write(true).open(&span.path)?;
                write_all_at(&file, &buf[range], at)
            }),
        }
    }

    /// Reads chunk `index` of `manifest`.
    pub fn read_chunk(&self, manifest: &Manifest, index: u64) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; manifest.chunk_len(index) as usize];
        self.read_exact_at(&mut buf, index * manifest.chunk_size as u64)?;
        Ok(buf)
    }

    /// Makes sure everything written is really on disk.
    pub fn sync(&self) -> io::Result<()> {
        // Syncing is slow (milliseconds per file), so folders with a great many files are
        // left to the operating system.
        const MAX_SYNCED: usize = 2000;
        match self {
            Store::File(file) => file.sync_all(),
            Store::Folder(spans) if spans.len() <= MAX_SYNCED => {
                for s in spans {
                    OpenOptions::new().write(true).open(&s.path)?.sync_all()?;
                }
                Ok(())
            }
            Store::Folder(_) => Ok(()),
        }
    }
}

/// Splits `len` bytes at `offset` of a folder's stream into per-file pieces: calls
/// `f(file, position in the file, range in the buffer)`.
fn each_piece(
    spans: &[Span],
    offset: u64,
    len: usize,
    mut f: impl FnMut(&Span, u64, std::ops::Range<usize>) -> io::Result<()>,
) -> io::Result<()> {
    let first = spans.partition_point(|s| s.start + s.len <= offset);
    let mut done = 0usize;
    for span in &spans[first..] {
        if done == len {
            break;
        }
        let at = offset + done as u64 - span.start;
        let n = (span.len - at).min((len - done) as u64) as usize;
        f(span, at, done..done + n)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", span.path.display())))?;
        done += n;
    }
    if done < len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn spans(root: &Path, list: &FileList) -> Vec<Span> {
    let mut start = 0;
    let mut out = Vec::new();
    for e in &list.entries {
        if let EntryKind::File { size, .. } = e.kind
            && size > 0
        {
            out.push(Span {
                path: local_path(root, &e.path),
                start,
                len: size,
            });
            start += size;
        }
    }
    out
}

/// A (validated) list path on this system.
fn local_path(root: &Path, path: &str) -> PathBuf {
    let mut out = root.to_owned();
    out.extend(path.split('/'));
    out
}

/// A file or folder that is ready to be shared.
#[derive(Debug)]
pub struct Source {
    pub manifest: Manifest,
    pub store: Store,
    /// For a folder: the encoded file list, and how many files it has.
    pub list: Option<(Vec<u8>, usize)>,
    /// Links and other special files in the folder that were left out.
    pub skipped: usize,
}

/// Hashes a file or folder. Blocking: call from `spawn_blocking`.
pub fn open_source(path: &Path) -> Result<Source> {
    let meta =
        std::fs::metadata(path).with_context(|| format!("cannot open {}", path.display()))?;
    if !meta.is_dir() {
        ensure!(meta.is_file(), "{} is not a file or folder", path.display());
        let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let store = Store::File(file);
        let manifest = hash(share_name(path)?, Manifest::VERSION, meta.len(), &store)?;
        manifest.validate()?;
        return Ok(Source {
            manifest,
            store,
            list: None,
            skipped: 0,
        });
    }

    // `.` and `..` have no name of their own.
    let name = match share_name(path) {
        Ok(name) => name,
        Err(_) => share_name(&path.canonicalize()?)?,
    };
    let (list, skipped) = scan_folder(path)?;
    let size = list
        .entries
        .iter()
        .map(|e| match e.kind {
            EntryKind::File { size, .. } => size,
            EntryKind::EmptyDir => 0,
        })
        .sum();
    list.validate(size)
        .map_err(|e| e.context("this folder can't be sent"))?;
    let encoded = list.encode()?;
    let store = Store::Folder(spans(path, &list));
    let mut manifest = hash(name, Manifest::FOLDER_VERSION, size, &store)?;
    manifest.chunks.push(hash_chunk(&encoded));
    manifest.validate()?;
    Ok(Source {
        manifest,
        store,
        list: Some((encoded, list.file_count())),
        skipped,
    })
}

fn share_name(path: &Path) -> Result<String> {
    let name = path
        .file_name()
        .context("it has no name")?
        .to_str()
        .context("file name is not valid UTF-8")?
        .to_owned();
    validate_file_name(&name)?;
    Ok(name)
}

fn hash(name: String, version: u16, size: u64, store: &Store) -> Result<Manifest> {
    let chunk_size = DEFAULT_CHUNK_SIZE;
    let count = Manifest::chunk_count(size, chunk_size);
    let mut manifest = Manifest {
        version,
        name,
        size,
        chunk_size,
        chunks: Vec::with_capacity(count as usize + 1),
    };
    for index in 0..count {
        let data = store.read_chunk(&manifest, index)?;
        manifest.chunks.push(hash_chunk(&data));
    }
    Ok(manifest)
}

/// Lists everything in a folder, plus how many links and special files were left out.
/// Links are never followed: they could lead outside the folder, or in circles.
fn scan_folder(root: &Path) -> Result<(FileList, usize)> {
    let mut entries = Vec::new();
    let mut skipped = 0;
    let mut todo = vec![(root.to_owned(), String::new(), 0)];
    while let Some((dir, prefix, depth)) = todo.pop() {
        ensure!(
            depth < MAX_DEPTH,
            "{}: folders nested too deeply",
            dir.display()
        );
        let reading = || format!("cannot read {}", dir.display());
        let mut empty = true;
        for item in std::fs::read_dir(&dir).with_context(reading)? {
            let item = item.with_context(reading)?;
            let file_name = item.file_name();
            let name = file_name
                .to_str()
                .with_context(|| format!("{}: name is not valid UTF-8", item.path().display()))?;
            let meta = std::fs::symlink_metadata(item.path()).with_context(reading)?;
            if meta.is_symlink() || !(meta.is_dir() || meta.is_file()) {
                skipped += 1;
                continue;
            }
            // Folder settings that mean nothing on another computer.
            if meta.is_file() && matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini") {
                continue;
            }
            empty = false;
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            if meta.is_dir() {
                todo.push((item.path(), path, depth + 1));
            } else {
                entries.push(Entry {
                    path,
                    kind: EntryKind::File {
                        size: meta.len(),
                        executable: is_executable(&meta),
                    },
                });
            }
        }
        if empty && !prefix.is_empty() {
            entries.push(Entry {
                path: prefix,
                kind: EntryKind::EmptyDir,
            });
        }
        ensure!(
            entries.len() <= MAX_ENTRIES,
            "the folder has more than {MAX_ENTRIES} files"
        );
    }
    // The same folder always gives the same share, whatever order the disk lists it in.
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((FileList { entries }, skipped))
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn make_executable(file: &File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = file.metadata()?.permissions().mode();
    // Whoever may read it may run it.
    file.set_permissions(std::fs::Permissions::from_mode(
        mode | ((mode & 0o444) >> 2),
    ))
}

#[cfg(not(unix))]
fn make_executable(_file: &File) -> io::Result<()> {
    Ok(())
}

/// Opens a received file or folder for reading, trusting that it matches `manifest` (every
/// chunk read is checked against its hash before it is sent anywhere). Nothing is created.
///
/// `list` must be validated.
pub fn open_received(
    path: &Path,
    manifest: &Manifest,
    list: Option<&FileList>,
) -> io::Result<Store> {
    match list {
        Some(list) => {
            if !path.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "the folder is gone",
                ));
            }
            Ok(Store::Folder(spans(path, list)))
        }
        None => {
            let file = File::open(path)?;
            if file.metadata()?.len() != manifest.size {
                return Err(io::Error::other("the file has changed"));
            }
            Ok(Store::File(file))
        }
    }
}

/// Lays out a folder for downloading into `root`: every file at its full size. Returns
/// whether `root` was there before, i.e. may already hold some of the data.
///
/// `list` must be validated.
pub fn create_folder(root: &Path, list: &FileList) -> io::Result<(Store, bool)> {
    let resumed = match std::fs::create_dir(root) {
        Ok(()) => false,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && root.is_dir() => true,
        Err(e) => return Err(e),
    };
    let mut options = OpenOptions::new();
    options.write(true);
    if resumed {
        options.create(true).truncate(false);
    } else {
        // Two names this system considers the same must not share a file.
        options.create_new(true);
    }
    let mut last_parent = PathBuf::new();
    for e in &list.entries {
        let path = local_path(root, &e.path);
        let result = match e.kind {
            EntryKind::EmptyDir => std::fs::create_dir_all(&path),
            EntryKind::File { size, executable } => (|| {
                let parent = path.parent().expect("inside root");
                if parent != last_parent {
                    std::fs::create_dir_all(parent)?;
                    last_parent = parent.to_owned();
                }
                let file = options.open(&path)?;
                file.set_len(size)?;
                if executable {
                    make_executable(&file)?;
                }
                Ok(())
            })(),
        };
        result.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    }
    Ok((Store::Folder(spans(root, list)), resumed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn manifest_of_file_matches_chunk_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        let data: Vec<u8> = (0..(DEFAULT_CHUNK_SIZE as usize * 2 + 123))
            .map(|i| (i % 251) as u8)
            .collect();
        File::create(&path).unwrap().write_all(&data).unwrap();

        let source = open_source(&path).unwrap();
        let m = &source.manifest;
        assert_eq!(m.version, Manifest::VERSION);
        assert_eq!(m.size, data.len() as u64);
        assert_eq!(m.chunks.len(), 3);
        assert_eq!(
            m.chunks[2],
            hash_chunk(&data[2 * DEFAULT_CHUNK_SIZE as usize..])
        );

        assert_eq!(source.store.read_chunk(m, 2).unwrap().len(), 123);
    }

    #[test]
    fn empty_file_has_no_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.txt");
        File::create(&path).unwrap();
        let m = open_source(&path).unwrap().manifest;
        assert_eq!((m.size, m.chunks.len()), (0, 0));
    }

    #[test]
    fn folder_stream_crosses_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Stuff");
        std::fs::create_dir_all(root.join("sub/empty")).unwrap();
        std::fs::write(root.join("a"), b"abc").unwrap();
        std::fs::write(root.join("b"), b"").unwrap();
        std::fs::write(root.join("sub/c"), b"defgh").unwrap();
        std::fs::write(root.join(".DS_Store"), b"junk").unwrap();

        let s = open_source(&root).unwrap();
        assert_eq!((s.manifest.name.as_str(), s.manifest.size), ("Stuff", 8));
        let (encoded, files) = s.list.as_ref().unwrap();
        assert_eq!(*files, 3);
        let list = FileList::decode(encoded).unwrap();
        let paths: Vec<_> = list.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["a", "b", "sub/c", "sub/empty"]);
        assert_eq!(s.store.read_chunk(&s.manifest, 0).unwrap(), b"abcdefgh");

        let mut buf = [0; 4];
        s.store.read_exact_at(&mut buf, 2).unwrap();
        assert_eq!(&buf, b"cdef");
        assert!(s.store.read_exact_at(&mut buf, 5).is_err(), "past the end");

        // And back again.
        let copy = dir.path().join("copy");
        let (store, resumed) = create_folder(&copy, &list).unwrap();
        assert!(!resumed);
        store.write_all_at(b"ab", 0).unwrap();
        store.write_all_at(b"cdefgh", 2).unwrap();
        store.sync().unwrap();
        assert_eq!(std::fs::read(copy.join("a")).unwrap(), b"abc");
        assert_eq!(std::fs::read(copy.join("b")).unwrap(), b"");
        assert_eq!(std::fs::read(copy.join("sub/c")).unwrap(), b"defgh");
        assert!(copy.join("sub/empty").is_dir());
        assert!(create_folder(&copy, &list).unwrap().1);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret"), b"secret").unwrap();
        let root = dir.path().join("Stuff");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a"), b"a").unwrap();
        std::os::unix::fs::symlink("../secret", root.join("link")).unwrap();
        std::os::unix::fs::symlink(".", root.join("loop")).unwrap();
        let s = open_source(&root).unwrap();
        assert_eq!((s.manifest.size, s.skipped), (1, 2));
    }
}
