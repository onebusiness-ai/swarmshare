//! The Chats page: conversations on the left, the open one on the right.

use std::{
    collections::{BTreeSet, HashMap},
    time::Instant,
};

use chrono::{DateTime, Local, TimeZone};
use swarmshare_proto::chat::{Attachment, GroupEvent, GroupInfo, MAX_TEXT, Member, MessageRef};

use super::*;
use crate::{
    chat::{Content, ConversationView, MessageView, Tick, thumb},
    engine::TransferView,
    net::Route,
};

/// This device's bubbles.
const LIST_WIDTH: f32 = 310.0;
const QUICK_REACTIONS: [&str; 6] = ["👍", "❤", "😂", "😮", "😢", "🙏"];
/// Typing signs go out at most this often.
const TYPING_EVERY: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Default)]
pub struct ChatsUi {
    pub open: Option<ConversationId>,
    drafts: HashMap<ConversationId, String>,
    /// Picking a contact for a new chat.
    picking: bool,
    /// Making a group: its name and the contacts picked.
    new_group: Option<(String, BTreeSet<PublicKey>)>,
    /// Showing the open group's members and settings.
    info: bool,
    /// Adding members to the open group.
    adding: Option<BTreeSet<PublicKey>>,
    rename: Option<String>,
    confirm_delete: bool,
    confirm_leave: bool,
    show_archived: bool,
    search: String,
    reply_to: Option<(MessageRef, String)>,
    editing: Option<MessageRef>,
    last_typing: Option<Instant>,
    thumbs: HashMap<MessageRef, egui::TextureHandle>,
    error: Option<String>,
}

fn local(ms: u64) -> Option<DateTime<Local>> {
    Local.timestamp_millis_opt(i64::try_from(ms).ok()?).single()
}

/// "14:05".
fn clock(ms: u64) -> String {
    local(ms).map_or_else(String::new, |t| t.format("%H:%M").to_string())
}

/// For the list: the time today, "Yesterday", the weekday this week, else the date.
fn when(ms: u64) -> String {
    let (Some(t), now) = (local(ms), Local::now()) else {
        return String::new();
    };
    match (now.date_naive() - t.date_naive()).num_days() {
        ..=0 => t.format("%H:%M").to_string(),
        1 => "Yesterday".into(),
        2..=6 => t.format("%A").to_string(),
        _ => t.format("%-d %b %Y").to_string(),
    }
}

/// Between messages from different days.
fn day(ms: u64) -> String {
    let (Some(t), now) = (local(ms), Local::now()) else {
        return String::new();
    };
    match (now.date_naive() - t.date_naive()).num_days() {
        ..=0 => "Today".into(),
        1 => "Yesterday".into(),
        2..=6 => t.format("%A").to_string(),
        _ => t.format("%A, %-d %B %Y").to_string(),
    }
}

/// The contact's name as this device knows it.
pub fn peer_name(snap: &Snapshot, peer: &PublicKey) -> String {
    snap.contacts
        .iter()
        .find(|c| c.endpoint_id.as_ref() == Some(peer))
        .map_or_else(
            || peer.fmt_short().to_string(),
            |c| snap.book.label(c).to_owned(),
        )
}

/// A member's name: the contact book's for contacts, else the name their device shows.
pub fn member_name(snap: &Snapshot, group: Option<&GroupInfo>, key: &PublicKey) -> String {
    if let Some(c) = peer_contact(snap, key) {
        return snap.book.label(c).to_owned();
    }
    group
        .and_then(|g| g.member_name(key))
        .filter(|n| !n.is_empty())
        .map_or_else(|| key.fmt_short().to_string(), str::to_owned)
}

fn peer_contact<'a>(snap: &'a Snapshot, peer: &PublicKey) -> Option<&'a Contact> {
    snap.contacts
        .iter()
        .find(|c| c.endpoint_id.as_ref() == Some(peer) && c.state == ContactState::Mutual)
}

fn title(snap: &Snapshot, c: &ConversationView) -> String {
    match (&c.group, &c.peer) {
        (Some(g), _) => g.name.clone(),
        (None, Some(p)) => peer_name(snap, p),
        (None, None) => "Group".into(),
    }
}

/// A round initial with an "online" dot.
fn avatar(ui: &mut Ui, name: &str, group: bool, online: bool, size: f32) {
    let (r, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let initial = name
        .chars()
        .next()
        .unwrap_or('?')
        .to_uppercase()
        .to_string();
    ui.painter().circle_filled(
        r.center(),
        size / 2.0,
        if group {
            pal::cyan().gamma_multiply(0.18)
        } else {
            pal::surface_hi()
        },
    );
    ui.painter().text(
        r.center(),
        Align2::CENTER_CENTER,
        initial,
        FontId::proportional(size * 0.45),
        if group { pal::cyan() } else { pal::violet() },
    );
    if online {
        let dot = r.right_bottom() - vec2(size * 0.14, size * 0.14);
        ui.painter().circle_filled(dot, size * 0.17, pal::bg2());
        ui.painter().circle_filled(dot, size * 0.12, pal::ok());
    }
}

/// Green "P2P" when data goes straight between the devices, red "Relay" when it goes through
/// the relay server (which only forwards encrypted packets and keeps nothing).
pub fn route_badge(ui: &mut Ui, route: Route) {
    let (color, text, tip) = match route {
        Route::Direct => (pal::ok(), "P2P", "Connected directly, device to device."),
        Route::Relay => (
            pal::err(),
            "Relay",
            "Your networks don't allow a direct connection right now, so the encrypted data \
             passes through the relay server. It can't read it and keeps nothing. SwarmShare \
             switches to direct as soon as it can.",
        ),
    };
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), FontId::proportional(11.5), color);
    let size = vec2(galley.size().x + 26.0, 18.0);
    let (r, resp) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, 9, color.gamma_multiply(0.15));
    p.rect_stroke(
        r,
        9,
        Stroke::new(1.0, color.gamma_multiply(0.6)),
        egui::StrokeKind::Inside,
    );
    // The icon: two dots joined (direct), or two dots through a tower (relay).
    let (a, b) = (
        r.left_center() + vec2(6.0, 0.0),
        r.left_center() + vec2(16.0, 0.0),
    );
    let s = Stroke::new(1.4, color);
    match route {
        Route::Direct => {
            p.line_segment([a, b], s);
        }
        Route::Relay => {
            let top = r.left_center() + vec2(11.0, -4.5);
            p.line_segment([a, top], s);
            p.line_segment([top, b], s);
            p.circle_filled(top, 1.6, color);
        }
    }
    p.circle_filled(a, 2.2, color);
    p.circle_filled(b, 2.2, color);
    p.galley(
        r.left_center() + vec2(21.0, -galley.size().y / 2.0),
        galley,
        color,
    );
    resp.on_hover_text(tip);
}

/// Waiting: a small clock. Delivered: two ticks. Read: two cyan ticks.
fn tick(ui: &mut Ui, t: Tick) {
    let (r, resp) = ui.allocate_exact_size(vec2(18.0, 12.0), Sense::hover());
    let p = ui.painter();
    match t {
        Tick::Waiting => {
            let c = r.center();
            let s = Stroke::new(1.2, pal::faint());
            p.circle_stroke(c, 4.5, s);
            p.line_segment([c, c + vec2(0.0, -3.0)], s);
            p.line_segment([c, c + vec2(2.2, 0.0)], s);
        }
        Tick::Delivered | Tick::Read => {
            let color = if t == Tick::Read {
                pal::cyan()
            } else {
                pal::faint()
            };
            let s = Stroke::new(1.5, color);
            for dx in [0.0, 5.0] {
                let o = r.left_center() + vec2(1.0 + dx, 0.0);
                p.line_segment([o + vec2(0.0, 0.5), o + vec2(3.0, 3.5)], s);
                p.line_segment([o + vec2(3.0, 3.5), o + vec2(9.0, -3.5)], s);
            }
        }
    }
    resp.on_hover_text(match t {
        Tick::Waiting => "Waiting: delivered once they're online with SwarmShare running",
        Tick::Delivered => "Delivered",
        Tick::Read => "Read",
    });
}

/// "Today", "Yesterday", ... in a small pill across the middle.
fn day_label(ui: &mut Ui, text: &str) {
    ui.add_space(6.0);
    let galley =
        ui.painter()
            .layout_no_wrap(text.to_owned(), FontId::proportional(12.0), pal::muted());
    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
    let pill = egui::Rect::from_center_size(row.center(), galley.size() + vec2(20.0, 6.0));
    ui.painter().rect_filled(pill, 8, pal::surface());
    ui.painter()
        .galley(pill.center() - galley.size() / 2.0, galley, pal::muted());
    ui.add_space(6.0);
}

fn event_text(snap: &Snapshot, g: Option<&GroupInfo>, author: &str, e: &GroupEvent) -> String {
    match e {
        GroupEvent::Created { name } => format!("{author} created the group \"{name}\""),
        GroupEvent::Renamed { name } => format!("{author} renamed the group to \"{name}\""),
        GroupEvent::Added { members } => {
            let names: Vec<String> = members.iter().map(|k| member_name(snap, g, k)).collect();
            format!("{author} added {}", names.join(", "))
        }
        GroupEvent::Removed { member } => {
            format!("{author} removed {}", member_name(snap, g, member))
        }
        GroupEvent::Left => format!("{author} left"),
    }
}

impl App {
    pub(super) fn chats_page(&mut self, ui: &mut Ui, snap: &Snapshot) {
        let conversations = self.engine.chats.conversations();
        if let Some(open) = self.chats.open
            && !conversations.iter().any(|c| c.id == open)
        {
            self.chats.open = None;
        }
        egui::Panel::left("chat-list")
            .exact_size(LIST_WIDTH)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(pal::bg())
                    .inner_margin(Margin {
                        left: 0,
                        right: 16,
                        top: 0,
                        bottom: 0,
                    })
                    .stroke(Stroke::NONE),
            )
            .show(ui, |ui| self.chat_list(ui, snap, &conversations));
        egui::CentralPanel::default()
            .frame(Frame::new().fill(pal::bg()))
            .show(ui, |ui| {
                if let Some((name, picked)) = self.chats.new_group.take() {
                    self.new_group_form(ui, snap, name, picked);
                    return;
                }
                match self
                    .chats
                    .open
                    .and_then(|id| conversations.iter().find(|c| c.id == id))
                {
                    Some(c) if self.chats.info && c.group.is_some() => {
                        self.group_info(ui, snap, c);
                    }
                    Some(c) => self.conversation(ui, snap, c),
                    None => {
                        ui.add_space(80.0);
                        empty_state(
                            ui,
                            "Chat with your contacts",
                            "Pick a chat, or start one with New chat or New group. Messages and \
                             files go straight from device to device: no server keeps them.",
                        );
                    }
                }
            });
    }

    fn chat_list(&mut self, ui: &mut Ui, snap: &Snapshot, conversations: &[ConversationView]) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Chats")
                    .size(26.0)
                    .strong()
                    .color(pal::text()),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if secondary(ui, "New group") {
                    self.chats.new_group = Some((String::new(), BTreeSet::new()));
                    self.chats.picking = false;
                }
                let label = if self.chats.picking {
                    "Cancel"
                } else {
                    "New chat"
                };
                if secondary(ui, label) {
                    self.chats.picking = !self.chats.picking;
                }
            });
        });
        ui.add_space(8.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.chats.search)
                .hint_text("Search chats and messages")
                .desired_width(ui.available_width())
                .margin(Margin::symmetric(10, 7)),
        );
        ui.add_space(6.0);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.chats.picking {
                    self.contact_picker(ui, snap);
                    return;
                }
                let needle = self.chats.search.trim().to_lowercase();
                if !needle.is_empty() {
                    self.search_results(ui, snap, conversations, &needle);
                    return;
                }
                let archived = conversations.iter().filter(|c| c.archived).count();
                if archived > 0 {
                    let label = if self.chats.show_archived {
                        "‹ Back to chats".to_owned()
                    } else {
                        format!("Archived ({archived})")
                    };
                    if ui
                        .add(
                            egui::Label::new(RichText::new(label).color(pal::muted()))
                                .sense(Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.chats.show_archived = !self.chats.show_archived;
                    }
                    ui.add_space(4.0);
                }
                let shown: Vec<&ConversationView> = conversations
                    .iter()
                    .filter(|c| c.archived == self.chats.show_archived)
                    .collect();
                if shown.is_empty() {
                    ui.label(
                        RichText::new("No chats yet. Start one with New chat or New group.")
                            .color(pal::muted()),
                    );
                }
                for c in shown {
                    self.chat_row(ui, snap, c);
                }
            });
    }

    /// Chats whose name matches, then messages that contain the words.
    fn search_results(
        &mut self,
        ui: &mut Ui,
        snap: &Snapshot,
        conversations: &[ConversationView],
        needle: &str,
    ) {
        let mut any = false;
        for c in conversations {
            if title(snap, c).to_lowercase().contains(needle) {
                any = true;
                self.chat_row(ui, snap, c);
            }
        }
        for c in conversations {
            let name = title(snap, c);
            for m in self.engine.chats.messages(c.id).iter().rev() {
                let text = match &m.content {
                    Content::Text(t) => t.clone(),
                    Content::File(a) => {
                        format!("{} {}", a.name, a.caption.clone().unwrap_or_default())
                    }
                    _ => continue,
                };
                if !text.to_lowercase().contains(needle) {
                    continue;
                }
                any = true;
                let line: String = text
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(80)
                    .collect();
                let clicked = self.list_row(ui, false, |ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&name).strong().color(pal::text()));
                            ui.label(RichText::new(when(m.sent_at)).small().color(pal::faint()));
                        });
                        ui.label(RichText::new(line).color(pal::muted()));
                    });
                });
                if clicked {
                    self.chats.open = Some(c.id);
                    self.chats.info = false;
                }
            }
        }
        if !any {
            ui.label(RichText::new("Nothing found.").color(pal::muted()));
        }
    }

    fn contact_picker(&mut self, ui: &mut Ui, snap: &Snapshot) {
        let mutual: Vec<&Contact> = snap.mutual_contacts().collect();
        if mutual.is_empty() {
            ui.label(
                RichText::new(
                    "Add a contact first: you can chat once you've both added each other.",
                )
                .color(pal::muted()),
            );
        }
        for c in mutual {
            let Some(peer) = c.endpoint_id else { continue };
            let name = snap.book.label(c).to_owned();
            let clicked = self.list_row(ui, false, |ui| {
                avatar(ui, &name, false, crate::engine::online(c), 36.0);
                ui.label(RichText::new(&name).strong().color(pal::text()));
            });
            if clicked {
                self.open_chat(peer);
            }
        }
    }

    /// Opens (or starts) the chat with a contact.
    pub(super) fn open_chat(&mut self, peer: PublicKey) {
        match self.engine.chats.direct(peer) {
            Ok(id) => {
                self.chats.open = Some(id);
                self.chats.picking = false;
                self.chats.info = false;
                self.chats.error = None;
                self.chats.show_archived = false;
                self.page = Page::Chats;
            }
            Err(e) => self.chats.error = Some(format!("{e:#}")),
        }
    }

    /// A clickable row; true when clicked.
    fn list_row(&mut self, ui: &mut Ui, selected: bool, add: impl FnOnce(&mut Ui)) -> bool {
        let r = Frame::new()
            .fill(if selected {
                pal::surface_hi()
            } else {
                Color32::TRANSPARENT
            })
            .corner_radius(10)
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(add);
            })
            .response;
        let r = ui.interact(r.rect, r.id.with("row"), Sense::click());
        if r.hovered() && !selected {
            ui.painter().rect_filled(r.rect, 10, pal::wash(6));
        }
        r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    }

    fn chat_row(&mut self, ui: &mut Ui, snap: &Snapshot, c: &ConversationView) {
        let name = title(snap, c);
        let online = c
            .peer
            .and_then(|p| peer_contact(snap, &p))
            .is_some_and(crate::engine::online);
        let selected = self.chats.open == Some(c.id);
        let clicked = self.list_row(ui, selected, |ui| {
            avatar(ui, &name, c.group.is_some(), online, 40.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal(|ui| {
                    if c.pinned {
                        ui.label(RichText::new("📌").small().color(pal::faint()));
                    }
                    let width = ui.available_width() - 70.0;
                    ui.allocate_ui_with_layout(
                        vec2(width.max(40.0), 18.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(&name).strong().color(pal::text()))
                                    .truncate(),
                            );
                        },
                    );
                    if let Some((_, at, _)) = &c.last {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let color = if c.unread > 0 && !c.muted {
                                pal::cyan()
                            } else {
                                pal::faint()
                            };
                            ui.label(RichText::new(when(*at)).small().color(color));
                        });
                    }
                });
                ui.horizontal(|ui| {
                    let (text, color) = if !c.typing.is_empty() {
                        ("typing…".to_owned(), pal::ok())
                    } else {
                        let t = match &c.last {
                            Some((t, _, true)) => format!("You: {t}"),
                            Some((t, _, false)) => t.clone(),
                            None => "No messages yet".into(),
                        };
                        (t, pal::muted())
                    };
                    let width = ui.available_width()
                        - if c.unread > 0 { 34.0 } else { 0.0 }
                        - if c.muted { 20.0 } else { 0.0 };
                    ui.allocate_ui_with_layout(
                        vec2(width.max(40.0), 18.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.add(egui::Label::new(RichText::new(text).color(color)).truncate());
                        },
                    );
                    if c.muted {
                        ui.label(RichText::new("🔕").small().color(pal::faint()))
                            .on_hover_text("Muted");
                    }
                    if c.unread > 0 {
                        let (r, _) = ui.allocate_exact_size(vec2(24.0, 18.0), Sense::hover());
                        let fill = if c.muted { pal::faint() } else { pal::cyan() };
                        ui.painter().rect_filled(r, 9, fill);
                        ui.painter().text(
                            r.center(),
                            Align2::CENTER_CENTER,
                            c.unread.min(99).to_string(),
                            FontId::proportional(11.5),
                            pal::on_accent(),
                        );
                    }
                });
            });
        });
        if clicked {
            if self.chats.open != Some(c.id) {
                self.chats.reply_to = None;
                self.chats.editing = None;
                self.chats.error = None;
            }
            self.chats.open = Some(c.id);
            self.chats.confirm_delete = false;
            self.chats.confirm_leave = false;
            self.chats.info = false;
        }
    }

    // ----- groups -----

    fn new_group_form(
        &mut self,
        ui: &mut Ui,
        snap: &Snapshot,
        mut name: String,
        mut picked: BTreeSet<PublicKey>,
    ) {
        let mut keep = true;
        card(ui, |ui| {
            ui.label(RichText::new("New group").size(20.0).strong());
            ui.add_space(8.0);
            ui.add(
                egui::TextEdit::singleline(&mut name)
                    .hint_text("Group name")
                    .char_limit(swarmshare_proto::chat::MAX_GROUP_NAME)
                    .desired_width(ui.available_width()),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "Members see each other's device names. Only you can add or remove members.",
                )
                .small()
                .color(pal::muted()),
            );
            ui.add_space(6.0);
            contact_checklist(ui, snap, &mut picked, &[]);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let ready = !name.trim().is_empty() && !picked.is_empty();
                if primary(ui, "Create group", ready) {
                    let members = members_of(snap, &picked);
                    match self.engine.chats.create_group(&name, members) {
                        Ok(id) => {
                            self.chats.open = Some(id);
                            self.chats.error = None;
                            keep = false;
                        }
                        Err(e) => self.chats.error = Some(format!("{e:#}")),
                    }
                }
                if secondary(ui, "Cancel") {
                    keep = false;
                }
            });
            if let Some(e) = &self.chats.error {
                ui.label(RichText::new(e).color(pal::err()));
            }
        });
        if keep {
            self.chats.new_group = Some((name, picked));
        }
    }

    fn group_info(&mut self, ui: &mut Ui, snap: &Snapshot, c: &ConversationView) {
        let Some(g) = &c.group else { return };
        let me = self.engine.chats.me();
        let owner = g.owner == me;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if secondary(ui, "‹ Back") {
                        self.chats.info = false;
                        self.chats.adding = None;
                        self.chats.rename = None;
                    }
                    ui.label(RichText::new(&g.name).size(22.0).strong().color(pal::text()));
                });
                ui.add_space(10.0);
                if owner && !c.left {
                    card(ui, |ui| {
                        ui.label(RichText::new("Name").strong());
                        let rename = self.chats.rename.get_or_insert_with(|| g.name.clone());
                        let mut go = None;
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(rename)
                                    .char_limit(swarmshare_proto::chat::MAX_GROUP_NAME)
                                    .desired_width(280.0),
                            );
                            let changed = rename.trim() != g.name && !rename.trim().is_empty();
                            if primary(ui, "Rename", changed) {
                                go = Some(rename.clone());
                            }
                        });
                        if let Some(new) = go
                            && let Err(e) = self.engine.chats.rename_group(c.id, &new)
                        {
                            self.chats.error = Some(format!("{e:#}"));
                        }
                    });
                }
                card(ui, |ui| {
                    ui.label(RichText::new(format!("{} members", g.members.len())).strong());
                    ui.add_space(4.0);
                    for m in &g.members {
                        let name = if m.key == me {
                            "You".to_owned()
                        } else {
                            member_name(snap, Some(g), &m.key)
                        };
                        let contact = peer_contact(snap, &m.key);
                        let mut remove = false;
                        ui.horizontal(|ui| {
                            avatar(
                                ui,
                                &name,
                                false,
                                contact.is_some_and(crate::engine::online),
                                30.0,
                            );
                            ui.label(RichText::new(&name).color(pal::text()));
                            if m.key == g.owner {
                                ui.label(RichText::new("owner").small().color(pal::cyan()));
                            }
                            if m.key != me && contact.is_none() {
                                ui.label(
                                    RichText::new("not your contact: messages come through others")
                                        .small()
                                        .color(pal::faint()),
                                );
                            }
                            if let Some(route) = self.engine.chats.route(&m.key) {
                                route_badge(ui, route);
                            }
                            if owner && m.key != me && !c.left {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    remove = secondary(ui, "Remove");
                                });
                            }
                        });
                        if remove && let Err(e) = self.engine.chats.remove_member(c.id, m.key) {
                            self.chats.error = Some(format!("{e:#}"));
                        }
                    }
                    if owner && !c.left {
                        ui.add_space(8.0);
                        match self.chats.adding.take() {
                            None => {
                                if secondary(ui, "Add members") {
                                    self.chats.adding = Some(BTreeSet::new());
                                }
                            }
                            Some(mut picked) => {
                                let already: Vec<PublicKey> =
                                    g.members.iter().map(|m| m.key).collect();
                                contact_checklist(ui, snap, &mut picked, &already);
                                let (mut keep, mut add) = (true, false);
                                ui.horizontal(|ui| {
                                    if primary(ui, "Add", !picked.is_empty()) {
                                        add = true;
                                        keep = false;
                                    }
                                    if secondary(ui, "Cancel") {
                                        keep = false;
                                    }
                                });
                                if add {
                                    let members = members_of(snap, &picked);
                                    if let Err(e) = self.engine.chats.add_members(c.id, members) {
                                        self.chats.error = Some(format!("{e:#}"));
                                    }
                                }
                                if keep {
                                    self.chats.adding = Some(picked);
                                }
                            }
                        }
                    }
                });
                if let Some(e) = &self.chats.error {
                    ui.label(RichText::new(e).color(pal::err()));
                }
                if !c.left {
                    card(ui, |ui| {
                        if self.chats.confirm_leave {
                            let text = if owner {
                                "You own this group: after you leave, nobody can change who's in it."
                            } else {
                                "You'll stop getting this group's messages."
                            };
                            ui.label(RichText::new(text).color(pal::muted()));
                            let (mut leave, mut stay) = (false, false);
                            ui.horizontal(|ui| {
                                leave = danger(ui, "Leave group");
                                stay = secondary(ui, "Stay");
                            });
                            if leave {
                                if let Err(e) = self.engine.chats.leave_group(c.id) {
                                    self.chats.error = Some(format!("{e:#}"));
                                }
                                self.chats.confirm_leave = false;
                            }
                            if stay {
                                self.chats.confirm_leave = false;
                            }
                        } else if secondary(ui, "Leave group") {
                            self.chats.confirm_leave = true;
                        }
                    });
                }
            });
    }

    // ----- one conversation -----

    fn conversation(&mut self, ui: &mut Ui, snap: &Snapshot, c: &ConversationView) {
        let name = title(snap, c);
        let contact = c.peer.and_then(|p| peer_contact(snap, &p));
        let online = contact.is_some_and(crate::engine::online);
        let me = self.engine.chats.me();
        let can_write = !c.left && (c.group.is_some() || contact.is_some());
        let route = c.peer.and_then(|p| self.engine.chats.route(&p));
        // Header.
        Frame::new()
            .fill(pal::surface())
            .stroke(Stroke::new(1.0, pal::line()))
            .corner_radius(14)
            .inner_margin(Margin::symmetric(16, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    avatar(ui, &name, c.group.is_some(), online, 38.0);
                    // Leave room for the buttons on the right.
                    let room = (ui.available_width()
                        - if c.group.is_some() { 190.0 } else { 70.0 })
                    .max(80.0);
                    ui.vertical(|ui| {
                        ui.set_max_width(room);
                        ui.label(RichText::new(&name).strong().color(pal::text()));
                        ui.horizontal(|ui| {
                            if let Some(route) = route {
                                route_badge(ui, route);
                            }
                            let (status, color) = if !c.typing.is_empty() {
                                let who = if c.group.is_some() {
                                    let names: Vec<String> = c
                                        .typing
                                        .iter()
                                        .map(|k| member_name(snap, c.group.as_ref(), k))
                                        .collect();
                                    format!("{} typing…", names.join(", "))
                                } else {
                                    "typing…".to_owned()
                                };
                                (who, pal::ok())
                            } else if let Some(g) = &c.group {
                                let names: Vec<String> = g
                                    .members
                                    .iter()
                                    .map(|m| {
                                        if m.key == me {
                                            "You".to_owned()
                                        } else {
                                            member_name(snap, Some(g), &m.key)
                                        }
                                    })
                                    .collect();
                                let text = if c.left {
                                    "You're no longer in this group".to_owned()
                                } else {
                                    names.join(", ")
                                };
                                (text, pal::faint())
                            } else {
                                match contact {
                                    None => (
                                        "Not a contact any more: messages can't be delivered"
                                            .to_owned(),
                                        pal::faint(),
                                    ),
                                    Some(ct) => (
                                        super::presence(ct).unwrap_or_default(),
                                        if online { pal::ok() } else { pal::faint() },
                                    ),
                                }
                            };
                            ui.add(
                                egui::Label::new(RichText::new(status).small().color(color))
                                    .truncate(),
                            );
                        });
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        self.chat_menu(ui, c);
                        if c.group.is_some() && secondary(ui, "Group info") {
                            self.chats.info = true;
                            self.chats.rename = None;
                        }
                    });
                });
            });
        if self.chats.confirm_delete {
            ui.add_space(6.0);
            let (mut delete, mut keep) = (false, false);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(
                        "Delete this chat's messages from this device? Others keep theirs.",
                    )
                    .color(pal::muted()),
                );
                delete = danger(ui, "Delete for good");
                keep = secondary(ui, "Keep");
            });
            if delete {
                if let Err(e) = self.engine.chats.delete(c.id) {
                    self.chats.error = Some(format!("{e:#}"));
                }
                self.chats.open = None;
                self.chats.confirm_delete = false;
            }
            if keep {
                self.chats.confirm_delete = false;
            }
        }
        ui.add_space(8.0);
        // Composer at the bottom, messages above it.
        egui::Panel::bottom("composer")
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(pal::bg())
                    .inner_margin(Margin::symmetric(0, 8)),
            )
            .show(ui, |ui| {
                if can_write {
                    self.composer(ui, snap, c);
                } else {
                    ui.label(
                        RichText::new(if c.left {
                            "You can read this group's messages, but no longer write in it."
                        } else {
                            "This device is no longer a contact: messages can't be sent."
                        })
                        .color(pal::muted()),
                    );
                }
            });
        let messages = self.engine.chats.messages(c.id);
        egui::CentralPanel::default()
            .frame(Frame::new().fill(pal::bg()))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        if messages.is_empty() {
                            ui.add_space(30.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "Say hello to {name}. Messages go straight to their \
                                         device, and wait on yours while they're offline."
                                    ))
                                    .color(pal::muted()),
                                );
                            });
                        }
                        let mut last_day = String::new();
                        let mut last_author = None;
                        for m in &messages {
                            let d = day(m.sent_at);
                            if d != last_day {
                                day_label(ui, &d);
                                last_day = d;
                                last_author = None;
                            }
                            if let Content::Event(e) = &m.content {
                                let who = if m.mine {
                                    "You".to_owned()
                                } else {
                                    member_name(snap, c.group.as_ref(), &m.author)
                                };
                                let text = event_text(snap, c.group.as_ref(), &who, e);
                                ui.vertical_centered(|ui| {
                                    ui.label(RichText::new(text).small().color(pal::faint()));
                                });
                                ui.add_space(4.0);
                                last_author = None;
                                continue;
                            }
                            let show_author =
                                c.group.is_some() && !m.mine && last_author != Some(m.author);
                            last_author = Some(m.author);
                            self.bubble(ui, snap, c, m, show_author);
                        }
                        ui.add_space(4.0);
                    });
            });
        // Seen: only while the window is in front.
        let in_front = !self.hidden && ui.ctx().input(|i| i.viewport().focused != Some(false));
        if in_front && c.unread > 0 {
            self.engine.chats.mark_read(c.id);
        }
    }

    fn chat_menu(&mut self, ui: &mut Ui, c: &ConversationView) {
        ui.menu_button(RichText::new("  •••  ").strong(), |ui| {
            let id = c.id;
            let mute = if c.muted {
                "Unmute"
            } else {
                "Mute notifications"
            };
            if ui.button(mute).clicked() {
                self.engine
                    .chats
                    .set_flags(id, !c.muted, c.pinned, c.archived);
                ui.close();
            }
            let pin = if c.pinned { "Unpin" } else { "Pin to the top" };
            if ui.button(pin).clicked() {
                self.engine
                    .chats
                    .set_flags(id, c.muted, !c.pinned, c.archived);
                ui.close();
            }
            let archive = if c.archived { "Unarchive" } else { "Archive" };
            if ui.button(archive).clicked() {
                self.engine
                    .chats
                    .set_flags(id, c.muted, c.pinned, !c.archived);
                ui.close();
            }
            ui.separator();
            if ui.button("Delete chat…").clicked() {
                self.chats.confirm_delete = true;
                ui.close();
            }
        });
    }

    fn composer(&mut self, ui: &mut Ui, snap: &Snapshot, c: &ConversationView) {
        let id = c.id;
        if let Some((r, line)) = self.chats.reply_to.clone() {
            ui.horizontal(|ui| {
                let who = if r.author == self.engine.chats.me() {
                    "yourself".to_owned()
                } else {
                    member_name(snap, c.group.as_ref(), &r.author)
                };
                ui.label(
                    RichText::new(format!("Replying to {who}: {line}"))
                        .small()
                        .color(pal::cyan()),
                );
                if ui.small_button("×").clicked() {
                    self.chats.reply_to = None;
                }
            });
        }
        if self.chats.editing.is_some() {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Editing your message")
                        .small()
                        .color(pal::cyan()),
                );
                if ui.small_button("×").clicked() {
                    self.chats.editing = None;
                    self.chats.drafts.remove(&id);
                }
            });
        }
        let edit_id = egui::Id::unique(("composer", id));
        let focused = ui.memory(|m| m.has_focus(edit_id));
        // Enter sends; Shift+Enter starts a new line.
        let enter =
            focused && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
        let mut send = enter;
        let mut attach = false;
        let mut snapshot = false;
        let before = self.chats.drafts.get(&id).cloned().unwrap_or_default();
        let editing = self.chats.editing.is_some();
        ui.with_layout(Layout::right_to_left(Align::Max), |ui| {
            if primary(ui, if editing { "Save" } else { "Send" }, true) {
                send = true;
            }
            if !editing {
                attach = ui
                    .add(
                        egui::Button::new(RichText::new("📎").size(17.0))
                            .min_size(vec2(40.0, 40.0)),
                    )
                    .on_hover_text("Attach files")
                    .clicked();
                if crate::snapshot::supported() {
                    snapshot = ui
                        .add(
                            egui::Button::new(RichText::new("📷").size(17.0))
                                .min_size(vec2(40.0, 40.0)),
                        )
                        .on_hover_text("Snapshot: send a picture of part of your screen")
                        .clicked();
                }
            }
            let draft = self.chats.drafts.entry(id).or_default();
            ui.add(
                egui::TextEdit::multiline(draft)
                    .id(edit_id)
                    .hint_text("Message")
                    .desired_rows(1)
                    .desired_width(ui.available_width())
                    .char_limit(MAX_TEXT)
                    .margin(Margin::symmetric(12, 10)),
            );
        });
        let text = self.chats.drafts.get(&id).cloned().unwrap_or_default();
        if text != before
            && !text.is_empty()
            && self
                .chats
                .last_typing
                .is_none_or(|t| t.elapsed() >= TYPING_EVERY)
        {
            self.chats.last_typing = Some(Instant::now());
            self.engine.chats.typing(id);
        }
        if attach && let Some(paths) = rfd::FileDialog::new().pick_files() {
            self.attach(id, paths);
        }
        if snapshot {
            self.start_snapshot(&ui.ctx().clone(), id);
        }
        if send && !text.trim().is_empty() {
            let r = match self.chats.editing.take() {
                Some(of) => self.engine.chats.edit(id, of, &text),
                None => {
                    let reply = self.chats.reply_to.take().map(|r| r.0);
                    self.engine.chats.send_text(id, &text, reply)
                }
            };
            match r {
                Ok(()) => {
                    self.chats.drafts.remove(&id);
                    self.chats.error = None;
                }
                Err(e) => self.chats.error = Some(format!("{e:#}")),
            }
            ui.memory_mut(|m| m.request_focus(edit_id));
        }
        if let Some(e) = &self.chats.error {
            ui.label(RichText::new(e).small().color(pal::err()));
        }
    }

    #[cfg(feature = "dev-screenshot")]
    pub(super) fn chats_open(&self) -> Option<ConversationId> {
        self.chats.open
    }

    pub(super) fn chats_error(&mut self, e: String) {
        self.chats.error = Some(e);
    }

    pub(super) fn set_draft(&mut self, id: ConversationId, text: String) {
        self.chats.drafts.insert(id, text);
    }

    /// Posts files in a chat; the draft goes with them as the caption.
    pub(super) fn attach(&mut self, id: ConversationId, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let caption = self
            .chats
            .drafts
            .remove(&id)
            .filter(|t| !t.trim().is_empty());
        let reply_to = self.chats.reply_to.take().map(|r| r.0);
        self.engine.send(Command::ChatAttach {
            conversation: id,
            paths,
            caption,
            reply_to,
        });
    }

    /// The chat open on screen that files dropped on the window go to.
    pub(super) fn drop_target(&self) -> Option<ConversationId> {
        (self.page == Page::Chats && !self.chats.info)
            .then_some(self.chats.open)
            .flatten()
    }

    fn bubble(
        &mut self,
        ui: &mut Ui,
        snap: &Snapshot,
        c: &ConversationView,
        m: &MessageView,
        show_author: bool,
    ) {
        let max = (ui.available_width() * 0.72).min(560.0);
        // My bubbles sit on the right: placed by the width they had last frame, because a
        // frame laid out right to left lets pictures and buttons spill past the edge.
        let width_key = egui::Id::unique(("bubble-width", m.id.author, m.id.seq));
        let last_width: Option<f32> = ui.ctx().data(|d| d.get_temp(width_key));
        let id = c.id;
        let me = self.engine.chats.me();
        let can_act = !matches!(m.content, Content::Deleted) && !c.left;
        let mut action: Option<BubbleAction> = None;
        ui.horizontal_top(|ui| {
            if m.mine {
                let w = last_width.unwrap_or(max + 24.0);
                ui.add_space((ui.available_width() - w).max(0.0));
            }
            let resp = Frame::new()
                .fill(if m.mine {
                    pal::mine()
                } else {
                    pal::surface_hi()
                })
                .corner_radius(12)
                .inner_margin(Margin::symmetric(12, 7))
                .show(ui, |ui| {
                    ui.set_max_width(max);
                    // File bubbles get a fixed width, so the picture and buttons fit inside.
                    if let Content::File(a) = &m.content {
                        ui.set_width(
                            if a.thumbnail.is_some() {
                                300.0_f32
                            } else {
                                260.0
                            }
                            .min(max),
                        );
                    }
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        if show_author {
                            let name = member_name(snap, c.group.as_ref(), &m.author);
                            ui.label(RichText::new(name).small().strong().color(pal::violet()));
                        }
                        if let Some((r, line)) = &m.reply {
                            let who = if r.author == me {
                                "You".to_owned()
                            } else {
                                member_name(snap, c.group.as_ref(), &r.author)
                            };
                            Frame::new()
                                .fill(pal::inset())
                                .corner_radius(6)
                                .inner_margin(Margin::symmetric(8, 4))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(who).small().strong().color(pal::cyan()),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(line).small().color(pal::muted()),
                                        )
                                        .truncate(),
                                    );
                                });
                        }
                        match &m.content {
                            Content::Text(t) => {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(t).color(pal::text()).size(15.0),
                                    )
                                    .wrap()
                                    .selectable(true),
                                );
                            }
                            Content::File(a) => self.file_body(ui, snap, id, m, a),
                            Content::Deleted => {
                                ui.label(
                                    RichText::new("This message was deleted")
                                        .italics()
                                        .color(pal::muted()),
                                );
                            }
                            Content::Unknown | Content::Event(_) => {
                                ui.label(
                                    RichText::new("This message needs a newer SwarmShare.")
                                        .italics()
                                        .color(pal::muted()),
                                );
                            }
                        }
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(clock(m.sent_at))
                                    .size(11.0)
                                    .color(pal::faint()),
                            );
                            if m.edited {
                                ui.label(RichText::new("edited").size(11.0).color(pal::faint()));
                            }
                            if m.mine {
                                tick(ui, m.tick);
                            }
                            if can_act {
                                let more = egui::Button::new(
                                    RichText::new("•••").size(11.0).color(pal::faint()),
                                )
                                .frame(false);
                                egui::containers::menu::MenuButton::from_button(more).ui(
                                    ui,
                                    |ui| {
                                        if let Some(a) = bubble_menu(ui, m) {
                                            action = Some(a);
                                        }
                                    },
                                );
                            }
                        });
                    });
                })
                .response;
            let w = resp.rect.width();
            if last_width.is_none_or(|l| (l - w).abs() > 0.5) {
                ui.ctx().data_mut(|d| d.insert_temp(width_key, w));
                ui.ctx().request_repaint();
            }
            if can_act {
                resp.context_menu(|ui| {
                    if let Some(a) = bubble_menu(ui, m) {
                        action = Some(a);
                    }
                });
            }
        });
        if !m.reactions.is_empty() {
            let layout = if m.mine {
                Layout::right_to_left(Align::Center)
            } else {
                Layout::left_to_right(Align::Center)
            };
            ui.with_layout(layout, |ui| {
                ui.add_space(8.0);
                for r in &m.reactions {
                    let names: Vec<String> =
                        r.by.iter()
                            .map(|k| {
                                if *k == me {
                                    "You".to_owned()
                                } else {
                                    member_name(snap, c.group.as_ref(), k)
                                }
                            })
                            .collect();
                    let text = if r.count > 1 {
                        format!("{} {}", r.emoji, r.count)
                    } else {
                        r.emoji.clone()
                    };
                    let b = egui::Button::new(RichText::new(text).size(13.0))
                        .fill(if r.mine {
                            pal::cyan().gamma_multiply(0.2)
                        } else {
                            pal::surface()
                        })
                        .corner_radius(10);
                    if ui.add(b).on_hover_text(names.join(", ")).clicked() && !c.left {
                        action = Some(BubbleAction::React(r.emoji.clone()));
                    }
                }
            });
        }
        ui.add_space(4.0);
        let Some(action) = action else { return };
        let r = match action {
            BubbleAction::Reply => {
                let line = match &m.content {
                    Content::Text(t) => t.lines().next().unwrap_or_default().to_owned(),
                    Content::File(a) => format!("📎 {}", a.name),
                    _ => String::new(),
                };
                self.chats.reply_to = Some((m.id, line));
                self.chats.editing = None;
                Ok(())
            }
            BubbleAction::React(e) => self.engine.chats.react(id, m.id, &e),
            BubbleAction::Edit => {
                let text = match &m.content {
                    Content::Text(t) => t.clone(),
                    Content::File(a) => a.caption.clone().unwrap_or_default(),
                    _ => String::new(),
                };
                self.chats.drafts.insert(id, text);
                self.chats.editing = Some(m.id);
                self.chats.reply_to = None;
                Ok(())
            }
            BubbleAction::Copy => {
                if let Content::Text(t) = &m.content {
                    ui.ctx().copy_text(t.clone());
                }
                Ok(())
            }
            BubbleAction::Delete => self.engine.chats.delete_for_everyone(id, m.id),
        };
        if let Err(e) = r {
            self.chats.error = Some(format!("{e:#}"));
        }
    }

    fn file_body(
        &mut self,
        ui: &mut Ui,
        snap: &Snapshot,
        id: ConversationId,
        m: &MessageView,
        a: &Attachment,
    ) {
        if let Some(t) = &a.thumbnail {
            let tex = match self.chats.thumbs.get(&m.id) {
                Some(t) => Some(t.clone()),
                None => thumb::decode(t).map(|(w, h, rgba)| {
                    let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
                    let tex = ui.ctx().load_texture(
                        format!("chat-thumb-{}-{}", m.id.author, m.id.seq),
                        img,
                        egui::TextureOptions::LINEAR,
                    );
                    self.chats.thumbs.insert(m.id, tex.clone());
                    tex
                }),
            };
            if let Some(tex) = tex {
                let size = tex.resolution_vec2();
                let scale = (300.0 / size.x).min(300.0 / size.y).min(1.0);
                ui.add(
                    egui::Image::new(&tex)
                        .fit_to_exact_size(size * scale)
                        .corner_radius(8),
                );
            }
        }
        ui.horizontal(|ui| {
            icon(
                ui,
                if a.files.is_some() {
                    Icon::Folder
                } else {
                    Icon::File
                },
                18.0,
                pal::muted(),
            );
            ui.vertical(|ui| {
                ui.add(
                    egui::Label::new(RichText::new(&a.name).strong().color(pal::text())).truncate(),
                );
                ui.label(
                    RichText::new(size_text(a.size, a.files))
                        .small()
                        .color(pal::muted()),
                );
            });
        });
        if let Some(caption) = &a.caption {
            ui.add(
                egui::Label::new(RichText::new(caption).color(pal::text()).size(15.0))
                    .wrap()
                    .selectable(true),
            );
        }
        if m.mine {
            ui.label(
                RichText::new("Shared from this device")
                    .small()
                    .color(pal::faint()),
            );
            return;
        }
        let transfer: Option<&TransferView> =
            snap.transfers.iter().find(|t| t.chat == Some((id, m.id)));
        match transfer {
            None => {
                if secondary(ui, "Download") {
                    self.engine.send(Command::ChatDownload {
                        conversation: id,
                        message: m.id,
                    });
                }
            }
            Some(t) => match &t.state {
                TransferState::Done => {
                    ui.horizontal(|ui| {
                        if let Some(path) = &t.saved_as {
                            if secondary(ui, "Open") {
                                let _ = opener::open(path);
                            }
                            if secondary(ui, "Show in folder") {
                                let _ = opener::reveal(path);
                            }
                        }
                    });
                }
                TransferState::Running => {
                    let p = &t.progress;
                    let frac = if p.total > 0 {
                        p.done as f32 / p.total as f32
                    } else {
                        0.0
                    };
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_width(160.0)
                                .text(format!("{}%", (frac * 100.0) as u32)),
                        );
                        if p.sources > 0 {
                            route_badge(
                                ui,
                                if p.relayed > 0 {
                                    Route::Relay
                                } else {
                                    Route::Direct
                                },
                            );
                        }
                    });
                    if p.sources == 0 {
                        ui.label(
                            RichText::new("Waiting for someone who has it to be online")
                                .small()
                                .color(pal::faint()),
                        );
                    }
                }
                TransferState::Paused => {
                    if secondary(ui, "Resume") {
                        self.engine.send(Command::Resume(t.id));
                    }
                }
                TransferState::Failed(e) => {
                    ui.label(RichText::new(e).small().color(pal::err()));
                    if secondary(ui, "Try again") {
                        self.engine.send(Command::Resume(t.id));
                    }
                }
            },
        }
    }
}

enum BubbleAction {
    Reply,
    React(String),
    Edit,
    Copy,
    Delete,
}

fn bubble_menu(ui: &mut Ui, m: &MessageView) -> Option<BubbleAction> {
    let mut out = None;
    ui.horizontal(|ui| {
        for e in QUICK_REACTIONS {
            if ui.button(RichText::new(e).size(16.0)).clicked() {
                out = Some(BubbleAction::React(e.to_owned()));
                ui.close();
            }
        }
    });
    ui.separator();
    if ui.button("Reply").clicked() {
        out = Some(BubbleAction::Reply);
        ui.close();
    }
    if matches!(m.content, Content::Text(_)) && ui.button("Copy text").clicked() {
        out = Some(BubbleAction::Copy);
        ui.close();
    }
    let editable = matches!(m.content, Content::Text(_) | Content::File(_));
    if m.mine && editable {
        let label = if matches!(m.content, Content::File(_)) {
            "Edit caption"
        } else {
            "Edit"
        };
        if ui.button(label).clicked() {
            out = Some(BubbleAction::Edit);
            ui.close();
        }
        if ui.button("Delete for everyone").clicked() {
            out = Some(BubbleAction::Delete);
            ui.close();
        }
    }
    out
}

/// Ticks for picking mutual contacts; `exclude` are already in.
fn contact_checklist(
    ui: &mut Ui,
    snap: &Snapshot,
    picked: &mut BTreeSet<PublicKey>,
    exclude: &[PublicKey],
) {
    let mutual: Vec<&Contact> = snap
        .mutual_contacts()
        .filter(|c| c.endpoint_id.is_some_and(|k| !exclude.contains(&k)))
        .collect();
    if mutual.is_empty() {
        ui.label(RichText::new("No more contacts to add.").color(pal::muted()));
    }
    for c in mutual {
        let Some(k) = c.endpoint_id else { continue };
        let mut on = picked.contains(&k);
        if ui.checkbox(&mut on, snap.book.label(c)).changed() {
            if on {
                picked.insert(k);
            } else {
                picked.remove(&k);
            }
        }
    }
}

#[cfg(feature = "dev-screenshot")]
pub fn dev_members(snap: &Snapshot, picked: &BTreeSet<PublicKey>) -> Vec<Member> {
    members_of(snap, picked)
}

/// Members as the group shows them to everyone: each device's own name, never the private
/// contact-book name.
fn members_of(snap: &Snapshot, picked: &BTreeSet<PublicKey>) -> Vec<Member> {
    picked
        .iter()
        .map(|k| Member {
            key: *k,
            name: snap
                .contacts
                .iter()
                .find(|c| c.endpoint_id == Some(*k))
                .and_then(|c| c.name.clone())
                .unwrap_or_default(),
        })
        .collect()
}
