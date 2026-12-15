//! The contact book: this device's own names for contacts, and groups of contacts.
//!
//! Stored only on this device and never sent to the coordinator or to contacts. The desktop
//! app and the command line share the file, so every change re-reads it first.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use swarmshare_proto::api::{Contact, ContactState, MAX_DEVICE_NAME};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Book {
    /// Device ID → friendly name.
    #[serde(default)]
    names: BTreeMap<String, String>,
    #[serde(default)]
    groups: Vec<Group>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub name: String,
    /// Device IDs.
    pub members: BTreeSet<String>,
}

fn file(data_dir: &Path) -> PathBuf {
    data_dir.join("contact-book.json")
}

impl Book {
    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = file(data_dir);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("{} is damaged", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Applies a change and saves it. Nothing is written if the change fails, or if the
    /// existing file can't be read (so a damaged book is never silently replaced).
    pub fn update(data_dir: &Path, change: impl FnOnce(&mut Book) -> Result<()>) -> Result<Self> {
        let mut book = Self::load(data_dir)?;
        change(&mut book)?;
        crate::coordinator::write_atomic(&file(data_dir), &serde_json::to_vec_pretty(&book)?)
            .context("saving the contact book")?;
        Ok(book)
    }

    /// The friendly name for a device, if one was set.
    pub fn name(&self, device_id: &str) -> Option<&str> {
        self.names.get(device_id).map(String::as_str)
    }

    /// What to call a contact: friendly name, else their device's name, else the Device ID.
    pub fn label<'a>(&'a self, c: &'a Contact) -> &'a str {
        self.name(&c.device_id)
            .or(c.name.as_deref())
            .unwrap_or(&c.device_id)
    }

    /// Like [`label`](Self::label), for a Device ID that may not be a contact any more.
    pub fn label_for(&self, contacts: &[Contact], device_id: &str) -> String {
        contacts
            .iter()
            .find(|c| c.device_id == device_id)
            .map_or_else(
                || self.name(device_id).unwrap_or(device_id),
                |c| self.label(c),
            )
            .to_owned()
    }

    /// Sets a friendly name; an empty one goes back to the device's own name.
    pub fn set_name(&mut self, device_id: &str, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            self.names.remove(device_id);
        } else {
            validate(name)?;
            self.names.insert(device_id.to_owned(), name.to_owned());
        }
        Ok(())
    }

    /// Drops everything about a removed contact, so that adding the device again later
    /// doesn't quietly put it back into groups.
    pub fn forget(&mut self, device_id: &str) {
        self.names.remove(device_id);
        for g in &mut self.groups {
            g.members.remove(device_id);
        }
    }

    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    pub fn group(&self, name: &str) -> Option<&Group> {
        self.position(name).map(|i| &self.groups[i])
    }

    /// Like [`group`](Self::group), but an unknown name is an error.
    pub fn expect_group(&self, name: &str) -> Result<&Group> {
        self.group(name)
            .with_context(|| format!("there is no group called \"{}\"", name.trim()))
    }

    /// Creates a group, or replaces the one called `original`. Names are unique, ignoring case.
    pub fn save_group(
        &mut self,
        original: Option<&str>,
        name: &str,
        members: BTreeSet<String>,
    ) -> Result<()> {
        let name = name.trim();
        validate(name)?;
        let current = match original {
            Some(o) => Some(
                self.position(o)
                    .with_context(|| format!("there is no group called \"{o}\""))?,
            ),
            None => None,
        };
        if let Some(taken) = self.position(name)
            && Some(taken) != current
        {
            bail!("there is already a group called \"{name}\"");
        }
        let group = Group {
            name: name.to_owned(),
            members,
        };
        match current {
            Some(i) => self.groups[i] = group,
            None => self.groups.push(group),
        }
        self.groups.sort_by_key(|g| g.name.to_lowercase());
        Ok(())
    }

    pub fn delete_group(&mut self, name: &str) -> Result<()> {
        self.expect_group(name)?;
        let i = self.position(name).expect("just found");
        self.groups.remove(i);
        Ok(())
    }

    fn position(&self, name: &str) -> Option<usize> {
        let name = name.trim().to_lowercase();
        self.groups
            .iter()
            .position(|g| g.name.to_lowercase() == name)
    }
}

fn validate(name: &str) -> Result<()> {
    ensure!(!name.is_empty(), "the name is empty");
    ensure!(
        name.chars().count() <= MAX_DEVICE_NAME,
        "the name is longer than {MAX_DEVICE_NAME} characters"
    );
    ensure!(
        !name.chars().any(char::is_control),
        "the name contains control characters"
    );
    Ok(())
}

/// When a contact was added, e.g. "Connected since 11 Dec 2026". `None` when the
/// coordinator is too old to say.
pub fn since(c: &Contact) -> Option<String> {
    let what = match c.state {
        ContactState::Mutual => "Connected since",
        ContactState::Outgoing => "Request sent",
        ContactState::Incoming => "Request received",
    };
    Some(format!("{what} {}", local(c.created_at?, "%-d %b %Y")?))
}

/// The same moment with the time of day, e.g. "11 Dec 2026, 14:05".
pub fn since_exact(c: &Contact) -> Option<String> {
    local(c.created_at?, "%-d %b %Y, %H:%M")
}

fn local(unix: u64, format: &str) -> Option<String> {
    let at = chrono::DateTime::from_timestamp(i64::try_from(unix).ok()?, 0)?;
    Some(at.with_timezone(&chrono::Local).format(format).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn contact(id: &str, name: Option<&str>) -> Contact {
        Contact {
            device_id: id.into(),
            state: ContactState::Mutual,
            name: name.map(Into::into),
            endpoint_id: None,
            created_at: Some(1_765_430_000),
            last_seen: None,
        }
    }

    #[test]
    fn names_survive_a_reload_and_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let c = contact("AAAA", Some("DESKTOP-1"));
        let book = Book::update(dir.path(), |b| b.set_name("AAAA", "  Mum ")).unwrap();
        assert_eq!(book.label(&c), "Mum");
        assert_eq!(Book::load(dir.path()).unwrap(), book);

        let book = Book::update(dir.path(), |b| b.set_name("AAAA", " ")).unwrap();
        assert_eq!(book.label(&c), "DESKTOP-1");
        assert_eq!(book.label(&contact("BBBB", None)), "BBBB");
        assert_eq!(book.label_for(&[], "CCCC"), "CCCC");
    }

    #[test]
    fn groups_have_unique_names() {
        let mut b = Book::default();
        b.save_group(None, "Family", ids(&["A", "B"])).unwrap();
        assert!(b.save_group(None, " family ", ids(&[])).is_err());
        b.save_group(None, "Work", ids(&["C"])).unwrap();
        assert!(b.save_group(Some("Work"), "FAMILY", ids(&["C"])).is_err());
        // Changing only the case of a group's own name is fine.
        b.save_group(Some("family"), "FAMILY", ids(&["A"])).unwrap();
        assert_eq!(b.group("family").unwrap().members, ids(&["A"]));
        assert!(b.save_group(Some("gone"), "x", ids(&[])).is_err());
        assert!(b.save_group(None, " ", ids(&[])).is_err());
        b.delete_group("work").unwrap();
        assert!(b.delete_group("work").is_err());
        assert_eq!(b.groups().len(), 1);
    }

    #[test]
    fn forgetting_a_contact_leaves_groups() {
        let mut b = Book::default();
        b.set_name("A", "Mum").unwrap();
        b.save_group(None, "Family", ids(&["A", "B"])).unwrap();
        b.forget("A");
        assert_eq!(b.name("A"), None);
        assert_eq!(b.group("Family").unwrap().members, ids(&["B"]));
    }

    #[test]
    fn a_damaged_book_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(file(dir.path()), b"{oops").unwrap();
        assert!(Book::update(dir.path(), |b| b.set_name("A", "x")).is_err());
        assert_eq!(std::fs::read(file(dir.path())).unwrap(), b"{oops");
    }

    #[test]
    fn dates_are_optional() {
        let mut c = contact("A", None);
        assert!(since(&c).unwrap().starts_with("Connected since "));
        assert!(since(&c).unwrap().ends_with(" Dec 2025"));
        c.created_at = None;
        assert_eq!(since(&c), None);
    }
}
