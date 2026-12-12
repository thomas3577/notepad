//! The text editor. egui's TextEdit lays out the whole text, and copies it for its undo
//! history, on every keystroke: files of a few MB become sluggish, a long line unusable.
//! This one keeps a line index, lays out only the rows on screen and keeps only the
//! changed text for undo.
//!
//! Positions are byte offsets into the text, always on char boundaries. Wrapping is our own
//! (after a space, else anywhere) from glyph advance widths, and every row on screen is drawn
//! as its own galley. The editor font is monospaced, so widths and galleys agree.

use eframe::egui::{self, FontId, Pos2, Rect, Sense, pos2, vec2};
use std::collections::{HashMap, VecDeque};
use std::ops::Range;

/// Undo history size; a step holds only the text it changed.
const UNDO_BUDGET_BYTES: usize = 64 * 1024 * 1024;
/// Rows longer than this are laid out only where they are on screen (no wrapping).
const LONG_ROW_BYTES: usize = 4096;
/// Line width (in points) not measured yet.
const UNKNOWN: f32 = -1.0;

pub struct Editor {
    text: String,
    /// Byte offset where each line starts; `lines[0] == 0`.
    lines: Vec<usize>,
    /// The selection is `anchor..cursor`, either way round; empty: just the cursor.
    cursor: usize,
    anchor: usize,
    /// x kept while moving up and down through shorter rows.
    want_x: Option<f32>,
    undo: VecDeque<Edit>,
    undo_bytes: usize,
    redo: Vec<Edit>,
    /// The last undo step may still grow (typing a word, holding Backspace).
    merge: Option<Merge>,
    /// Scroll the cursor into view on the next frame.
    reveal: bool,
    /// Counts changes to the text, so callers can notice one without comparing the text.
    version: u64,
    layout: Layout,
}

struct Edit {
    at: usize,
    old: String,
    new: String,
    /// (anchor, cursor) before and after.
    sel_before: (usize, usize),
    sel_after: (usize, usize),
}

#[derive(Clone, Copy, PartialEq)]
enum Merge {
    Typing,
    Backspace,
    Delete,
}

/// What the editor did this frame.
pub struct Shown {
    pub response: egui::Response,
    pub changed: bool,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new(String::new())
    }
}

impl Editor {
    pub fn new(text: String) -> Self {
        let mut lines = vec![0];
        lines.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        Editor {
            text,
            lines,
            cursor: 0,
            anchor: 0,
            want_x: None,
            undo: VecDeque::new(),
            undo_bytes: 0,
            redo: Vec::new(),
            merge: None,
            reveal: false,
            version: 0,
            layout: Layout::default(),
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// Ordered byte range of the selection.
    pub fn selection(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    pub fn selected_text(&self) -> &str {
        &self.text[self.selection()]
    }

    /// Selects `a..b` (cursor at `b`) and scrolls it into view.
    pub fn select(&mut self, a: usize, b: usize) {
        (self.anchor, self.cursor) = (self.boundary(a), self.boundary(b));
        self.moved();
    }

    pub fn select_all(&mut self) {
        (self.anchor, self.cursor) = (0, self.text.len());
        self.merge = None;
    }

    /// Replaces the selection (undoable).
    pub fn replace_selection(&mut self, s: &str) {
        self.edit(self.selection(), s, None);
    }

    /// Replaces the whole text (undoable).
    pub fn replace_all(&mut self, s: &str) {
        self.edit(0..self.text.len(), s, None);
    }

    pub fn delete_selection(&mut self) {
        if !self.selection().is_empty() {
            self.edit(self.selection(), "", None);
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// true if the text changed.
    pub fn undo(&mut self) -> bool {
        let Some(e) = self.undo.pop_back() else { return false };
        self.undo_bytes -= e.old.len() + e.new.len();
        self.splice(e.at..e.at + e.new.len(), &e.old);
        (self.anchor, self.cursor) = e.sel_before;
        self.redo.push(e);
        self.moved();
        true
    }

    /// true if the text changed.
    pub fn redo(&mut self) -> bool {
        let Some(e) = self.redo.pop() else { return false };
        self.splice(e.at..e.at + e.old.len(), &e.new);
        (self.anchor, self.cursor) = e.sel_after;
        self.push_undo(e);
        self.moved();
        true
    }

    /// 1-based line and column (in chars) of the cursor.
    pub fn line_col(&self) -> (usize, usize) {
        let l = self.line_of(self.cursor);
        (l + 1, self.text[self.lines[l]..self.cursor].chars().count() + 1)
    }

    /// Start of 1-based `line`; past the end: the start of the last line.
    pub fn line_start(&self, line: usize) -> usize {
        self.lines[line.clamp(1, self.lines.len()) - 1]
    }

    // ---- text and index ----

    fn line_of(&self, pos: usize) -> usize {
        self.lines.partition_point(|&s| s <= pos) - 1
    }

    /// Line `l` without its line break.
    fn line_range(&self, l: usize) -> Range<usize> {
        self.lines[l]..self.lines.get(l + 1).map_or(self.text.len(), |&next| next - 1)
    }

    /// `pos` clamped into the text and moved back onto a char boundary.
    fn boundary(&self, pos: usize) -> usize {
        let mut p = pos.min(self.text.len());
        while !self.text.is_char_boundary(p) {
            p -= 1;
        }
        p
    }

    fn prev_char(&self, p: usize) -> usize {
        self.text[..p].chars().next_back().map_or(p, |c| p - c.len_utf8())
    }

    fn next_char(&self, p: usize) -> usize {
        self.text[p..].chars().next().map_or(p, |c| p + c.len_utf8())
    }

    /// Replaces `r` with `new`, keeping the line index and the layout up to date. No undo.
    fn splice(&mut self, r: Range<usize>, new: &str) {
        let (first, last) = (self.line_of(r.start), self.line_of(r.end));
        let delta = new.len() as isize - r.len() as isize;
        self.text.replace_range(r.clone(), new);
        self.version += 1;
        let added = new.matches('\n').count();
        self.lines.splice(first + 1..last + 1, new.match_indices('\n').map(|(i, _)| r.start + i + 1));
        for s in &mut self.lines[first + 1 + added..] {
            *s = s.wrapping_add_signed(delta);
        }
        self.layout.lines_replaced(first, last - first + 1, added + 1);
    }

    /// Undoable edit; the cursor ends up after `new`.
    fn edit(&mut self, r: Range<usize>, new: &str, merge: Option<Merge>) {
        let sel_before = (self.anchor, self.cursor);
        let old = self.text[r.clone()].to_owned();
        self.splice(r.clone(), new);
        let end = r.start + new.len();
        (self.anchor, self.cursor) = (end, end);
        self.redo.clear();

        let mergeable = merge.is_some() && merge == self.merge;
        match (self.undo.back_mut(), merge) {
            // typing goes on: one step per word
            (Some(last), Some(Merge::Typing))
                if mergeable
                    && old.is_empty()
                    && last.at + last.new.len() == r.start
                    && !(last.new.ends_with(char::is_whitespace) && !new.starts_with(char::is_whitespace)) =>
            {
                last.new.push_str(new);
                last.sel_after = (end, end);
                self.undo_bytes += new.len();
            }
            (Some(last), Some(Merge::Backspace)) if mergeable && last.new.is_empty() && r.end == last.at => {
                last.old.insert_str(0, &old);
                (last.at, last.sel_after) = (r.start, (end, end));
                self.undo_bytes += old.len();
            }
            (Some(last), Some(Merge::Delete)) if mergeable && last.new.is_empty() && r.start == last.at => {
                last.old.push_str(&old);
                self.undo_bytes += old.len();
            }
            _ => self.push_undo(Edit { at: r.start, old, new: new.to_owned(), sel_before, sel_after: (end, end) }),
        }
        self.merge = merge;
        self.want_x = None;
        self.reveal = true;
    }

    fn push_undo(&mut self, e: Edit) {
        self.undo_bytes += e.old.len() + e.new.len();
        self.undo.push_back(e);
        while self.undo_bytes > UNDO_BUDGET_BYTES && self.undo.len() > 1 {
            let e = self.undo.pop_front().expect("len > 1");
            self.undo_bytes -= e.old.len() + e.new.len();
        }
    }

    /// The cursor moved without an edit.
    fn moved(&mut self) {
        self.merge = None;
        self.want_x = None;
        self.reveal = true;
    }

    fn move_to(&mut self, p: usize, extend: bool) {
        self.cursor = p;
        if !extend {
            self.anchor = p;
        }
        self.moved();
    }

    // ---- words ----

    fn word_left(&self, p: usize) -> usize {
        let before = &self.text[..p];
        if before.ends_with('\n') {
            return p - 1; // the line break is a step of its own, like in word_right
        }
        let trimmed = before.trim_end_matches(|c: char| c.is_whitespace() && c != '\n');
        let Some(c) = trimmed.chars().next_back() else { return trimmed.len() };
        let class = char_class(c);
        trimmed.trim_end_matches(|c| char_class(c) == class && c != '\n').len()
    }

    fn word_right(&self, p: usize) -> usize {
        let after = &self.text[p..];
        let Some(c) = after.chars().next() else { return p };
        if c == '\n' {
            return p + 1;
        }
        let class = char_class(c);
        let rest = after.trim_start_matches(|c| char_class(c) == class && c != '\n');
        let rest = rest.trim_start_matches(|c: char| c.is_whitespace() && c != '\n');
        self.text.len() - rest.len()
    }

    /// The word (or run of spaces, or punctuation) around `p`.
    fn word_at(&self, p: usize) -> Range<usize> {
        let line = self.line_range(self.line_of(p));
        let c = self.text[p..line.end].chars().next().or_else(|| self.text[line.start..p].chars().next_back());
        let Some(c) = c else { return p..p };
        let class = char_class(c);
        let same = |c: char| char_class(c) == class;
        let a = self.text[line.start..p].trim_end_matches(same).len() + line.start;
        let b = line.end - self.text[p..line.end].trim_start_matches(same).len();
        a..b
    }

    // ---- layout ----

    /// Absolute byte ranges of the rows of line `l` (one without wrapping).
    fn rows_of(&mut self, l: usize, ctx: &egui::Context) -> Vec<Range<usize>> {
        let r = self.line_range(l);
        let Some(w) = self.layout.wrap_width else { return vec![r] };
        if let Some((cached, rows)) = &self.layout.long_rows
            && *cached == l
        {
            return rows.clone();
        }
        let line = &self.text[r.clone()];
        let widths = &mut self.layout.widths;
        let mut starts = vec![0];
        starts.extend(wrap_breaks(line, w, |c| widths.of(c, ctx)));
        let mut rows: Vec<Range<usize>> = starts.windows(2).map(|s| r.start + s[0]..r.start + s[1]).collect();
        rows.push(r.start + starts[starts.len() - 1]..r.end);
        // wrapping a long line costs O(line) and happens several times a frame
        // ponytail: one cached line; two long lines on screen take turns, cache more if that matters
        if r.len() > LONG_ROW_BYTES {
            self.layout.long_rows = Some((l, rows.clone()));
        }
        rows
    }

    /// Byte offset in `row` nearest to x (points from the row's start).
    fn pos_in_row(&mut self, row: Range<usize>, x: f32, ctx: &egui::Context) -> usize {
        let mut acc = 0.0;
        for (i, c) in self.text[row.clone()].char_indices() {
            let w = self.layout.widths.of(c, ctx);
            if x < acc + w / 2.0 {
                return row.start + i;
            }
            acc += w;
        }
        row.end
    }

    /// Row (global index, byte range) the cursor is on.
    fn cursor_row(&mut self, ctx: &egui::Context) -> (usize, Range<usize>) {
        let l = self.line_of(self.cursor);
        let rows = self.rows_of(l, ctx);
        let k = rows.iter().rposition(|r| r.start <= self.cursor).unwrap_or(0);
        (self.layout.first_row[l] as usize + k, rows[k].clone())
    }

    /// Row by global index.
    fn row(&mut self, global: usize, ctx: &egui::Context) -> Range<usize> {
        let l = self.layout.line_of_row(global);
        let k = global - self.layout.first_row[l] as usize;
        let rows = self.rows_of(l, ctx);
        rows[k.min(rows.len() - 1)].clone()
    }

    /// Moves the cursor `n` rows up (negative) or down, keeping its x.
    fn move_rows(&mut self, n: isize, extend: bool, ctx: &egui::Context) {
        let (row, range) = self.cursor_row(ctx);
        let x = match self.want_x {
            Some(x) => x,
            None => self.layout.widths.width(&self.text[range.start..self.cursor], ctx),
        };
        let total = self.layout.total_rows() as isize;
        let target = row as isize + n;
        let p = if target < 0 {
            0
        } else if target >= total {
            self.text.len()
        } else {
            let range = self.row(target as usize, ctx);
            self.pos_in_row(range, x, ctx)
        };
        self.move_to(p, extend);
        self.want_x = Some(x);
    }

    // ---- input ----

    /// Keyboard and clipboard events while focused. Returns true if the text changed.
    fn handle_keys(&mut self, ui: &egui::Ui, page_rows: usize) -> bool {
        use egui::{Event, Key};
        let ctx = ui.ctx().clone();
        let mut changed = false;
        for e in ui.input(|i| i.events.clone()) {
            match e {
                Event::Text(t) if !t.is_empty() && !t.chars().any(char::is_control) => {
                    self.edit(self.selection(), &t, Some(Merge::Typing));
                    changed = true;
                }
                Event::Paste(t) => {
                    let t = t.replace("\r\n", "\n").replace('\r', "\n");
                    self.edit(self.selection(), &t, None);
                    changed = true;
                }
                Event::Copy if !self.selection().is_empty() => ctx.copy_text(self.selected_text().to_owned()),
                Event::Cut if !self.selection().is_empty() => {
                    ctx.copy_text(self.selected_text().to_owned());
                    self.edit(self.selection(), "", None);
                    changed = true;
                }
                Event::Key { key, pressed: true, modifiers: m, .. } => {
                    let (word, extend) = (m.command, m.shift);
                    let sel = self.selection();
                    match key {
                        Key::Enter => {
                            self.edit(sel, "\n", None);
                            changed = true;
                        }
                        Key::Tab if !m.shift && !m.command => {
                            self.edit(sel, "\t", Some(Merge::Typing));
                            changed = true;
                        }
                        Key::Backspace => {
                            let r = if !sel.is_empty() {
                                sel
                            } else if word {
                                self.word_left(self.cursor)..self.cursor
                            } else {
                                self.prev_char(self.cursor)..self.cursor
                            };
                            if !r.is_empty() {
                                self.edit(r, "", Some(Merge::Backspace));
                                changed = true;
                            }
                        }
                        Key::Delete => {
                            let r = if !sel.is_empty() {
                                sel
                            } else if word {
                                self.cursor..self.word_right(self.cursor)
                            } else {
                                self.cursor..self.next_char(self.cursor)
                            };
                            if !r.is_empty() {
                                self.edit(r, "", Some(Merge::Delete));
                                changed = true;
                            }
                        }
                        Key::ArrowLeft => {
                            let p = if !sel.is_empty() && !extend {
                                sel.start
                            } else if word {
                                self.word_left(self.cursor)
                            } else {
                                self.prev_char(self.cursor)
                            };
                            self.move_to(p, extend);
                        }
                        Key::ArrowRight => {
                            let p = if !sel.is_empty() && !extend {
                                sel.end
                            } else if word {
                                self.word_right(self.cursor)
                            } else {
                                self.next_char(self.cursor)
                            };
                            self.move_to(p, extend);
                        }
                        Key::ArrowUp => self.move_rows(-1, extend, &ctx),
                        Key::ArrowDown => self.move_rows(1, extend, &ctx),
                        Key::PageUp => self.move_rows(-(page_rows as isize), extend, &ctx),
                        Key::PageDown => self.move_rows(page_rows as isize, extend, &ctx),
                        Key::Home if word => self.move_to(0, extend),
                        Key::End if word => self.move_to(self.text.len(), extend),
                        Key::Home => {
                            let start = self.cursor_row(&ctx).1.start;
                            self.move_to(start, extend);
                        }
                        Key::End => {
                            let end = self.cursor_row(&ctx).1.end;
                            self.move_to(end, extend);
                        }
                        Key::A if m.command => self.select_all(),
                        Key::Z if m.command && !m.shift => changed |= self.undo(),
                        Key::Y if m.command => changed |= self.redo(),
                        Key::Z if m.command && m.shift => changed |= self.redo(),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        changed
    }

    /// The editor in a scroll area (per tab, by `id`), with line numbers on the left.
    pub fn show(&mut self, ui: &mut egui::Ui, id: egui::Id, font: &FontId, wrap: bool) -> Shown {
        let ctx = ui.ctx().clone();
        self.layout.widths.set_font(font, &ctx);
        let row_h = ctx.fonts_mut(|f| f.row_height(font));
        let char_w = self.layout.widths.char_w;
        let digits = self.lines.len().to_string().len() as f32;
        let numbers_right = digits * char_w + 2.0;
        let text_left = numbers_right + 14.0;

        let area = if wrap { egui::ScrollArea::vertical() } else { egui::ScrollArea::both() };
        let mut changed = false;
        let out = area.id_salt(id.with("scroll")).auto_shrink(false).show_viewport(ui, |ui, viewport| {
            let origin = ui.max_rect().min;
            let view_w = ui.available_width();
            let wrap_width = wrap.then(|| (view_w - text_left - char_w).max(char_w * 8.0));
            self.layout.update(&self.text, &self.lines, font.size, wrap_width, &ctx);

            let content = |l: &Layout| {
                let w = if wrap { view_w } else { (text_left + l.max_width + char_w * 2.0).max(view_w) };
                vec2(w, (l.total_rows() as f32 * row_h).max(viewport.height()))
            };
            let rect = Rect::from_min_size(origin, content(&self.layout));
            ui.allocate_rect(rect, Sense::hover());
            let response = ui.interact(rect, id, Sense::click_and_drag());
            let text_x = origin.x + text_left;

            // ---- pointer ----
            let at = |ed: &mut Self, p: Pos2| {
                let total = ed.layout.total_rows();
                let row = (((p.y - origin.y) / row_h).floor().max(0.0) as usize).min(total - 1);
                let range = ed.row(row, &ctx);
                ed.pos_in_row(range, p.x - text_x, &ctx)
            };
            if response.hovered() {
                ctx.set_cursor_icon(egui::CursorIcon::Text);
            }
            let (primary_pressed, secondary_pressed, shift) =
                ui.input(|i| (i.pointer.primary_pressed(), i.pointer.secondary_pressed(), i.modifiers.shift));
            if let Some(p) = response.interact_pointer_pos() {
                if primary_pressed {
                    response.request_focus();
                    let pos = at(self, p);
                    self.move_to(pos, shift);
                } else if secondary_pressed {
                    // like Windows: right-click inside the selection keeps it
                    response.request_focus();
                    let pos = at(self, p);
                    if !self.selection().contains(&pos) {
                        self.move_to(pos, false);
                    }
                } else if response.dragged_by(egui::PointerButton::Primary) {
                    let pos = at(self, p);
                    self.move_to(pos, true);
                }
            }
            if response.triple_clicked() {
                let r = self.line_range(self.line_of(self.cursor));
                self.select(r.start, (r.end + 1).min(self.text.len()));
            } else if response.double_clicked() {
                let r = self.word_at(self.cursor);
                self.select(r.start, r.end);
            }

            // ---- keyboard ----
            if response.has_focus() {
                let filter = egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: false };
                ui.memory_mut(|m| m.set_focus_lock_filter(id, filter));
                changed = self.handle_keys(ui, ((viewport.height() / row_h) as usize).saturating_sub(1).max(1));
                if changed {
                    self.layout.update(&self.text, &self.lines, font.size, wrap_width, &ctx);
                }
            }

            if std::mem::take(&mut self.reveal) {
                let (row, range) = self.cursor_row(&ctx);
                let x = self.layout.widths.width(&self.text[range.start..self.cursor], &ctx);
                let caret = Rect::from_min_size(pos2(text_x + x, origin.y + row as f32 * row_h), vec2(1.0, row_h));
                ui.scroll_to_rect(caret.expand2(vec2(char_w * 4.0, 0.0)), None);
            }

            // ---- paint the rows on screen ----
            let v = ui.visuals().clone();
            let painter = ui.painter_at(rect.intersect(ui.clip_rect()));
            let total = self.layout.total_rows();
            let first = ((viewport.min.y / row_h).floor().max(0.0) as usize).min(total - 1);
            let last = ((viewport.max.y / row_h).ceil() as usize).min(total);
            let sel = self.selection();
            let focused = response.has_focus();
            let mut l = self.layout.line_of_row(first);
            let mut row = self.layout.first_row[l] as usize;
            while row < last && l < self.lines.len() {
                for (k, r) in self.rows_of(l, &ctx).into_iter().enumerate() {
                    if row >= first && row < last {
                        let y = origin.y + row as f32 * row_h;
                        if k == 0 {
                            let n = (l + 1).to_string();
                            painter.text(pos2(origin.x + numbers_right, y), egui::Align2::RIGHT_TOP, n, font.clone(), v.weak_text_color());
                        }
                        let is_last_row = r.end == self.line_range(l).end;
                        self.paint_row(&painter, r, is_last_row, pos2(text_x, y), row_h, origin.x + viewport.min.x..origin.x + viewport.max.x, &sel, focused, font, &v);
                    }
                    row += 1;
                }
                l += 1;
            }
            response
        });

        Shown { response: out.inner, changed }
    }

    /// One row: selection, text (only the visible part of a long row), caret.
    #[allow(clippy::too_many_arguments)]
    fn paint_row(
        &mut self,
        painter: &egui::Painter,
        r: Range<usize>,
        is_last_row: bool,
        at: Pos2,
        row_h: f32,
        visible_x: Range<f32>,
        sel: &Range<usize>,
        focused: bool,
        font: &FontId,
        v: &egui::Visuals,
    ) {
        let ctx = painter.ctx().clone();
        // the line break after the row belongs to it, for the selection
        let row_end = if is_last_row && r.end < self.text.len() { r.end + 1 } else { r.end };
        let (a, b) = (sel.start.max(r.start), sel.end.min(row_end));
        if a < b {
            let xa = self.layout.widths.width(&self.text[r.start..a.min(r.end)], &ctx);
            let mut xb = self.layout.widths.width(&self.text[r.start..b.min(r.end)], &ctx);
            if b > r.end {
                xb += self.layout.widths.char_w / 2.0; // the selected line break
            }
            let rect = Rect::from_min_max(pos2(at.x + xa, at.y), pos2(at.x + xb, at.y + row_h));
            painter.rect_filled(rect, 0.0, v.selection.bg_fill);
        }

        // text: long rows only where they are on screen
        let (mut start, mut end, mut x0) = (r.start, r.end, 0.0);
        if r.len() > LONG_ROW_BYTES {
            // a margin, so scrolling sideways never shows a gap before the next frame
            let (left, right) = (visible_x.start - at.x - 200.0, visible_x.end - at.x + 200.0);
            let mut acc = 0.0;
            start = r.end;
            for (i, c) in self.text[r.clone()].char_indices() {
                let w = self.layout.widths.of(c, &ctx);
                if start == r.end && acc + w >= left {
                    (start, x0) = (r.start + i, acc);
                }
                if acc > right {
                    end = r.start + i;
                    break;
                }
                acc += w;
            }
            end = end.max(start);
        }
        if start < end {
            let galley = painter.layout_no_wrap(self.text[start..end].to_owned(), font.clone(), v.text_color());
            painter.galley(pos2(at.x + x0, at.y), galley, v.text_color());
        }

        let on_row = r.start <= self.cursor && (self.cursor < r.end || (self.cursor == r.end && is_last_row));
        if focused && on_row {
            let x = self.layout.widths.width(&self.text[r.start..self.cursor], &ctx);
            let caret = Rect::from_min_size(pos2(at.x + x, at.y), vec2(v.text_cursor.stroke.width.max(1.5), row_h));
            painter.rect_filled(caret, 0.0, v.text_cursor.stroke.color);
        }
    }
}

/// Words, spaces and punctuation move and select as units.
fn char_class(c: char) -> u8 {
    if c.is_alphanumeric() || c == '_' {
        0
    } else if c.is_whitespace() {
        1
    } else {
        2
    }
}

/// Byte offsets (relative to `line`) where wrapped rows start, after the first row.
/// Breaks after the last space that fits, else anywhere; spaces may hang over the edge.
pub fn wrap_breaks(line: &str, max_w: f32, mut w: impl FnMut(char) -> f32) -> Vec<usize> {
    let mut breaks = Vec::new();
    let (mut row, mut x, mut after_space) = (0, 0.0, None::<usize>);
    for (i, c) in line.char_indices() {
        let cw = w(c);
        let space = matches!(c, ' ' | '\t');
        if x + cw > max_w && i > row && !space {
            let b = after_space.filter(|&s| s > row).unwrap_or(i);
            breaks.push(b);
            x = line[b..i].chars().map(&mut w).sum();
            (row, after_space) = (b, None);
        }
        x += cw;
        if space {
            after_space = Some(i + c.len_utf8());
        }
    }
    breaks
}

/// Rows per line (wrapping) or line widths (no wrapping), measured lazily.
#[derive(Default)]
struct Layout {
    /// Font size and wrap width the sizes are for.
    key: Option<(f32, Option<f32>)>,
    wrap_width: Option<f32>,
    /// Per line: rows when wrapping, else width; UNKNOWN until measured.
    size: Vec<f32>,
    /// Global index of each line's first row; one more entry: the total.
    first_row: Vec<u32>,
    max_width: f32,
    stale: bool,
    /// Wrapped rows of the last long line laid out: (line, rows).
    long_rows: Option<(usize, Vec<Range<usize>>)>,
    widths: Widths,
}

impl Layout {
    fn lines_replaced(&mut self, first: usize, removed: usize, added: usize) {
        self.long_rows = None;
        if self.key.is_some() {
            self.size.splice(first..first + removed, std::iter::repeat_n(UNKNOWN, added));
            self.stale = true;
        }
    }

    fn total_rows(&self) -> usize {
        *self.first_row.last().expect("never empty") as usize
    }

    fn line_of_row(&self, row: usize) -> usize {
        (self.first_row.partition_point(|&f| f as usize <= row) - 1).min(self.first_row.len() - 2)
    }

    fn update(&mut self, text: &str, lines: &[usize], font_size: f32, wrap_width: Option<f32>, ctx: &egui::Context) {
        let key = Some((font_size, wrap_width));
        if self.key != key || self.size.len() != lines.len() {
            (self.key, self.wrap_width) = (key, wrap_width);
            self.size = vec![UNKNOWN; lines.len()];
            self.long_rows = None;
            self.stale = true;
        }
        if !self.stale {
            return;
        }
        let char_w = self.widths.char_w;
        for (l, size) in self.size.iter_mut().enumerate() {
            if *size != UNKNOWN {
                continue;
            }
            let end = lines.get(l + 1).map_or(text.len(), |&n| n - 1);
            let line = &text[lines[l]..end];
            // monospace: ASCII without tabs is char_w per byte
            let simple = line.is_ascii() && !line.contains('\t');
            *size = match wrap_width {
                Some(w) if simple && line.len() as f32 * char_w <= w => 1.0,
                Some(w) => (wrap_breaks(line, w, |c| self.widths.of(c, ctx)).len() + 1) as f32,
                None if simple => line.len() as f32 * char_w,
                None => line.chars().map(|c| self.widths.of(c, ctx)).sum(),
            };
        }
        self.first_row.clear();
        self.first_row.push(0);
        let mut total = 0u32;
        for &s in &self.size {
            total += if wrap_width.is_some() { s as u32 } else { 1 };
            self.first_row.push(total);
        }
        self.max_width = if wrap_width.is_some() { 0.0 } else { self.size.iter().copied().fold(0.0, f32::max) };
        self.stale = false;
    }
}

/// Glyph advance widths of the editor font, cached.
struct Widths {
    font: Option<FontId>,
    ascii: [f32; 128],
    other: HashMap<char, f32>,
    /// Width of ASCII characters (monospace).
    char_w: f32,
}

impl Default for Widths {
    fn default() -> Self {
        Widths { font: None, ascii: [0.0; 128], other: HashMap::new(), char_w: 8.0 }
    }
}

impl Widths {
    fn set_font(&mut self, font: &FontId, ctx: &egui::Context) {
        if self.font.as_ref() == Some(font) {
            return;
        }
        ctx.fonts_mut(|f| {
            for (i, w) in self.ascii.iter_mut().enumerate() {
                *w = f.glyph_width(font, i as u8 as char);
            }
        });
        self.char_w = self.ascii[b'm' as usize];
        self.other.clear();
        self.font = Some(font.clone());
    }

    /// Width of `s` in points.
    fn width(&mut self, s: &str, ctx: &egui::Context) -> f32 {
        s.chars().map(|c| self.of(c, ctx)).sum()
    }

    fn of(&mut self, c: char, ctx: &egui::Context) -> f32 {
        if c.is_ascii() {
            return self.ascii[c as usize];
        }
        let font = self.font.clone().expect("set_font first");
        *self.other.entry(c).or_insert_with(|| ctx.fonts_mut(|f| f.glyph_width(&font, c)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ed(text: &str) -> Editor {
        Editor::new(text.to_owned())
    }

    #[test]
    fn line_index_follows_edits() {
        let mut e = ed("ab\ncd\nef");
        assert_eq!(e.lines, [0, 3, 6]);
        e.splice(1..4, "X\nY\nZ"); // "aX\nY\nZd\nef"
        assert_eq!(e.text(), "aX\nY\nZd\nef");
        assert_eq!(e.lines, [0, 3, 5, 8]);
        e.splice(0..e.text.len(), "");
        assert_eq!(e.lines, [0]);
        e.splice(0..0, "\n\n");
        assert_eq!(e.lines, [0, 1, 2]);
        assert_eq!(e.line_of(0), 0);
        assert_eq!(e.line_of(2), 2);
    }

    #[test]
    fn typing_undoes_by_word() {
        let mut e = ed("");
        for c in ["a", "b", " ", "c", "d"] {
            e.edit(e.selection(), c, Some(Merge::Typing));
        }
        assert_eq!(e.text(), "ab cd");
        e.undo();
        assert_eq!(e.text(), "ab ");
        e.undo();
        assert_eq!(e.text(), "");
        e.redo();
        e.redo();
        assert_eq!((e.text(), e.cursor), ("ab cd", 5));
    }

    #[test]
    fn backspace_undoes_as_one_step() {
        let mut e = ed("hello");
        e.select(5, 5);
        for _ in 0..3 {
            let p = e.prev_char(e.cursor);
            e.edit(p..e.cursor, "", Some(Merge::Backspace));
        }
        assert_eq!(e.text(), "he");
        e.undo();
        assert_eq!((e.text(), e.cursor), ("hello", 5));
    }

    #[test]
    fn words() {
        let e = ed("foo.bar  baz\nqux");
        assert_eq!(e.word_right(0), 3);
        assert_eq!(e.word_right(3), 4);
        assert_eq!(e.word_right(4), 9);
        assert_eq!(e.word_right(12), 13); // stops after the line break
        assert_eq!(e.word_left(9), 4);
        assert_eq!(e.word_left(13), 12);
        assert_eq!(e.word_left(12), 9);
        assert_eq!(e.word_at(5), 4..7);
        assert_eq!(e.word_at(7), 7..9);
    }

    #[test]
    fn line_col_and_start() {
        let mut e = ed("ab\ncäd\n");
        e.select(6, 6); // after "cä"
        assert_eq!(e.line_col(), (2, 3));
        assert_eq!(e.line_start(2), 3);
        assert_eq!(e.line_start(99), 8);
        assert_eq!(e.line_start(0), 0);
    }

    #[test]
    fn wraps_after_spaces_else_anywhere() {
        let w = |_| 1.0;
        assert_eq!(wrap_breaks("aaa bbb ccc", 5.0, w), [4, 8]);
        assert_eq!(wrap_breaks("aaaaaaaaaa", 4.0, w), [4, 8]);
        assert_eq!(wrap_breaks("ab    cd", 4.0, w), [6]); // spaces hang over the edge
        assert_eq!(wrap_breaks("abc", 3.0, w), Vec::<usize>::new());
        assert_eq!(wrap_breaks("", 3.0, w), Vec::<usize>::new());
    }

    #[test]
    fn undo_budget_drops_oldest_steps() {
        let mut e = ed("");
        let big = "x".repeat(UNDO_BUDGET_BYTES / 2 + 1);
        e.replace_all(&big);
        e.replace_all("");
        e.replace_all("y");
        assert!(e.undo_bytes <= UNDO_BUDGET_BYTES);
        assert!(e.undo() && e.undo());
        assert!(!e.undo()); // the first step was dropped
    }
}
