//! The Shared folders page: invitations, the folders kept in step, and who's in them.

use std::collections::BTreeMap;

use iroh::PublicKey;
use swarmshare_proto::sync::FolderId;

use super::*;
use crate::sync::{FolderView, Folders, InviteView};

/// The "share a folder" or "members" editor.
pub struct FolderEdit {
    /// The folder whose members are changed; `None` when sharing a new one.
    folder: Option<FolderId>,
    root: Option<PathBuf>,
    /// Device -> (in the folder, can edit).
    members: BTreeMap<PublicKey, (bool, bool)>,
}

/// A place picked for a folder that already has files: waits for the user's OK.
struct Place {
    folder: FolderId,
    root: PathBuf,
    can_edit: bool,
    /// Moving a folder this device has joined, rather than accepting an invitation.
    moving: bool,
}

#[derive(Default)]
pub struct FoldersUi {
    edit: Option<FolderEdit>,
    confirm_leave: Option<FolderId>,
    confirm_place: Option<Place>,
    error: Option<String>,
}

fn who(snap: &Snapshot, me: &PublicKey, device: &PublicKey) -> String {
    if me == device {
        return "You".to_owned();
    }
    snap.contacts
        .iter()
        .find(|c| c.endpoint_id.as_ref() == Some(device))
        .map_or_else(
            || format!("Not your contact ({})", device.fmt_short()),
            |c| snap.book.label(c).to_owned(),
        )
}

fn role(can_edit: bool) -> &'static str {
    if can_edit {
        "Can edit"
    } else {
        "Can only receive"
    }
}

/// Received out of everything waiting, while anything is.
fn fraction(f: &FolderView) -> Option<f32> {
    (f.waiting > 0 && f.total > 0 && !f.removed && f.error.is_none())
        .then(|| f.received.min(f.total) as f32 / f.total as f32)
}

fn status(f: &FolderView) -> (String, Color32) {
    if f.removed {
        return (
            "You were removed from this folder. Its files stay on this computer.".into(),
            pal::warn(),
        );
    }
    if let Some(e) = &f.error {
        return (e.clone(), pal::err());
    }
    if let Some(b) = &f.busy {
        return (
            format!(
                "{b}… · {} of {} · {} left · {}/s{}",
                human(f.received),
                human(f.total),
                get::files(f.waiting as u32),
                get::human(f.rate),
                eta(f.total.saturating_sub(f.received), f.rate)
            ),
            pal::cyan(),
        );
    }
    if f.waiting > 0 {
        return (
            format!(
                "{} waiting ({}), for a member who has {} to be online",
                get::files(f.waiting as u32),
                human(f.waiting_bytes),
                if f.waiting == 1 { "it" } else { "them" }
            ),
            pal::warn(),
        );
    }
    let online = f.members.iter().filter(|m| m.connected).count() - 1;
    let who = match online {
        0 => "no other member online".to_owned(),
        1 => "1 other member online".to_owned(),
        n => format!("{n} other members online"),
    };
    (
        format!(
            "Up to date · {}, {} · {who}",
            get::files(f.files as u32),
            human(f.bytes)
        ),
        pal::ok(),
    )
}

impl App {
    pub(super) fn folders_page(&mut self, ui: &mut Ui, snap: &Snapshot) {
        page_title(
            ui,
            "Shared folders",
            "Folders kept the same on everyone's devices. Files go straight from device to device; no server keeps a copy.",
        );
        let (folders, invites) = self.engine.folders.view();
        if let Some(e) = &self.folders.error {
            ui.label(RichText::new(e).color(pal::err()));
            ui.add_space(6.0);
        }
        if !invites.is_empty() {
            section(ui, "Invitations");
            for i in &invites {
                self.invite_row(ui, snap, i);
            }
        }
        if self.folders.edit.is_some() {
            self.folder_editor(ui, snap, &folders);
        } else if primary(ui, "Share a folder…", true) {
            self.folders.error = None;
            self.folders.edit = Some(FolderEdit {
                folder: None,
                root: None,
                members: BTreeMap::new(),
            });
        }
        section(ui, "Your shared folders");
        if folders.is_empty() {
            empty_state(
                ui,
                "No shared folders yet",
                "Share a folder with contacts, and whatever anyone adds, changes or deletes in it reaches everyone.",
            );
        }
        for f in &folders {
            self.folder_row(ui, snap, f);
        }
    }

    fn invite_row(&mut self, ui: &mut Ui, snap: &Snapshot, i: &InviteView) {
        let me = self.engine.folders.id();
        card(ui, |ui| {
            ui.horizontal(|ui| {
                icon(ui, Icon::Folder, 30.0, pal::violet());
                ui.vertical(|ui| {
                    ui.label(RichText::new(&i.name).strong());
                    let from = if i.from == i.owner {
                        format!("Shared by {}", who(snap, &me, &i.owner))
                    } else {
                        format!(
                            "Shared by {}, passed on by {}",
                            who(snap, &me, &i.owner),
                            who(snap, &me, &i.from)
                        )
                    };
                    ui.label(
                        RichText::new(format!(
                            "{from} · {} members · you: {}",
                            i.members,
                            role(i.can_edit).to_lowercase()
                        ))
                        .small()
                        .color(pal::muted()),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if secondary(ui, "Decline") {
                        self.engine.folders.decline(i.folder);
                    }
                    if self.folders.confirm_place.is_none() && primary(ui, "Accept…", true) {
                        self.pick_place(i.folder, &i.name, i.can_edit, false);
                    }
                });
            });
            self.place_warning(ui, i.folder, &i.name);
        });
    }

    /// Asks where a folder should go. A place that already has files needs the user's OK first.
    fn pick_place(&mut self, folder: FolderId, name: &str, can_edit: bool, moving: bool) {
        let title = if moving {
            format!("Where should \u{201c}{name}\u{201d} go from now on?")
        } else {
            format!("Where should \u{201c}{name}\u{201d} go?")
        };
        let Some(picked) = rfd::FileDialog::new().set_title(title).pick_folder() else {
            return;
        };
        let place = Place {
            folder,
            root: Folders::target(&picked, name),
            can_edit,
            moving,
        };
        if Folders::has_files(&place.root) {
            self.folders.error = None;
            self.folders.confirm_place = Some(place);
        } else {
            self.place(place);
        }
    }

    fn place(&mut self, p: Place) {
        let folders = &self.engine.folders;
        let r = if p.moving {
            folders.move_to(p.folder, p.root)
        } else {
            folders.accept(p.folder, p.root)
        };
        self.folders.error = r.err().map(|e| format!("{e:#}"));
    }

    /// The warning about a picked place that already has files, with its buttons.
    fn place_warning(&mut self, ui: &mut Ui, folder: FolderId, name: &str) {
        let Some(p) = self
            .folders
            .confirm_place
            .as_ref()
            .filter(|p| p.folder == folder)
        else {
            return;
        };
        let rest = if p.can_edit {
            "A file there with the same name as a shared one but different content isn't \
             overwritten: both are kept, one with \u{201c}(conflict \u{2026})\u{201d} in its \
             name. The files already in it will also be shared with the other members."
        } else {
            "You can only receive in this folder: a file there with the same name as a shared \
             one is replaced by the shared version (yours is kept in the hidden \
             .swarmshare-versions folder for 30 days), and the other files stay on this \
             computer only."
        };
        let text = format!(
            "{} already exists and has files in it. {rest}",
            p.root.display()
        );
        ui.add_space(4.0);
        ui.label(RichText::new(text).small().color(pal::warn()));
        let yes = if p.moving {
            format!("Move \u{201c}{name}\u{201d} here")
        } else {
            format!("Join \u{201c}{name}\u{201d} here")
        };
        ui.horizontal(|ui| {
            if danger(ui, &yes)
                && let Some(p) = self.folders.confirm_place.take()
            {
                self.place(p);
            }
            if secondary(ui, "Cancel") {
                self.folders.confirm_place = None;
            }
        });
    }

    fn folder_row(&mut self, ui: &mut Ui, snap: &Snapshot, f: &FolderView) {
        let me = self.engine.folders.id();
        card(ui, |ui| {
            ui.horizontal(|ui| {
                icon(ui, Icon::Folder, 30.0, pal::cyan());
                let buttons = if f.mine { 380.0 } else { 260.0 };
                ui.vertical(|ui| {
                    ui.set_max_width((ui.available_width() - buttons).max(120.0));
                    ui.label(RichText::new(&f.name).strong());
                    ui.add(
                        egui::Label::new(
                            RichText::new(f.root.display().to_string())
                                .small()
                                .color(pal::faint()),
                        )
                        .truncate(),
                    )
                    .on_hover_text(f.root.display().to_string());
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if self.folders.confirm_leave == Some(f.id) {
                        let text = if f.mine { "Stop sharing" } else { "Leave" };
                        if danger(ui, text) {
                            self.folders.error = self
                                .engine
                                .folders
                                .leave(f.id)
                                .err()
                                .map(|e| format!("{e:#}"));
                            self.folders.confirm_leave = None;
                        }
                        if secondary(ui, "Keep") {
                            self.folders.confirm_leave = None;
                        }
                    } else {
                        let text = if f.mine { "Stop sharing" } else { "Leave" };
                        if secondary(ui, text) {
                            self.folders.confirm_leave = Some(f.id);
                        }
                        if !f.mine
                            && !f.removed
                            && self.folders.confirm_place.is_none()
                            && secondary(ui, "Move…")
                        {
                            self.pick_place(f.id, &f.name, f.can_edit, true);
                        }
                        if f.mine && !f.removed && secondary(ui, "Members") {
                            self.folders.error = None;
                            self.folders.edit = Some(FolderEdit {
                                folder: Some(f.id),
                                root: Some(f.root.clone()),
                                members: f
                                    .members
                                    .iter()
                                    .filter(|m| !m.owner)
                                    .map(|m| (m.device, (true, m.can_edit)))
                                    .collect(),
                            });
                        }
                        if secondary(ui, "Open") {
                            let _ = opener::open(&f.root);
                        }
                    }
                });
            });
            self.place_warning(ui, f.id, &f.name);
            if self.folders.confirm_leave == Some(f.id) {
                let text = if f.mine {
                    "Everyone stops receiving changes. Files stay on every device."
                } else {
                    "This computer stops receiving changes. Its files stay here."
                };
                ui.label(RichText::new(text).small().color(pal::warn()));
            }
            if let Some(done) = fraction(f) {
                ui.add(
                    egui::ProgressBar::new(done)
                        .desired_height(8.0)
                        .corner_radius(4)
                        .fill(if f.busy.is_some() {
                            pal::cyan()
                        } else {
                            pal::faint()
                        }),
                );
            }
            let (text, color) = status(f);
            ui.label(RichText::new(text).small().color(color));
            if !f.can_edit && !f.removed {
                let mut t = "You can only receive: changes you make here aren't shared, and are replaced by the next change from others.".to_owned();
                if f.not_shared > 0 {
                    t = format!("{t} ({} here so far.)", get::files(f.not_shared as u32));
                }
                ui.label(RichText::new(t).small().color(pal::muted()));
            }
            if f.skipped > 0 {
                ui.label(
                    RichText::new(format!(
                        "{} can't be shared (links, or names other systems don't allow).",
                        get::files(f.skipped as u32)
                    ))
                    .small()
                    .color(pal::muted()),
                );
            }
            ui.horizontal_wrapped(|ui| {
                for m in &f.members {
                    let dot = if m.connected { pal::ok() } else { pal::faint() };
                    let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 3.5, dot);
                    let mut name = who(snap, &me, &m.device);
                    if m.owner {
                        name.push_str(" (owner)");
                    } else if !m.can_edit {
                        name.push_str(" (receives only)");
                    }
                    ui.label(RichText::new(name).small().color(pal::muted()));
                    ui.add_space(8.0);
                }
            });
        });
    }

    fn folder_editor(&mut self, ui: &mut Ui, snap: &Snapshot, folders: &[FolderView]) {
        let me = self.engine.folders.id();
        let Some(edit) = &mut self.folders.edit else {
            return;
        };
        let mut close = false;
        let mut result: Option<Result<()>> = None;
        card(ui, |ui| {
            let title = match edit.folder {
                None => "Share a folder".to_owned(),
                Some(id) => format!(
                    "Members of \u{201c}{}\u{201d}",
                    folders.iter().find(|f| f.id == id).map_or("", |f| &f.name)
                ),
            };
            ui.label(RichText::new(title).strong());
            if edit.folder.is_none() {
                ui.horizontal(|ui| {
                    let text = edit
                        .root
                        .as_ref()
                        .map_or("No folder chosen".to_owned(), |p| p.display().to_string());
                    ui.label(RichText::new(text).color(pal::muted()));
                    if secondary(ui, "Choose folder…")
                        && let Some(p) = rfd::FileDialog::new().pick_folder()
                    {
                        edit.root = Some(p);
                    }
                });
            }
            ui.add_space(6.0);
            ui.label(RichText::new("Who's in it").small().color(pal::faint()));
            // Contacts, and members who are someone else's contacts.
            let mut rows: Vec<(PublicKey, String)> = snap
                .mutual_contacts()
                .filter_map(|c| c.endpoint_id.map(|e| (e, snap.book.label(c).to_owned())))
                .collect();
            for d in edit.members.keys() {
                if !rows.iter().any(|r| r.0 == *d) {
                    rows.push((*d, who(snap, &me, d)));
                }
            }
            if rows.is_empty() {
                ui.label(
                    RichText::new("Add contacts first: folders are shared with contacts.")
                        .color(pal::muted()),
                );
            }
            for (device, name) in rows {
                let entry = edit.members.entry(device).or_insert((false, true));
                ui.horizontal(|ui| {
                    ui.checkbox(&mut entry.0, name);
                    if entry.0 {
                        egui::ComboBox::from_id_salt(("role", device))
                            .selected_text(role(entry.1))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut entry.1, true, role(true));
                                ui.selectable_value(&mut entry.1, false, role(false));
                            });
                    }
                });
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let members: Vec<(PublicKey, bool)> = edit
                    .members
                    .iter()
                    .filter(|(_, (on, _))| *on)
                    .map(|(d, (_, e))| (*d, *e))
                    .collect();
                let label = if edit.folder.is_some() {
                    "Save"
                } else {
                    "Share"
                };
                let ready = edit.root.is_some() && (edit.folder.is_some() || !members.is_empty());
                if primary(ui, label, ready) {
                    result = Some(match edit.folder {
                        Some(id) => self.engine.folders.set_members(id, members),
                        None => self
                            .engine
                            .folders
                            .create(edit.root.clone().expect("checked"), members)
                            .map(|_| ()),
                    });
                }
                if secondary(ui, "Cancel") {
                    close = true;
                }
            });
        });
        match result {
            Some(Ok(())) => close = true,
            Some(Err(e)) => self.folders.error = Some(format!("{e:#}")),
            None => {}
        }
        if close {
            self.folders.edit = None;
        }
    }
}
