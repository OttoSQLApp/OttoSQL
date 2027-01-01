//! Autocomplete's list under a text box of one line in which Enter runs what's there: the Where
//! and Order by bars (WS-4). It's the list that query tabs have, but nothing in it is chosen
//! until it's moved into, so Enter always runs what's typed; Tab takes the first line, or the
//! one that ↓ and ↑ chose, and so does Enter then (picked 2026-12-30,
//! design/where-bar-autocomplete.html).

use std::ops::Range;

use egui::text::{CCursor, CCursorRange};
use egui::text_edit::TextEditOutput;
use egui::{Event, EventFilter, FocusDirection, Id, ImeEvent, Key, Modifiers, Rect, TextEdit, Ui, pos2};

use super::clause::{self, Clause, Coming, Known};
use super::complete::Offer;
use super::sql::Dialect;
use super::{COMPLETE, OpenOffer, Waiting, char_to_byte, show_offer, typed_before_accepting};
use crate::theme::{Palette, mono};

/// The box that a list is for, and what it has to offer.
#[derive(Clone, Copy)]
pub struct Bar<'a> {
    pub id: Id,
    pub clause: Clause,
    pub known: &'a Known,
    pub dialect: Dialect,
}

/// The list, while it's open.
#[derive(Default)]
pub struct BarList {
    open: Option<OpenOffer>,
    /// The table's definition or the database's own functions were still being read: what was to
    /// come.
    waiting: Option<Waiting<Coming>>,
    /// Tab came in the same frame as what's typed before it, which the list has yet to follow.
    take_next: bool,
    /// Tab came like that and there's no list for it, so it goes on to the next box.
    leave: bool,
}

/// How far a line's text is from the list's edge, for it to be right under what's typed.
const TEXT_IN: f32 = 31.0;

impl BarList {
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    fn close(&mut self) {
        (self.open, self.waiting, self.take_next) = (None, None, false);
    }

    /// Takes the keys that are the list's, before the box sees them. True if `text` changed.
    pub fn keys(&mut self, ui: &Ui, bar: Bar, text: &mut String) -> bool {
        if !ui.memory(|m| m.has_focus(bar.id)) {
            self.close();
            return false;
        }
        if std::mem::take(&mut self.leave) {
            ui.memory_mut(|m| m.move_focus(FocusDirection::Next));
            return false;
        }
        let take = |modifiers: Modifiers, key: Key| ui.input_mut(|i| i.consume_key(modifiers, key));
        if ui.input_mut(|i| i.consume_shortcut(&COMPLETE)) {
            self.look(bar, text, cursor_of(ui, bar.id, text), true);
        }
        let Some(open) = &mut self.open else {
            // The box's own ↓ only goes to the end of the line.
            if ui.input(|i| i.key_pressed(Key::ArrowDown) && i.modifiers.is_none()) {
                self.look(bar, text, cursor_of(ui, bar.id, text), true);
                if self.is_open() {
                    take(Modifiers::NONE, Key::ArrowDown);
                }
            }
            return false;
        };
        let n = open.offer.items.len();
        if take(Modifiers::NONE, Key::ArrowUp) {
            open.selected = Some(open.selected.map_or(n - 1, |at| (at + n - 1) % n));
        }
        if take(Modifiers::NONE, Key::ArrowDown) {
            open.selected = Some(open.selected.map_or(0, |at| (at + 1) % n));
        }
        let selected = open.selected;
        if take(Modifiers::NONE, Key::Escape) {
            self.close();
            return false;
        }
        if take(Modifiers::SHIFT, Key::Tab) {
            self.close();
            ui.memory_mut(|m| m.move_focus(FocusDirection::Previous));
            return false;
        }
        let early = ui.input(typed_before_accepting);
        if take(Modifiers::NONE, Key::Tab) {
            self.take_next = early;
            return !early && self.accept(ui, bar, text, selected.unwrap_or(0));
        }
        match selected {
            Some(chosen) if !early && take(Modifiers::NONE, Key::Enter) => self.accept(ui, bar, text, chosen),
            _ => false,
        }
    }

    /// Follows what's typed and draws the list under `boxed`, the box's frame, once the box
    /// itself is drawn. True if `text` changed: a line was clicked.
    pub fn show(
        &mut self,
        ui: &Ui,
        p: &Palette,
        bar: Bar,
        text: &mut String,
        edit: &TextEditOutput,
        boxed: Rect,
    ) -> bool {
        let focused = edit.response.has_focus();
        // A click on the list takes the keyboard from the box, before the list knows of it.
        if !focused && !ui.input(|i| i.pointer.any_click()) {
            self.close();
        }
        if let Some(range) = edit.cursor_range.filter(|_| focused) {
            let typed = ui.input(|i| i.events.iter().any(is_typing));
            let changed = edit.response.changed();
            self.follow(bar, text, char_to_byte(text, range.primary.index.0), changed, typed);
        }
        let mut changed = false;
        if std::mem::take(&mut self.take_next) {
            changed = self.accept(ui, bar, text, 0);
            self.leave = !changed;
        }
        if let Some(open) = &self.open {
            let word = text[..open.offer.replace.start].chars().count();
            let word = edit.galley.pos_from_cursor(CCursor::new(word)).left() + edit.galley_pos.x;
            let left = word.clamp(boxed.left(), boxed.right()) - TEXT_IN;
            let clicked = show_offer(ui, p, bar.id, pos2(left, boxed.bottom()), open, &mono(12.5), true);
            if let Some(index) = clicked {
                changed = self.accept(ui, bar, text, index);
            } else if !focused {
                self.close();
            }
        }
        // While it's open these keys are its own; otherwise Tab and Escape leave the box.
        let mine = self.is_open();
        let filter = EventFilter { tab: mine, escape: mine, horizontal_arrows: true, vertical_arrows: true };
        ui.memory_mut(|m| m.set_focus_lock_filter(bar.id, filter));
        if changed || self.leave {
            ui.ctx().request_repaint();
        }
        changed
    }

    fn look(&mut self, bar: Bar, text: &str, cursor: usize, forced: bool) {
        let offer = clause::suggest(text, cursor, bar.clause, bar.known, forced, bar.dialect);
        let coming = bar.known.coming();
        self.waiting = (offer.is_none() && coming.any()).then(|| Waiting::new(text, cursor, forced, coming));
        self.open = offer.map(|offer| OpenOffer { offer, selected: None, forced, version: 0 });
    }

    /// A fresh look as something's typed, or what it waited on comes. Otherwise an open
    /// list only follows the cursor within its word.
    fn follow(&mut self, bar: Bar, text: &str, cursor: usize, changed: bool, typed: bool) {
        let forced = self.open.as_ref().is_some_and(|open| open.forced);
        if changed && typed {
            return self.look(bar, text, cursor, forced);
        }
        self.waiting = self.waiting.filter(|waiting| waiting.is_for(text, cursor));
        if let Some(waiting) = self.waiting.filter(|waiting| waiting.had != bar.known.coming()) {
            return self.look(bar, text, cursor, waiting.forced);
        }
        let Some(before) = self.open.take() else { return };
        self.look(bar, text, cursor, forced);
        let same_word = |open: &OpenOffer| open.offer.replace.start == before.offer.replace.start;
        self.open = self.open.take().filter(same_word);
        // One that's chosen stays so until the text is another.
        if let Some(open) = self.open.as_mut().filter(|_| !changed) {
            let chosen = before.selected.and_then(|at| before.offer.items.get(at));
            open.selected = chosen.and_then(|chosen| open.offer.items.iter().position(|i| i == chosen));
        }
    }

    /// Puts the line at `index` in, and the cursor after it, or inside its brackets.
    fn accept(&mut self, ui: &Ui, bar: Bar, text: &mut String, index: usize) -> bool {
        let Some(open) = self.open.take() else { return false };
        self.close();
        let Offer { replace: Range { start, end }, items, .. } = open.offer;
        let Some(choice) = items.get(index) else { return false };
        text.replace_range(start..end, &choice.text);
        let cursor = start + choice.caret.unwrap_or(choice.text.len());
        let mut state = TextEdit::load_state(ui.ctx(), bar.id).unwrap_or_default();
        let at = CCursor::new(text[..cursor].chars().count());
        state.cursor.set_char_range(Some(CCursorRange::one(at)));
        TextEdit::store_state(ui.ctx(), bar.id, state);
        ui.memory_mut(|m| m.request_focus(bar.id));
        if choice.caret.is_some() {
            // The values that can go in the brackets of `status in ()`.
            self.look(bar, text, cursor, false);
        }
        true
    }
}

fn is_typing(event: &Event) -> bool {
    matches!(event, Event::Text(_) | Event::Paste(_) | Event::Ime(ImeEvent::Commit(_)))
}

/// Where the cursor was when the box was last drawn.
fn cursor_of(ui: &Ui, id: Id, text: &str) -> usize {
    let range = TextEdit::load_state(ui.ctx(), id).and_then(|state| state.cursor.char_range());
    range.map_or(text.len(), |range| char_to_byte(text, range.primary.index.0))
}

#[cfg(test)]
mod tests;
