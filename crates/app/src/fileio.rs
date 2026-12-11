//! Positional file I/O that works the same on Unix and Windows, plus chunk hashing.

use std::{fs::File, io, path::Path};

use anyhow::{Context, Result};
use swarmshare_proto::{DEFAULT_CHUNK_SIZE, Hash, Manifest, validate_file_name};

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

/// Reads chunk `index` of `manifest` from `file`.
pub fn read_chunk(file: &File, manifest: &Manifest, index: u64) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; manifest.chunk_len(index) as usize];
    read_exact_at(file, &mut buf, index * manifest.chunk_size as u64)?;
    Ok(buf)
}

/// Hashes a file into a single-file [`Manifest`]. Blocking: call from `spawn_blocking`.
pub fn build_manifest(path: &Path) -> Result<Manifest> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("file name is not valid UTF-8")?
        .to_owned();
    validate_file_name(&name)?;
    let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let size = file.metadata()?.len();
    let chunk_size = DEFAULT_CHUNK_SIZE;
    let mut manifest = Manifest {
        version: Manifest::VERSION,
        name,
        size,
        chunk_size,
        chunks: Vec::with_capacity(Manifest::chunk_count(size, chunk_size) as usize),
    };
    for index in 0..Manifest::chunk_count(size, chunk_size) {
        let data = read_chunk(&file, &manifest, index)?;
        manifest.chunks.push(hash_chunk(&data));
    }
    manifest.validate()?;
    Ok(manifest)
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

        let m = build_manifest(&path).unwrap();
        assert_eq!(m.size, data.len() as u64);
        assert_eq!(m.chunks.len(), 3);
        assert_eq!(
            m.chunks[2],
            hash_chunk(&data[2 * DEFAULT_CHUNK_SIZE as usize..])
        );

        let file = File::open(&path).unwrap();
        assert_eq!(read_chunk(&file, &m, 2).unwrap().len(), 123);
    }

    #[test]
    fn empty_file_has_no_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.txt");
        File::create(&path).unwrap();
        let m = build_manifest(&path).unwrap();
        assert_eq!((m.size, m.chunks.len()), (0, 0));
    }
}
