//! Folder shares.
//!
//! A folder is sent as one stream: the contents of all its files, one after the other, cut
//! into chunks like a single file. Small files therefore share chunks instead of each
//! costing a round trip. The [`FileList`] says how to split the stream up again. It is
//! itself sent as one extra chunk after the data, so the manifest covers its hash too.
//!
//! Everything in a list comes from a peer: [`FileList::validate`] must pass before any of
//! its paths touch the disk.

use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{MAX_FRAME, validate_file_name};

/// Most files and empty folders in one share.
pub const MAX_ENTRIES: usize = 200_000;
/// Deepest nesting.
pub const MAX_DEPTH: usize = 64;
/// Longest relative path in bytes.
pub const MAX_PATH_LEN: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileList {
    /// In stream order.
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Relative to the shared folder, separated by `/` on every system.
    pub path: String,
    pub kind: EntryKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryKind {
    File {
        size: u64,
        /// Only meaningful on Unix.
        executable: bool,
    },
    /// A folder with nothing in it; others are implied by their files.
    EmptyDir,
}

impl FileList {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let bytes = postcard::to_stdvec(self)?;
        ensure!(bytes.len() <= MAX_FRAME, "the folder has too many files");
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        postcard::from_bytes(bytes).context("malformed file list")
    }

    pub fn file_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::File { .. }))
            .count()
    }

    /// Rejects lists that could write outside the folder, can't be stored faithfully on
    /// every system, or don't add up to `total` bytes.
    pub fn validate(&self, total: u64) -> Result<()> {
        ensure!(
            self.entries.len() <= MAX_ENTRIES,
            "the folder has more than {MAX_ENTRIES} files"
        );
        let mut sum = 0u64;
        // Windows and macOS ignore case, so names that differ only by case would
        // overwrite each other.
        let mut leaves = HashSet::new();
        let mut dirs = HashSet::new();
        for e in &self.entries {
            ensure!(e.path.len() <= MAX_PATH_LEN, "{:?}: path too long", e.path);
            let mut depth = 0;
            for part in e.path.split('/') {
                validate_file_name(part).with_context(|| format!("{:?}", e.path))?;
                depth += 1;
            }
            ensure!(
                depth <= MAX_DEPTH,
                "{:?}: folders nested too deeply",
                e.path
            );
            let folded = e.path.to_lowercase();
            for (i, _) in folded.match_indices('/') {
                if !dirs.contains(&folded[..i]) {
                    dirs.insert(folded[..i].to_owned());
                }
            }
            ensure!(
                leaves.insert(folded),
                "{:?} exists twice, differing only in upper and lower case",
                e.path
            );
            if let EntryKind::File { size, .. } = e.kind {
                sum = sum.checked_add(size).context("file sizes overflow")?;
            }
        }
        if let Some(clash) = leaves.intersection(&dirs).next() {
            anyhow::bail!("{clash:?} is listed as both a file and a folder");
        }
        ensure!(sum == total, "file sizes don't match the folder size");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(paths: &[&str]) -> FileList {
        FileList {
            entries: paths
                .iter()
                .map(|p| Entry {
                    path: p.to_string(),
                    kind: EntryKind::File {
                        size: 1,
                        executable: false,
                    },
                })
                .collect(),
        }
    }

    fn ok(paths: &[&str]) -> bool {
        list(paths).validate(paths.len() as u64).is_ok()
    }

    #[test]
    fn accepts_ordinary_folders() {
        assert!(ok(&[]));
        assert!(ok(&[
            "a.txt",
            "sub/a.txt",
            "sub/deep/日本語.txt",
            ".hidden"
        ]));
        let l = list(&["a", "b/c"]);
        assert_eq!(FileList::decode(&l.encode().unwrap()).unwrap(), l);
    }

    #[test]
    fn rejects_paths_that_escape() {
        for bad in [
            "../x",
            "a/../../x",
            "/etc/passwd",
            "a//b",
            "a/",
            "",
            ".",
            "a/./b",
            "..\\x",
            "C:/x",
            "C:\\x",
            "a/b:stream",
            "a/CON",
            "nul.txt/x",
            "a./b",
            "a\0b",
            "\\\\server\\x",
        ] {
            assert!(!ok(&[bad]), "{bad:?} should be rejected");
        }
        let deep = vec!["d"; MAX_DEPTH + 1].join("/");
        assert!(!ok(&[&deep]));
        let long = vec!["d".repeat(200); 30].join("/");
        assert!(!ok(&[&long]));
    }

    #[test]
    fn rejects_files_that_would_overwrite_each_other() {
        assert!(!ok(&["a.txt", "a.txt"]));
        assert!(!ok(&["a.txt", "A.TXT"]));
        assert!(!ok(&["Sub/x", "sub/X"]));
        assert!(!ok(&["a", "a/b"]));
        assert!(!ok(&["A/b", "a"]));
        let mut l = list(&["a/b"]);
        l.entries.push(Entry {
            path: "a".into(),
            kind: EntryKind::EmptyDir,
        });
        assert!(l.validate(1).is_err(), "a folder listed as empty isn't");
    }

    #[test]
    fn sizes_must_add_up() {
        let mut l = list(&["a", "b"]);
        assert!(l.validate(3).is_err());
        l.entries[0].kind = EntryKind::File {
            size: u64::MAX,
            executable: false,
        };
        assert!(l.validate(0).is_err(), "overflow");
    }
}
