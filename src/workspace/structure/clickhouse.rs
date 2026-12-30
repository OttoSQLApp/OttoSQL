//! What only a ClickHouse table has in Structure (design/clickhouse-tables.html): how a new one
//! keeps its rows, and the kinds of index, each said in plain words.

use egui::{Align2, Color32, FontId, Rect, Sense, Stroke, TextEdit, Ui, WidgetInfo, pos2, vec2};

use super::{
    DRAFT_CONTROL, Draft, EDGE, Edit, Event, Fonts, INSET, NO_COLUMN, PAD, combo_room, draft_hint, draft_row,
    raw_type, widest,
};
use crate::db::alter::clickhouse::{self, Engine, IndexKind, Keeps, Span};
use crate::db::alter::{Alter, ColumnRef, NewTable};
use crate::db::structure::Structure;
use crate::theme::{Palette, sans};
use crate::widgets::{self, Icon};

/// The rows under a new table's Storage.
pub(super) const ROWS: usize = 3;
/// Between a menu's own words and those at its right end.
const APART: f32 = 28.0;

/// How a new table keeps its rows: its engine, what it's sorted by and what it's split by. They
/// stay as they are once it's there.
pub(super) fn keeps(
    ui: &mut Ui,
    p: &Palette,
    f: &Fonts,
    a: &Alter,
    new: &NewTable,
    editable: bool,
    events: &mut Vec<Event>,
) {
    let was = &new.keeps;
    let mut now = was.clone();
    let left = f32::from(INSET);
    let label_width = widest(ui, &f.text, ["Engine", "Sorted by", "Split by"].into_iter()) + PAD * 2.0;
    let line = Stroke::new(1.0, p.border);
    let row = |ui: &mut Ui, label: &str, add: &mut dyn FnMut(&mut Ui)| {
        let top = ui.cursor().top();
        let range = ui.max_rect().x_range();
        ui.painter().hline(range, top + 0.5, line);
        ui.add_space(5.0);
        ui.horizontal_top(|ui| {
            ui.add_space(left);
            let (rect, _) = ui.allocate_exact_size(vec2(label_width, DRAFT_CONTROL), Sense::hover());
            let at = pos2(rect.left(), rect.center().y);
            ui.painter().text(at, Align2::LEFT_CENTER, label, f.text.clone(), p.muted);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 4.0);
                // To where the lists end that can be seen, as they can be wider than that.
                let seen = ui.clip_rect().right() - ui.cursor().left() - f32::from(EDGE);
                ui.set_max_width(ui.available_width().min(seen.max(240.0)).min(560.0));
                ui.add_enabled_ui(editable, |ui| add(ui));
            });
        });
        ui.add_space(5.0);
    };
    let named = |id: u64| a.added.iter().find(|c| c.id == id).filter(|c| !c.name.is_empty());
    let sorted: Vec<String> = was.sorted.iter().filter_map(|id| Some(named(*id)?.name.clone())).collect();

    row(ui, "Engine", &mut |ui| {
        let words: Vec<(&str, &str)> = Engine::ALL.iter().map(|e| (e.name(), e.does())).collect();
        let at = Engine::ALL.iter().position(|e| *e == was.engine).unwrap_or(0);
        if let Some(picked) = menu(ui, p, "Engine", &words, at, (&f.sql, &sans(12.0))) {
            now.engine = Engine::ALL[picked];
        }
        if was.engine != Engine::Plain {
            let color = if sorted.is_empty() { p.accent } else { p.muted };
            let about = egui::RichText::new(was.engine.about(&sorted)).font(sans(11.5)).color(color);
            ui.add(egui::Label::new(about).wrap());
        }
    });

    row(ui, "Sorted by", &mut |ui| {
        ui.horizontal_wrapped(|ui| {
            for id in &was.sorted {
                let Some(c) = named(*id) else { continue };
                if chip(ui, p, &f.sql, &c.name) {
                    now.sorted.retain(|s| s != id);
                }
            }
            let left: Vec<&crate::db::alter::NewColumn> = a
                .added
                .iter()
                .filter(|c| !c.name.is_empty() && !was.sorted.contains(&c.id))
                .filter(|c| clickhouse::sorts(&c.type_name))
                .collect();
            if left.is_empty() {
                return;
            }
            let combo = egui::ComboBox::from_id_salt("sort-by")
                .icon(widgets::dropdown_chevron(p.muted))
                .selected_text("Add a column…")
                .show_ui(ui, |ui| {
                    for c in &left {
                        if ui.selectable_label(false, &c.name).clicked() {
                            now.sorted.push(c.id);
                        }
                    }
                });
            let id = combo.response.id;
            ui.ctx().accesskit_node_builder(id, |node| node.set_label("Sort by another column"));
        });
    });

    row(ui, "Split by", &mut |ui| {
        let mut choices: Vec<(String, Option<(Span, u64)>)> = vec![("Nothing".to_owned(), None)];
        for c in a.added.iter().filter(|c| !c.name.is_empty() && clickhouse::is_date(&c.type_name)) {
            for span in Span::ALL {
                choices.push((format!("The {} of {}", span.name(), c.name), Some((span, c.id))));
            }
        }
        // One whose column can't be split by any more is still what's staged.
        if !choices.iter().any(|(_, split)| *split == was.split)
            && let Some((span, id)) = was.split
        {
            let name = named(id).map_or(NO_COLUMN, |c| c.name.as_str());
            choices.push((format!("The {} of {name}", span.name()), was.split));
        }
        let words: Vec<(&str, &str)> = choices.iter().map(|(name, _)| (name.as_str(), "")).collect();
        let at = choices.iter().position(|(_, split)| *split == was.split).unwrap_or(0);
        ui.horizontal(|ui| {
            if let Some(picked) = menu(ui, p, "Split by", &words, at, (&sans(13.0), &f.sql)) {
                now.split = choices[picked].1;
            }
            let about = match was.split {
                None => "Fine for most tables.",
                Some((Span::Month, _)) => "Lets you delete a whole month at once.",
                Some((Span::Day, _)) => "Lets you delete a whole day at once.",
            };
            draft_hint(ui, p, about);
        });
    });
    ui.painter().hline(ui.max_rect().x_range(), ui.cursor().top(), line);
    if now != *was {
        events.push(Event::Edit(Edit::Keeps(now)));
    }
}

/// Under them.
pub(super) fn sorting_note(keeps: &Keeps) -> String {
    let what = if keeps.sorted.is_empty() {
        "With nothing to sort by, every search goes through all the rows."
    } else {
        "Searches by the first column it's sorted by are the fast ones."
    };
    format!("{what} How a table is sorted can't be changed later.")
}

/// A column the table is sorted by, with its ×; whether that was clicked.
fn chip(ui: &mut Ui, p: &Palette, font: &FontId, name: &str) -> bool {
    let galley = ui.painter().layout_no_wrap(name.to_owned(), font.clone(), p.fg);
    let size = vec2(galley.size().x + 32.0, 24.0);
    // In the middle of a line as high as the menu after them.
    let (line, _) = ui.allocate_exact_size(vec2(size.x, DRAFT_CONTROL), Sense::hover());
    let rect = Rect::from_center_size(line.center(), size);
    ui.painter().rect_filled(rect, 5, p.hov);
    ui.painter().galley(pos2(rect.left() + 8.0, rect.center().y - galley.size().y / 2.0), galley, p.fg);
    let cross = Rect::from_center_size(pos2(rect.right() - 13.0, rect.center().y), vec2(20.0, 20.0));
    let response = ui.interact(cross, ui.scope_id().with(("sorted", name)), Sense::click());
    let label = format!("Don't sort by {name}");
    response.widget_info(|| WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), &label));
    let color = if response.hovered() || response.has_focus() { p.fg } else { p.muted };
    if response.hovered() {
        ui.painter().rect_filled(cross, 4, p.border);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    Icon::Cross.paint(ui.painter(), cross.center(), color);
    response.on_hover_text(label).clicked()
}

/// A menu whose choices each have words at their right end too, `(name, aside)`, in `fonts`. The
/// one that was picked.
fn menu(
    ui: &mut Ui,
    p: &Palette,
    label: &str,
    choices: &[(&str, &str)],
    at: usize,
    fonts: (&FontId, &FontId),
) -> Option<usize> {
    let words = |ui: &Ui, text: &str, font: &FontId, color: Color32| {
        ui.painter().layout_no_wrap(text.to_owned(), font.clone(), color)
    };
    let wide = |ui: &Ui, (name, aside): &(&str, &str)| {
        let aside = if aside.is_empty() { 0.0 } else { words(ui, aside, fonts.1, p.muted).size().x + APART };
        words(ui, name, fonts.0, p.fg).size().x + aside
    };
    let inside = choices.iter().map(|choice| wide(ui, choice)).fold(0.0, f32::max);
    let width = (inside + combo_room(ui)).min(ui.available_width());
    let mut picked = None;
    // Drawn, as a combo box has words for its left end alone.
    let draw = |ui: &Ui, area: Rect, (name, aside): (&str, &str), on: bool| {
        let name = words(ui, name, fonts.0, if on { p.accent } else { p.fg });
        let aside = words(ui, aside, fonts.1, p.muted);
        let y = area.center().y;
        ui.painter().galley(pos2(area.left(), y - name.size().y / 2.0), name, p.fg);
        ui.painter().galley(pos2(area.right() - aside.size().x, y - aside.size().y / 2.0), aside, p.muted);
    };
    let combo = egui::ComboBox::from_id_salt(("menu", label))
        .icon(widgets::dropdown_chevron(p.muted))
        .width(width)
        .selected_text("")
        .show_ui(ui, |ui| {
            let around = ui.spacing().menu_margin.sum().x + ui.visuals().window_stroke.width * 2.0;
            ui.set_min_width(width - around);
            for (n, choice) in choices.iter().enumerate() {
                let pad = ui.spacing().button_padding.x;
                let size = vec2(ui.available_width(), 26.0);
                let (rect, response) = ui.allocate_exact_size(size, Sense::click());
                let said = [choice.0, choice.1].join(" ");
                response.widget_info(|| {
                    WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), n == at, said.trim())
                });
                if response.hovered() || response.has_focus() {
                    ui.painter().rect_filled(rect, 4, p.hov);
                }
                draw(ui, rect.shrink2(vec2(pad, 0.0)), *choice, n == at);
                if response.clicked() {
                    picked = Some(n);
                    ui.close();
                }
            }
        });
    let spacing = ui.spacing();
    let mut area = combo.response.rect.shrink2(vec2(spacing.button_padding.x, 0.0));
    area.max.x -= spacing.icon_width + spacing.icon_spacing;
    if let Some(choice) = choices.get(at) {
        draw(ui, area, *choice, false);
        let said = format!("{label}: {}", choice.0);
        ui.ctx().accesskit_node_builder(combo.response.id, |node| node.set_label(said));
    }
    picked.filter(|n| *n != at)
}

const ANOTHER: &str = "Another kind";

/// The kinds of index that are of use on what's picked so far; all of them before that.
fn offered(draft: &Draft, s: &Structure, a: &Alter) -> Vec<&'static IndexKind> {
    let types: Vec<String> = draft.columns.iter().flatten().filter_map(|c| kind_of(a, s, c)).collect();
    clickhouse::INDEXES.iter().filter(|k| types.iter().all(|t| clickhouse::suits(k, t))).collect()
}

fn kind_of(a: &Alter, s: &Structure, column: &ColumnRef) -> Option<String> {
    match column {
        ColumnRef::Existing(name) => {
            s.columns.iter().find(|c| c.name == *name).map(|c| clickhouse::type_now(a, c))
        }
        ColumnRef::Added(_) => raw_type(a, s, column),
    }
}

/// The kind of index, and under it what that's good for (3A in the design).
pub(super) fn kind_row(
    ui: &mut Ui,
    p: &Palette,
    f: &Fonts,
    draft: &mut Draft,
    s: &Structure,
    a: &Alter,
    room: f32,
) {
    let kinds = offered(draft, s, a);
    // One that's no use on the column that was picked since makes way for the first that is.
    let known = clickhouse::index_kind(if draft.method.is_empty() { "minmax" } else { &draft.method });
    if !draft.other && known.is_none_or(|k| !kinds.contains(&k)) {
        match kinds.first() {
            Some(first) if known.is_some() || draft.method.is_empty() => {
                draft.method = first.method.to_owned()
            }
            // An index that's there, of a kind that has no words here.
            _ => draft.other = true,
        }
    }
    draft_row(ui, p, "Kind", DRAFT_CONTROL, room, |ui| {
        let mut choices: Vec<(&str, &str)> = kinds.iter().map(|k| (k.name, k.method)).collect();
        choices.push((ANOTHER, ""));
        let now = clickhouse::index_kind(if draft.method.is_empty() { "minmax" } else { &draft.method });
        let at = kinds.iter().position(|k| !draft.other && now == Some(k)).unwrap_or(kinds.len());
        if let Some(picked) = menu(ui, p, "Kind", &choices, at, (&sans(13.0), &f.sql)) {
            draft.other = picked == kinds.len();
            draft.method = kinds.get(picked).map_or_else(String::new, |k| k.method.to_owned());
        }
        ui.set_max_width(room.min(460.0));
        if draft.other {
            let field = ui.add(
                TextEdit::singleline(&mut draft.method)
                    .font(f.sql.clone())
                    .hint_text("tokenbf_v1(10240, 3, 0)")
                    .desired_width(room.min(340.0)),
            );
            ui.ctx().accesskit_node_builder(field.id, |node| node.set_label("Index kind"));
        }
        let about = match now.filter(|_| !draft.other) {
            Some(kind) => kind.about,
            None => "Any other kind, typed as ClickHouse writes it.",
        };
        let search = match (&draft.columns[..], now.filter(|_| !draft.other)) {
            ([Some(column)], Some(kind)) => kind_of(a, s, column)
                .map(|t| format!(" {}", clickhouse::searches(kind.method, &a.name_of(column), &t))),
            _ => None,
        };
        let text = format!("{about}{}", search.unwrap_or_default());
        ui.add(egui::Label::new(egui::RichText::new(text).font(sans(11.5)).color(p.muted)).wrap());
    });
}
