//! The Notepad window: tabs, menus, find bar, editor, status bar.

use crate::alt_tap::AltTap;
use crate::dialogs::{Parent, ask, ask_yes_no_cancel, error, file_dialog};
use crate::doc::{self, Doc};
use crate::encoding::Enc;
use crate::session::{self, SavedTab, Session};
use crate::editor::Editor;
use crate::text::{find, replace_all};
use crate::update::{Status, Updater};
use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;

#[derive(Default)]
pub struct Notepad {
    /// Open tabs; never empty.
    docs: Vec<Doc>,
    active: usize,
    next_id: u64,
    /// Tab whose editor got keyboard focus last; switching tabs moves focus to the new one.
    focused_doc: Option<u64>,
    find_open: bool,
    find_focus: bool,
    needle: String,
    match_case: bool,
    replacement: String,
    not_found: bool,
    no_wrap: bool,
    last_title: String,
    hide_status_bar: bool,
    /// Alt tapped on its own opens the ☰ menu.
    alt_tap: AltTap,
    /// Text zoom factor, 1.0 = 100 %.
    zoom: f32,
    /// Files from the command line, opened on the first frame so dialogs have a parent window.
    pending_open: Vec<PathBuf>,
    /// Last session, restored on the first frame (before `pending_open`).
    restore: Option<Session>,
    /// File lists handed over by later starts of Notepad (single instance).
    incoming: Option<Receiver<Vec<PathBuf>>>,
    /// Last session handed to the writer, to skip writing an unchanged one.
    last_session: Option<SessionKey>,
    session_writer: Option<session::Writer>,
    updater: Option<Updater>,
    /// Window had focus last frame; regaining it checks for files changed by other programs.
    was_focused: bool,
    /// Go to Line dialog is open, with what was typed.
    goto: Option<String>,
    /// Recently opened or saved files, most recent first.
    recent: Vec<PathBuf>,
    theme: egui::ThemePreference,
    /// Whether the title bar was last made dark.
    dark_title_bar: Option<bool>,
}

const MAX_RECENT: usize = 10;

/// The session without its texts, and each tab's (id, text version, dirty).
type SessionKey = (Session, Vec<(u64, u64, bool)>);

/// How often the session is saved; cheap: an unchanged one is not written.
const SESSION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

fn menu_id() -> egui::Id {
    egui::Id::unique("menu")
}

impl Notepad {
    /// One empty tab. `restore` and `open` (e.g. from the command line) are loaded on the
    /// first frame; `incoming` delivers files from later starts.
    pub fn new(
        open: Vec<PathBuf>,
        restore: Option<Session>,
        incoming: Option<Receiver<Vec<PathBuf>>>,
        updater: Option<Updater>,
    ) -> Self {
        Notepad {
            docs: vec![Doc::new(0, None)],
            next_id: 1,
            zoom: 1.0,
            pending_open: open,
            restore,
            incoming,
            updater,
            ..Default::default()
        }
    }

    /// What `session` depends on, cheap to compare: the texts by their versions.
    fn session_key(&self) -> SessionKey {
        (self.session(false), self.docs.iter().map(|d| (d.id, d.ed.version(), d.dirty)).collect())
    }

    /// Tabs to keep: changed and Untitled tabs with their text (if `texts`), unchanged files by path only.
    fn session(&self, texts: bool) -> Session {
        let keep = |d: &&Doc| !d.is_blank();
        Session {
            tabs: self
                .docs
                .iter()
                .filter(keep)
                .map(|d| SavedTab {
                    path: d.path.clone(),
                    enc: d.enc,
                    crlf: d.crlf,
                    text: (texts && (d.dirty || d.path.is_none())).then(|| d.ed.text().to_owned()),
                })
                .collect(),
            active: self.docs[..self.active].iter().filter(keep).count(),
            zoom: self.zoom,
            no_wrap: self.no_wrap,
            recent: self.recent.clone(),
            theme: self.theme,
            hide_status_bar: self.hide_status_bar,
        }
    }

    fn restore_session(&mut self, s: Session, p: Parent) {
        let mut docs = Vec::new();
        for tab in s.tabs {
            let id = self.take_id();
            let doc = match (tab.text, tab.path) {
                (Some(text), path) => {
                    // ponytail: changes to the file while Notepad was closed go unnoticed (store mtime if that matters)
                    let mtime = path.as_deref().and_then(doc::mtime);
                    Some(Doc { ed: Editor::new(text), enc: tab.enc, crlf: tab.crlf, dirty: true, mtime, ..Doc::new(id, path) })
                }
                // unchanged file: read it again (it may have changed); skip it if it is gone
                (None, Some(path)) if path.exists() => Doc::load(id, path, p),
                (None, _) => None,
            };
            docs.extend(doc);
        }
        if !docs.is_empty() {
            self.active = s.active.min(docs.len() - 1);
            self.docs = docs;
        }
        (self.zoom, self.no_wrap) = (if s.zoom > 0.0 { s.zoom } else { 1.0 }, s.no_wrap);
        (self.recent, self.theme, self.hide_status_bar) = (s.recent, s.theme, s.hide_status_bar);
    }

    fn doc(&self) -> &Doc {
        &self.docs[self.active]
    }

    fn doc_mut(&mut self) -> &mut Doc {
        &mut self.docs[self.active]
    }

    fn take_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id - 1
    }

    fn new_tab(&mut self) {
        let id = self.take_id();
        self.docs.push(Doc::new(id, None));
        self.active = self.docs.len() - 1;
    }

    /// Open in a new tab; switches to the tab if the file is already open, and reuses
    /// an empty Untitled tab.
    fn open_path(&mut self, path: PathBuf, p: Parent) {
        if let Some(i) = self.docs.iter().position(|d| d.path.as_ref() == Some(&path)) {
            self.active = i;
            self.add_recent(&path);
            return;
        }
        let id = self.take_id();
        if let Some(doc) = Doc::load(id, path.clone(), p) {
            self.add_recent(&path);
            if self.doc().is_blank() {
                *self.doc_mut() = doc;
            } else {
                self.docs.push(doc);
                self.active = self.docs.len() - 1;
            }
        }
    }

    fn open(&mut self, p: Parent) {
        for path in file_dialog(p).pick_files().unwrap_or_default() {
            self.open_path(path, p);
        }
    }

    fn add_recent(&mut self, path: &Path) {
        self.recent.retain(|r| r != path);
        self.recent.insert(0, path.to_path_buf());
        self.recent.truncate(MAX_RECENT);
    }

    /// true if the file was written.
    fn save_doc(&mut self, i: usize, save_as: bool, p: Parent) -> bool {
        let saved = self.docs[i].save(save_as, p);
        if let Some(path) = self.docs[i].path.clone().filter(|_| saved) {
            self.add_recent(&path);
        }
        saved
    }

    fn save(&mut self, save_as: bool, p: Parent) {
        self.save_doc(self.active, save_as, p);
    }

    /// Saves every changed tab; stops when a save is cancelled or fails.
    fn save_all(&mut self, p: Parent) {
        for i in 0..self.docs.len() {
            if !self.docs[i].dirty {
                continue;
            }
            if self.docs[i].path.is_none() {
                self.active = i; // the Save As dialog is for this tab
            }
            if !self.save_doc(i, false, p) {
                return;
            }
        }
    }

    /// Files changed by another program: unchanged tabs are reloaded, changed ones only
    /// after asking (once per change).
    fn check_external_changes(&mut self, p: Parent) {
        for d in &mut self.docs {
            let Some(path) = d.path.clone() else { continue };
            let now = doc::mtime(&path);
            if now.is_none() || now == d.mtime {
                continue; // unchanged, or deleted: keep the text, saving writes it again
            }
            d.mtime = now;
            if d.dirty && !ask(p, &format!("{} was changed by another program.\nReload it and lose your changes?", d.name())) {
                continue;
            }
            if let Some(new) = Doc::load(d.id, path, p) {
                *d = new;
            }
        }
    }

    /// Asks to save a changed tab first; the last tab is replaced by an empty one.
    /// false if the user cancelled.
    fn close_tab(&mut self, i: usize, p: Parent) -> bool {
        let d = &mut self.docs[i];
        if d.dirty {
            match ask_yes_no_cancel(p, &format!("Save changes to {}?", d.name())) {
                Some(true) if d.save(false, p) => {}
                Some(false) => {}
                _ => return false,
            }
        }
        self.docs.remove(i);
        if self.docs.is_empty() {
            self.new_tab();
        } else if self.active > i || self.active == self.docs.len() {
            self.active -= 1;
        }
        true
    }

    /// Closes all tabs but `keep`; stops when the user cancels.
    fn close_other_tabs(&mut self, keep: usize, p: Parent) {
        let keep_id = self.docs[keep].id;
        let others: Vec<u64> = self.docs.iter().map(|d| d.id).filter(|&id| id != keep_id).collect();
        for id in others {
            let i = self.docs.iter().position(|d| d.id == id).expect("still open");
            if !self.close_tab(i, p) {
                break;
            }
        }
        self.active = self.docs.iter().position(|d| d.id == keep_id).expect("never closed");
    }

    fn go_to_line(&mut self, line: usize) {
        let ed = &mut self.doc_mut().ed;
        let a = ed.line_start(line);
        ed.select(a, a);
        self.focused_doc = None; // focus the editor again
    }

    fn next_tab(&mut self, step: isize) {
        let n = self.docs.len() as isize;
        self.active = (self.active as isize + step).rem_euclid(n) as usize;
    }

    /// Selects the next match; the find bar keeps the keyboard focus, so a second Enter
    /// searches again instead of overwriting the match.
    fn find_next(&mut self) {
        if self.needle.is_empty() {
            (self.find_open, self.find_focus) = (true, true);
            return;
        }
        let ed = &self.doc().ed;
        let hit = find(ed.text(), &self.needle, ed.selection().end, self.match_case);
        self.not_found = hit.is_none();
        if let Some((a, b)) = hit {
            self.doc_mut().ed.select(a, b);
        }
    }

    fn replace(&mut self) {
        let (needle, match_case) = (&self.needle, self.match_case);
        let d = &mut self.docs[self.active];
        let sel = d.ed.selection();
        if !sel.is_empty() && find(&d.ed.text()[sel.clone()], needle, 0, match_case) == Some((0, sel.len())) {
            d.ed.replace_selection(&self.replacement);
            d.dirty = true;
        }
        self.find_next();
    }

    fn replace_all(&mut self) {
        let d = &mut self.docs[self.active];
        match replace_all(d.ed.text(), &self.needle, &self.replacement, self.match_case) {
            Some(t) => {
                d.ed.replace_all(&t);
                (d.dirty, self.not_found) = (true, false);
            }
            None => self.not_found = true,
        }
    }

    /// File/Edit/View/Encoding menus of the ☰ popup.
    fn menus(&mut self, ui: &mut egui::Ui, p: Parent) {
        ui.menu_button("File", |ui| {
            menu_padding(ui);
            if ui.button("New Tab (Ctrl+N)").clicked() { self.new_tab(); }
            if ui.button("Open… (Ctrl+O)").clicked() { self.open(p); }
            if ui.button("Save (Ctrl+S)").clicked() { self.save(false, p); }
            if ui.button("Save As… (Ctrl+Shift+S)").clicked() { self.save(true, p); }
            if ui.button("Save All (Ctrl+Alt+S)").clicked() { self.save_all(p); }
            ui.separator();
            ui.menu_button("Recent Files", |ui| {
                menu_padding(ui);
                let mut open = None;
                for path in &self.recent {
                    // file name and its folder; full paths made the submenu cover the File menu
                    let name = path.file_name().map_or(path.display().to_string(), |n| n.to_string_lossy().into_owned());
                    let label = match path.parent().and_then(|d| d.file_name()) {
                        Some(dir) => format!("{name}  ({})", dir.to_string_lossy()),
                        None => name,
                    };
                    if ui.button(label).on_hover_text(path.display().to_string()).clicked() { open = Some(path.clone()); }
                }
                if self.recent.is_empty() {
                    ui.weak("No recent files");
                } else {
                    ui.separator();
                    if ui.button("Clear List").clicked() { self.recent.clear(); }
                }
                if let Some(path) = open {
                    if path.is_file() {
                        self.open_path(path, p);
                    } else {
                        self.recent.retain(|r| *r != path);
                        error(p, format!("File not found: {}", path.display()));
                    }
                }
            });
            ui.separator();
            if ui.button("Close Tab (Ctrl+W)").clicked() { self.close_tab(self.active, p); }
        });
        ui.menu_button("Edit", |ui| {
            menu_padding(ui);
            if ui.button("Find/Replace (Ctrl+F)").clicked() {
                (self.find_open, self.find_focus) = (true, true);
            }
            if ui.button("Find Next (F3)").clicked() { self.find_next(); }
            if ui.button("Go to Line… (Ctrl+G)").clicked() { self.goto = Some(String::new()); }
        });
        ui.menu_button("View", |ui| {
            menu_padding(ui);
            let mut status_bar = !self.hide_status_bar;
            if ui.checkbox(&mut status_bar, "Status Bar").changed() { self.hide_status_bar = !status_bar; }
            let mut wrap = !self.no_wrap;
            if ui.checkbox(&mut wrap, "Word Wrap").changed() { self.no_wrap = !wrap; }
            ui.separator();
            if ui.button("Zoom In (Ctrl+Plus)").clicked() { self.zoom += 0.1; }
            if ui.button("Zoom Out (Ctrl+Minus)").clicked() { self.zoom -= 0.1; }
            if ui.button("Reset Zoom (Ctrl+0)").clicked() { self.zoom = 1.0; }
            ui.separator();
            ui.menu_button("Theme", |ui| {
                menu_padding(ui);
                use egui::ThemePreference as T;
                for (theme, name) in [(T::System, "System"), (T::Light, "Light"), (T::Dark, "Dark")] {
                    ui.radio_value(&mut self.theme, theme, name);
                }
            });
        });
        ui.menu_button("Encoding", |ui| {
            menu_padding(ui);
            let d = self.doc_mut();
            enc_menu(ui, d);
            ui.separator();
            eol_menu(ui, d);
        });
        // the status bar shows the update otherwise
        if let Some(updater) = self.updater.as_ref().filter(|_| self.hide_status_bar) {
            match updater.status() {
                Status::UpToDate => {}
                Status::Available(v) => {
                    ui.separator();
                    if ui.button(format!("Update to v{v}")).on_hover_text("Download and install; Notepad restarts with all tabs").clicked() {
                        updater.install(v);
                    }
                }
                Status::Downloading => {
                    ui.separator();
                    ui.add_enabled(false, egui::Button::new("Updating..."));
                }
                Status::Failed(v, e) => {
                    ui.separator();
                    let text = egui::RichText::new("Update failed, retry").color(ui.visuals().warn_fg_color);
                    if ui.button(text).on_hover_text(e).clicked() {
                        updater.install(v);
                    }
                }
            }
        }
    }

    /// Zoom presets plus in/out/reset, shared by the status bar dropdown.
    fn zoom_menu(&mut self, ui: &mut egui::Ui) {
        for pct in [50, 75, 100, 125, 150, 200, 300, 400] {
            let z = pct as f32 / 100.0;
            if ui.radio((self.zoom - z).abs() < 0.005, format!("{pct}%")).clicked() { self.zoom = z; }
        }
        ui.separator();
        if ui.button("Zoom In (Ctrl+Plus)").clicked() { self.zoom += 0.1; }
        if ui.button("Zoom Out (Ctrl+Minus)").clicked() { self.zoom -= 0.1; }
        if ui.button("Reset Zoom (Ctrl+0)").clicked() { self.zoom = 1.0; }
    }

    /// The title bar: ☰ menu, tabs, window buttons; the free space in between drags the window.
    fn caption(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: Parent) {
        const H: f32 = 32.0;
        // the buttons span the whole strip, including the margin above the tabs
        let (buttons, max_button) = crate::title_bar::window_buttons(ui, H + ui.max_rect().top());
        // exactly H tall: the tabs' ScrollArea would otherwise grow the row and push the tabs down
        let row = egui::Layout::left_to_right(egui::Align::Min);
        ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), H), row, |ui| {
            ui.set_max_height(H);
            ui.spacing_mut().item_spacing.x = 5.0; // ☰ the same distance from the edge and the first tab
            // ☰ is painted: egui's default fonts don't contain the glyph
            let (rect, _) = ui.allocate_exact_size(egui::vec2(36.0, H), egui::Sense::hover());
            let resp = ui.interact(rect, menu_id(), egui::Sense::click());
            resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Menu"));
            let c = rect.center() + egui::vec2(0.0, -1.0);
            // no background on hover, the icon just gets brighter
            let color = if resp.hovered() { ui.visuals().strong_text_color() } else { ui.visuals().weak_text_color() };
            for dy in [-4.0, 0.0, 4.0] {
                let y = c.y + dy;
                ui.painter().line_segment([egui::pos2(c.x - 7.0, y), egui::pos2(c.x + 7.0, y)], egui::Stroke::new(1.3, color));
            }
            let update_pending = self.hide_status_bar
                && self.updater.as_ref().is_some_and(|u| matches!(u.status(), Status::Available(_) | Status::Failed(..)));
            if update_pending {
                ui.painter().circle_filled(c + egui::vec2(8.0, -6.0), 3.0, ui.visuals().selection.bg_fill);
            }
            let resp = resp.on_hover_text(if update_pending { "Menu (Alt): update available" } else { "Menu (Alt)" });
            egui::Popup::menu(&resp).show(|ui| {
                menu_padding(ui);
                self.menus(ui, p);
            });

            // keep some free caption to grab the window by, however many tabs are open
            let tabs_width = buttons[0].left() - ui.cursor().left() - 48.0;
            let tabs = self.tab_bar(ui, p, H, tabs_width.max(0.0));

            let height = ui.max_rect().bottom();
            // an open menu may reach into the caption, which must not drag the window then
            let widgets = if egui::Popup::is_any_open(ctx) {
                vec![egui::Rect::EVERYTHING]
            } else {
                vec![rect, tabs, buttons[0], buttons[1]]
            };
            crate::title_bar::set_caption(ctx, height, widgets, max_button);
        });
    }

    /// Tabs like Windows 11 Notepad: the active tab has the editor's color and merges into it;
    /// × inside the tab, a dot instead while it has unsaved changes. Icons are painted
    /// (egui's default fonts lack ✕ and ☰).
    /// Returns the area the tabs take.
    fn tab_bar(&mut self, ui: &mut egui::Ui, p: Parent, h: f32, max_width: f32) -> egui::Rect {
        use egui::{Color32, CornerRadius, Rect, Role, Sense, Stroke, WidgetInfo, pos2, vec2};
        let (mut switch_to, mut close, mut close_others, mut save_as, mut add) = (None, None, None, None, false);
        let several = self.docs.len() > 1;
        let v = ui.visuals().clone();
        let font = egui::TextStyle::Body.resolve(ui.style());
        let cross = |painter: &egui::Painter, c: egui::Pos2, color: Color32| {
            let (r, stroke) = (3.5, Stroke::new(1.3, color));
            painter.line_segment([c + vec2(-r, -r), c + vec2(r, r)], stroke);
            painter.line_segment([c + vec2(-r, r), c + vec2(r, -r)], stroke);
        };

        let area = egui::ScrollArea::horizontal()
            .max_width(max_width)
            .content_margin(0)
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for (i, d) in self.docs.iter().enumerate() {
                        let active = i == self.active;
                        let name = d.name();
                        let short: String = if name.chars().count() > 28 {
                            name.chars().take(27).chain(['…']).collect()
                        } else {
                            name.to_string()
                        };
                        let galley = ui.painter().layout_no_wrap(short, font.clone(), Color32::PLACEHOLDER);
                        let w = (12.0 + galley.size().x + 10.0 + 20.0 + 6.0).max(96.0);
                        let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
                        resp.widget_info(|| WidgetInfo::selected(Role::Tab, true, active, &name));
                        let close_rect = Rect::from_center_size(pos2(rect.right() - 16.0, rect.center().y), vec2(20.0, 20.0));
                        let close_resp = ui.interact(close_rect, ui.scope_id().with(("close-tab", d.id)), Sense::click());
                        close_resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Close tab"));
                        let hovered = resp.hovered() || close_resp.hovered();

                        let painter = ui.painter();
                        if active {
                            let top = CornerRadius { nw: 7, ne: 7, sw: 0, se: 0 };
                            painter.rect_filled(rect, top, v.panel_fill);
                        } else if hovered {
                            painter.rect_filled(rect.shrink2(vec2(0.0, 3.0)).translate(vec2(0.0, -1.0)), 6.0, v.widgets.hovered.weak_bg_fill);
                        }
                        let text_color = if active { v.strong_text_color() } else { v.text_color() };
                        painter.galley(pos2(rect.left() + 12.0, rect.center().y - galley.size().y / 2.0), galley, text_color);

                        if close_resp.hovered() {
                            painter.rect_filled(close_rect, 4.0, v.widgets.hovered.bg_fill);
                        }
                        if d.dirty && !hovered {
                            painter.circle_filled(close_rect.center(), 3.5, text_color); // unsaved
                        } else if active || hovered {
                            cross(painter, close_rect.center(), text_color);
                        }

                        let hover = d.path.as_ref().map_or("Untitled".into(), |p| p.display().to_string());
                        let resp = resp.on_hover_text(hover);
                        let close_resp = close_resp.on_hover_text("Close Tab (Ctrl+W)");
                        resp.context_menu(|ui| {
                            menu_padding(ui);
                            if let Some(path) = &d.path {
                                if ui.button("Copy Path").clicked() {
                                    ui.ctx().copy_text(path.display().to_string());
                                }
                                if ui.button("Reveal in File Explorer").clicked() {
                                    reveal_in_explorer(path);
                                }
                                ui.separator();
                            }
                            if ui.button("Save As…").clicked() {
                                save_as = Some(i);
                            }
                            ui.separator();
                            if ui.button("Close Tab").clicked() {
                                close = Some(i);
                            }
                            if ui.add_enabled(several, egui::Button::new("Close Other Tabs")).clicked() {
                                close_others = Some(i);
                            }
                        });
                        if close_resp.clicked() || resp.middle_clicked() || close_resp.middle_clicked() {
                            close = Some(i);
                        } else if resp.clicked() {
                            switch_to = Some(i);
                        }
                    }

                    // + : new tab
                    let (rect, resp) = ui.allocate_exact_size(vec2(30.0, h), Sense::click());
                    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, "New tab"));
                    let c = rect.center() + vec2(0.0, -1.0);
                    if resp.hovered() {
                        ui.painter().rect_filled(Rect::from_center_size(c, vec2(26.0, 24.0)), 6.0, v.widgets.hovered.weak_bg_fill);
                    }
                    let stroke = Stroke::new(1.4, v.text_color());
                    ui.painter().line_segment([c + vec2(-5.5, 0.0), c + vec2(5.5, 0.0)], stroke);
                    ui.painter().line_segment([c + vec2(0.0, -5.5), c + vec2(0.0, 5.5)], stroke);
                    if resp.on_hover_text("New Tab (Ctrl+N)").clicked() {
                        add = true;
                    }
                });
            });
        if let Some(i) = close {
            self.close_tab(i, p);
        } else if let Some(i) = close_others {
            self.close_other_tabs(i, p);
        } else if let Some(i) = save_as {
            self.active = i; // the Save As dialog is for this tab
            self.save(true, p);
        } else if let Some(i) = switch_to {
            self.active = i;
        }
        if add {
            self.new_tab();
        }
        let mut rect = area.inner_rect;
        rect.set_width(rect.width().min(area.content_size.x));
        rect
    }

    fn title(&self) -> String {
        let d = self.doc();
        format!("{}{} - Notepad", if d.dirty { "*" } else { "" }, d.name())
    }
}

/// Opens File Explorer with the file selected.
/// egui's menus put the text almost on the edge of the hover highlight.
fn menu_padding(ui: &mut egui::Ui) {
    ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
}

fn enc_menu(ui: &mut egui::Ui, d: &mut Doc) {
    for e in Enc::ALL {
        if ui.radio_value(&mut d.enc, e, e.name()).changed() { d.dirty = true; }
    }
}

fn eol_menu(ui: &mut egui::Ui, d: &mut Doc) {
    if ui.radio_value(&mut d.crlf, true, "Windows (CRLF)").changed()
        | ui.radio_value(&mut d.crlf, false, "Unix (LF)").changed()
    {
        d.dirty = true;
    }
}

fn reveal_in_explorer(path: &std::path::Path) {
    use std::os::windows::process::CommandExt;
    // raw_arg: Explorer parses `/select,"path"` itself and mishandles Rust's argument quoting.
    let arg = format!("/select,\"{}\"", path.display());
    if let Err(e) = std::process::Command::new("explorer.exe").raw_arg(arg).spawn() {
        error(None, format!("Could not open File Explorer: {e}"));
    }
}

impl eframe::App for Notepad {
    /// Called by eframe on exit and every `auto_save_interval`.
    /// Only compares on the UI thread; serializing and writing run on the writer thread.
    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        let key = self.session_key();
        if self.last_session.as_ref() == Some(&key) {
            return;
        }
        let s = self.session(true);
        let writer = self.session_writer.get_or_insert_with(|| {
            session::Writer::start(|e| error(None, format!("Could not save the session (open tabs and unsaved changes): {e}")))
        });
        writer.write(s);
        self.last_session = Some(key);
    }

    /// After the last `save`: the session must be on disk before the process ends.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(w) = &mut self.session_writer {
            w.finish();
        }
    }

    fn auto_save_interval(&self) -> std::time::Duration {
        SESSION_INTERVAL
    }

    /// eframe only keeps the window position; egui's memory would include every tab's
    /// undo history (full copies of the text).
    fn persist_egui_memory(&self) -> bool {
        false
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let p = Some(&*frame);
        // eframe saves the session (auto_save_interval) only in a frame, and an idle window has none
        ctx.request_repaint_after(SESSION_INTERVAL);

        if let Some(s) = self.restore.take() {
            self.restore_session(s, p);
        }
        for path in std::mem::take(&mut self.pending_open) {
            self.open_path(path, p);
        }
        // Files from a later start of Notepad: open them and come to the front
        let handed_over: Vec<Vec<PathBuf>> = self.incoming.as_ref().map(|rx| rx.try_iter().collect()).unwrap_or_default();
        if !handed_over.is_empty() {
            for path in handed_over.into_iter().flatten() {
                self.open_path(path, p);
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        // Back from another program: reload files it changed
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        if focused && !self.was_focused {
            self.check_external_changes(p);
        }
        self.was_focused = focused;

        // Hand cursor over anything clickable: tabs, menu items, painted buttons (egui would show
        // it only for egui Buttons). Not over draggable things like the editor or scroll areas.
        let hovered = ctx.viewport(|v| v.interact_widgets.hovered.clone());
        let clickable = hovered
            .into_iter()
            .filter_map(|id| ctx.read_response(id))
            .any(|r| r.sense.senses_click() && !r.sense.senses_drag() && r.enabled());
        if clickable {
            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        if ctx.options(|o| o.theme_preference) != self.theme {
            ctx.set_theme(self.theme);
        }
        let dark = ctx.global_style().visuals.dark_mode;
        if self.dark_title_bar != Some(dark) {
            self.dark_title_bar = Some(dark);
            crate::title_bar::set_dark(frame, dark);
        }

        // Esc closes Go to Line, else the find bar; otherwise menus and popups need it
        let esc_ours = self.goto.is_some() || self.find_open;
        let [save_all, save_as, prev_tab, n, t, o, s, w, next_tab, f, h, g, f3, esc, plus, equals, minus, zero] = ctx.input_mut(|i| {
            use egui::{Key, KeyboardShortcut as K, Modifiers as M};
            [
                // Shift/Alt variants first: egui's Ctrl+X would also match Ctrl+Shift+X
                K::new(M::COMMAND | M::ALT, Key::S),
                K::new(M::COMMAND | M::SHIFT, Key::S),
                K::new(M::COMMAND | M::SHIFT, Key::Tab),
                K::new(M::COMMAND, Key::N),
                K::new(M::COMMAND, Key::T),
                K::new(M::COMMAND, Key::O),
                K::new(M::COMMAND, Key::S),
                K::new(M::COMMAND, Key::W),
                K::new(M::COMMAND, Key::Tab),
                K::new(M::COMMAND, Key::F),
                K::new(M::COMMAND, Key::H),
                K::new(M::COMMAND, Key::G),
                K::new(M::NONE, Key::F3),
                if esc_ours { K::new(M::NONE, Key::Escape) } else { K::new(M::NONE, Key::F24) },
                K::new(M::COMMAND, Key::Plus),
                K::new(M::COMMAND, Key::Equals),
                K::new(M::COMMAND, Key::Minus),
                K::new(M::COMMAND, Key::Num0),
            ]
            .map(|k| i.consume_shortcut(&k))
        });
        if save_all { self.save_all(p); }
        if save_as { self.save(true, p); }
        if n || t { self.new_tab(); }
        if o { self.open(p); }
        if s { self.save(false, p); }
        if w { self.close_tab(self.active, p); }
        if next_tab { self.next_tab(1); }
        if prev_tab { self.next_tab(-1); }
        if f || h { (self.find_open, self.find_focus) = (true, true); }
        if f3 { self.find_next(); }
        if g { self.goto = Some(String::new()); }
        if esc && self.goto.is_some() {
            self.goto = None;
            self.focused_doc = None;
        } else if esc && self.find_open {
            self.find_open = false;
            self.focused_doc = None; // give the editor its focus back
        }

        // Alt pressed and released on its own opens the menu (like Windows Explorer's menu bar).
        // (every event must reach feed(), so no short-circuiting `any`)
        let mut tapped = false;
        ctx.input(|i| {
            for e in &i.events {
                tapped |= self.alt_tap.feed(e);
            }
        });
        if tapped {
            egui::Popup::toggle_id(&ctx, menu_id().with("popup"));
        }
        if plus || equals { self.zoom += 0.1; }
        if minus { self.zoom -= 0.1; }
        if zero { self.zoom = 1.0; }
        self.zoom *= ctx.input(|i| i.zoom_delta()); // Ctrl + mouse wheel

        // Files dropped onto the window
        for path in ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect::<Vec<_>>()) {
            self.open_path(path, p);
        }

        // No "discard changes?" on close: the session keeps them (eframe calls save() on exit).

        // Tab strip and status bar: set off from the editor, so the active tab (editor color) stands out
        let strip = if ui.visuals().dark_mode {
            egui::Color32::from_rgb(0x25, 0x25, 0x26)
        } else {
            let (c, f) = (ui.visuals().panel_fill, 0.92);
            egui::Color32::from_rgb((c.r() as f32 * f) as u8, (c.g() as f32 * f) as u8, (c.b() as f32 * f) as u8)
        };
        egui::Panel::top("tabs")
            .frame(egui::Frame::NONE.fill(strip).inner_margin(egui::Margin { left: 6, right: 6, top: 4, bottom: 0 }))
            .show_separator_line(false)
            .show(ui, |ui| self.caption(ui, &ctx, p));

        if self.find_open {
            egui::Panel::top("find").show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Find:");
                    let r = ui.text_edit_singleline(&mut self.needle);
                    if r.changed() { self.not_found = false; }
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    // Enter makes egui drop the focus; take it back so Enter again finds the next match
                    if std::mem::take(&mut self.find_focus) || enter { r.request_focus(); }
                    ui.label("Replace:");
                    ui.text_edit_singleline(&mut self.replacement);
                    if ui.checkbox(&mut self.match_case, "Match case").changed() { self.not_found = false; }
                    if ui.button("Find Next").clicked() || enter { self.find_next(); }
                    if ui.button("Replace").clicked() { self.replace(); }
                    if ui.button("Replace All").clicked() { self.replace_all(); }
                    if self.not_found { ui.colored_label(ui.visuals().warn_fg_color, "Not found"); }
                    // × (U+00D7): egui's default fonts have no ✕
                    if ui.button("×").clicked() {
                        self.find_open = false;
                        self.focused_doc = None;
                    }
                });
            });
        }

        if let Some(input) = &mut self.goto {
            let (mut go, mut close) = (false, false);
            let modal = egui::Modal::new(egui::Id::unique("goto")).show(&ctx, |ui| {
                ui.label("Go to line:");
                ui.text_edit_singleline(input).request_focus();
                go = ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.horizontal(|ui| {
                    go |= ui.button("Go").clicked();
                    close = ui.button("Cancel").clicked();
                });
            });
            let line = input.trim().parse::<usize>().ok().filter(|_| go);
            if go || close || modal.should_close() {
                self.goto = None;
                self.focused_doc = None;
            }
            if let Some(line) = line {
                self.go_to_line(line);
            }
        }

        self.zoom = self.zoom.clamp(0.5, 4.0);

        if !self.hide_status_bar {
            egui::Panel::bottom("status").resizable(false).show_separator_line(false).frame(egui::Frame::side_top_panel(ui.style()).fill(strip)).show(ui, |ui| {
                let d = self.doc();
                let (ln, col) = d.ed.line_col();
                let (zoom_text, enc_text) = (format!("{:.0}%", self.zoom * 100.0), d.enc.name());
                let eol_text = if d.crlf { "CRLF" } else { "LF" };
                // Text that opens a dropdown: no frame, gray, brighter on hover, like the ☰ button.
                let dropdown = |ui: &mut egui::Ui, text: &str, f: &mut dyn FnMut(&mut egui::Ui)| {
                    ui.label(egui::RichText::new("|").color(ui.visuals().widgets.noninteractive.bg_stroke.color));
                    let weak = ui.visuals().weak_text_color();
                    ui.visuals_mut().widgets.inactive.fg_stroke.color = weak;
                    let button = egui::Button::new(text).frame(false);
                    egui::menu::MenuButton::from_button(button).ui(ui, |ui| {
                        menu_padding(ui);
                        f(ui);
                    });
                };
                ui.horizontal(|ui| {
                    ui.weak(format!("Ln {ln}, Col {col}"));
                    dropdown(ui, &zoom_text, &mut |ui| self.zoom_menu(ui));
                    dropdown(ui, enc_text, &mut |ui| enc_menu(ui, self.doc_mut()));
                    dropdown(ui, eol_text, &mut |ui| eol_menu(ui, self.doc_mut()));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.weak(concat!("v", env!("CARGO_PKG_VERSION")));
                        // right to left: these appear left of the version
                        let Some(updater) = &self.updater else { return };
                        match updater.status() {
                            Status::UpToDate => {}
                            Status::Available(v) => {
                                let link = ui.link(format!("Update to v{v}"));
                                if link.on_hover_text("Download and install; Notepad restarts with all tabs").clicked() {
                                    updater.install(v);
                                }
                            }
                            Status::Downloading => {
                                ui.weak("Updating...");
                                ui.spinner();
                            }
                            Status::Failed(v, e) => {
                                let text = egui::RichText::new("Update failed, retry").color(ui.visuals().warn_fg_color);
                                if ui.link(text).on_hover_text(e).clicked() {
                                    updater.install(v);
                                }
                            }
                        }
                    });
                });
            });
        }

        let editor_id = self.doc().editor_id();
        // New or switched tab: ready to type right away, like Windows Notepad
        if self.focused_doc != Some(self.doc().id) {
            self.focused_doc = Some(self.doc().id);
            ctx.memory_mut(|m| m.request_focus(editor_id));
        }

        let mut font = egui::TextStyle::Monospace.resolve(ui.style());
        font.size *= self.zoom;
        let no_wrap = self.no_wrap;
        let d = &mut self.docs[self.active];
        egui::CentralPanel::default().show(ui, |ui| {
            let out = d.ed.show(ui, editor_id, &font, !no_wrap);
            if out.changed {
                d.dirty = true;
            }

            // Right-click menu. Paste goes through egui-winit, which reads the clipboard and
            // hands the text to the focused editor as a Paste event in the next frame.
            let has_sel = !d.ed.selection().is_empty();
            out.response.context_menu(|ui| {
                menu_padding(ui);
                let mut used = false;
                if ui.add_enabled(d.ed.can_undo(), egui::Button::new("Undo (Ctrl+Z)")).clicked() {
                    (d.dirty, used) = (d.ed.undo() || d.dirty, true);
                }
                if ui.add_enabled(d.ed.can_redo(), egui::Button::new("Redo (Ctrl+Y)")).clicked() {
                    (d.dirty, used) = (d.ed.redo() || d.dirty, true);
                }
                ui.separator();
                if ui.add_enabled(has_sel, egui::Button::new("Cut (Ctrl+X)")).clicked() {
                    ui.ctx().copy_text(d.ed.selected_text().to_owned());
                    d.ed.delete_selection();
                    (d.dirty, used) = (true, true);
                }
                if ui.add_enabled(has_sel, egui::Button::new("Copy (Ctrl+C)")).clicked() {
                    ui.ctx().copy_text(d.ed.selected_text().to_owned());
                    used = true;
                }
                if ui.button("Paste (Ctrl+V)").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                    used = true;
                }
                ui.separator();
                if ui.button("Select All (Ctrl+A)").clicked() {
                    d.ed.select_all();
                    used = true;
                }
                if used {
                    // the click on the menu took the focus
                    ui.ctx().memory_mut(|m| m.request_focus(editor_id));
                }
            });
        });

        // An Untitled tab emptied again has nothing to save
        for d in &mut self.docs {
            if d.path.is_none() && d.ed.text().is_empty() {
                d.dirty = false;
            }
        }

        // Only on change: every viewport command triggers a repaint, which would loop forever.
        let title = self.title();
        if title != self.last_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_title = title;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_tabs_keeps_a_sensible_active_tab() {
        let mut app = Notepad::new(vec![], None, None, None);
        app.new_tab();
        app.new_tab(); // ids 0, 1, 2; active = 2
        let ids = |a: &Notepad| a.docs.iter().map(|d| d.id).collect::<Vec<_>>();

        app.close_tab(0, None); // closing a tab left of the active one
        assert_eq!((ids(&app), app.doc().id), (vec![1, 2], 2));

        app.close_tab(app.active, None); // closing the active, last tab
        assert_eq!((ids(&app), app.doc().id), (vec![1], 1));

        app.close_tab(0, None); // closing the only tab leaves a fresh empty one
        assert_eq!(app.docs.len(), 1);
        assert!(app.doc().is_blank() && app.doc().id != 1);

        app.new_tab();
        app.new_tab();
        app.next_tab(1); // wraps around
        assert_eq!(app.active, 0);
        app.next_tab(-1);
        assert_eq!(app.active, 2);
    }

    #[test]
    fn session_keeps_unsaved_text() {
        let mut app = Notepad::new(vec![], None, None, None); // tab 0: blank, not kept
        app.new_tab(); // Untitled with text
        app.doc_mut().ed = Editor::new("draft".into());
        app.doc_mut().dirty = true;
        app.new_tab(); // changed file
        let d = app.doc_mut();
        (d.path, d.ed, d.dirty) = (Some("C:\\x\\changed.txt".into()), Editor::new("new".into()), true);
        app.new_tab(); // unchanged file: path only (this one no longer exists)
        app.doc_mut().path = Some("C:\\does-not-exist\\clean.txt".into());
        (app.active, app.zoom) = (2, 1.5);

        let s = app.session(true);
        let texts: Vec<_> = s.tabs.iter().map(|t| t.text.as_deref()).collect();
        assert_eq!(texts, [Some("draft"), Some("new"), None]);
        assert_eq!(s.active, 1); // index among the kept tabs

        let mut restored = Notepad::new(vec![], None, None, None);
        restored.restore_session(s, None);
        let tabs: Vec<_> = restored.docs.iter().map(|d| (d.ed.text(), d.dirty, d.path.is_some())).collect();
        assert_eq!(tabs, [("draft", true, false), ("new", true, true)]); // missing file skipped
        assert_eq!((restored.active, restored.zoom), (1, 1.5));
    }
}
