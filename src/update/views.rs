//! What updates look like: the word in a database window's toolbar and the card
//! it opens, What's new, and the links and buttons Settings shares with them
//! (design/auto-update.html).

use std::time::Duration;

use egui::{
    Align, Color32, CursorIcon, Frame, Id, Label, Layout, Margin, Modal, OpenUrl, Popup, PopupCloseBehavior,
    Rect, RectAlign, Response, RichText, Role, ScrollArea, Sense, Shadow, Stroke, StrokeKind, Ui, ViewportId,
    WidgetInfo, pos2, vec2,
};

use super::changes::Changes;
use super::{Act, Ask, Notice, fetch};
use crate::settings;
use crate::theme::{Palette, sans, semibold};
use crate::widgets::{self, Icon, Kind};

/// How often a download is looked at while it's on screen.
const PROGRESS: Duration = Duration::from_millis(100);
const CARD_WIDTH: f32 = 268.0;

/// Each window's own: tests draw several in one.
fn card_id(window: ViewportId) -> Id {
    Id::unique(("update-card", window))
}

fn news_id(window: ViewportId) -> Id {
    Id::unique(("whats-new", window))
}

/// What's new, open in this window.
#[derive(Clone, Default)]
struct News(Vec<Changes>);

/// The toolbar's word about a new version, and its card once clicked, in
/// `window`; nothing when there's nothing to say. `p` is the toolbar's palette. Where there's no
/// room for the word, only its dot.
pub fn word(ui: &mut Ui, p: &Palette, window: ViewportId) {
    let ctx = ui.ctx().clone();
    let updates = super::get(&ctx);
    let Some(notice) = updates.notice(settings::updating(&ctx)) else {
        Popup::close_id(&ctx, card_id(window));
        return;
    };
    let color = if notice.bad { p.err } else { p.accent };
    let galley = ui.painter().layout_no_wrap(notice.word.clone(), sans(12.5), color);
    let (dot, gap, pad) = (7.0, 7.0, 9.0);
    let whole = pad + dot + gap + galley.size().x + pad;
    let room = ui.available_width();
    if room < pad + dot + pad {
        return;
    }
    let worded = whole <= room;
    let size = vec2(if worded { whole } else { pad + dot + pad }, 28.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    // An id of its own, so the card stays open as the word changes.
    let response = ui.interact(rect, card_id(window).with("word"), Sense::click());
    let open = Popup::is_id_open(&ctx, card_id(window));
    response.widget_info(|| WidgetInfo::selected(Role::Button, true, open, &notice.word));
    if open || response.hovered() {
        ui.painter().rect_filled(rect, 7, p.hov);
    }
    ui.painter().circle_filled(pos2(rect.left() + pad + dot / 2.0, rect.center().y), dot / 2.0, color);
    if worded {
        let at = pos2(rect.left() + pad + dot + gap, rect.center().y - galley.size().y / 2.0);
        ui.painter().galley(at, galley, color);
    }
    widgets::focus_ring(ui, &response, rect, 7);
    let response = if worded { response } else { response.on_hover_text(&notice.word) };

    let white = Palette::of(&ctx);
    let frame = Frame::new()
        .fill(white.surface)
        .stroke(Stroke::new(1.0, white.border_strong))
        .corner_radius(9)
        .shadow(Shadow { offset: [0, 6], blur: 20, spread: 0, color: white.shadow })
        .inner_margin(Margin { left: 12, right: 12, top: 11, bottom: 10 });
    let act = Popup::from_toggle_button_response(&response)
        .id(card_id(window))
        .align(RectAlign::BOTTOM_END)
        .gap(6.0)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .frame(frame)
        .width(CARD_WIDTH)
        .show(|ui| card(ui, &white, &notice))
        .and_then(|shown| shown.inner);
    match act {
        Some(Pressed::Hide) => {
            Popup::close_id(&ctx, card_id(window));
            updates.hide(&ctx);
        }
        Some(Pressed::Act(act)) => {
            if act != Act::Download {
                Popup::close_id(&ctx, card_id(window));
            }
            do_it(&ctx, act, window);
        }
        None => {}
    }
}

enum Pressed {
    Hide,
    Act(Act),
}

/// What the word opens: what's happened, and what can be done about it.
fn card(ui: &mut Ui, p: &Palette, notice: &Notice) -> Option<Pressed> {
    let mut pressed = None;
    ui.set_width(CARD_WIDTH);
    ui.spacing_mut().item_spacing.y = 3.0;
    ui.horizontal(|ui| {
        let color = if notice.bad { p.err } else { p.fg };
        ui.label(RichText::new(&notice.title).font(semibold(12.5)).color(color));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if hide_button(ui, p).clicked() {
                pressed = Some(Pressed::Hide);
            }
        });
    });
    if !notice.text.is_empty() {
        ui.add(Label::new(RichText::new(&notice.text).font(sans(12.0)).color(p.muted)).wrap());
    }
    if let Some(share) = notice.progress {
        meter(ui, p, CARD_WIDTH, share);
    }
    if !notice.acts.is_empty() {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let (main, links): (Vec<Act>, Vec<Act>) =
                notice.acts.iter().partition(|act| matches!(act, Act::Download | Act::Restart));
            for act in links {
                if link(ui, p, label(act), 12.5) {
                    pressed = Some(Pressed::Act(act));
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                for act in main {
                    if small_button(ui, p, Kind::Primary, label(act), true).clicked() {
                        pressed = Some(Pressed::Act(act));
                    }
                }
            });
        });
    }
    pressed
}

/// The card's ×: says it all when it's pointed at.
fn hide_button(ui: &mut Ui, p: &Palette) -> Response {
    const LABEL: &str = "Hide until OttoSQL is next opened";
    let (rect, response) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, LABEL));
    if response.hovered() {
        ui.painter().rect_filled(rect, 5, p.hov);
    }
    let color = if response.hovered() { p.fg } else { p.muted };
    Icon::Cross.paint_sized(ui.painter(), rect.center(), color, 12.0);
    widgets::focus_ring(ui, &response, rect, 5);
    response.on_hover_text(LABEL)
}

/// What a thing to do is called.
pub fn label(act: Act) -> &'static str {
    match act {
        Act::WhatsNew => "What's new",
        Act::Download => "Download",
        Act::Restart => "Restart now",
        Act::Report => "Report it",
        Act::Releases => "All releases on GitHub",
    }
}

/// Does what a button or link in `window` says.
pub fn do_it(ctx: &egui::Context, act: Act, window: ViewportId) {
    let updates = super::get(ctx);
    match act {
        Act::WhatsNew => {
            let news = News(updates.whats_new());
            ctx.data_mut(|d| d.insert_temp(news_id(window), news));
        }
        Act::Download => updates.ask(Ask::Download, ctx),
        Act::Restart => updates.ask(Ask::Restart, ctx),
        Act::Report => ctx.open_url(OpenUrl::new_tab(fetch::ISSUES)),
        Act::Releases => ctx.open_url(OpenUrl::new_tab(fetch::RELEASES)),
    }
}

/// Whether What's new is open in this window, over everything else in it.
pub fn whats_new_is_open(ctx: &egui::Context, window: ViewportId) -> bool {
    ctx.data(|d| d.get_temp::<News>(news_id(window))).is_some()
}

/// What's new, if it's been opened in this window: each version the update
/// brings, the newest first. `in_toolbar` is whether this window has the word,
/// where a download started here goes on to be shown.
pub fn whats_new(ctx: &egui::Context, p: &Palette, window: ViewportId, in_toolbar: bool) {
    let id = news_id(window);
    let Some(News(news)) = ctx.data(|d| d.get_temp::<News>(id)) else { return };
    let updates = super::get(ctx);
    let next = updates.next(settings::updating(ctx));
    let frame = Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border_strong))
        .corner_radius(10)
        .inner_margin(Margin::same(20));
    let mut close = false;
    let mut act = None;
    let modal = Modal::new(id.with("dialog")).frame(frame).show(ctx, |ui| {
        ui.set_width(460.0);
        ui.label(RichText::new("What's new").font(semibold(15.0)).color(p.fg));
        ui.add_space(2.0);
        let tallest = (ctx.content_rect().height() - 190.0).clamp(80.0, 420.0);
        ScrollArea::vertical().max_height(tallest).auto_shrink([false, true]).show(ui, |ui| {
            ui.set_width(ui.available_width());
            for changes in &news {
                version(ui, p, changes);
            }
            if news.is_empty() {
                ui.label(RichText::new("The releases page says what's new.").font(sans(12.5)).color(p.muted));
            }
        });
        ui.add_space(16.0);
        widgets::button_row(ui, |ui| {
            if let Some(next) = next
                && widgets::button(ui, p, Kind::Primary, label(next), true).clicked()
            {
                act = Some(next);
            }
            close = widgets::button(ui, p, Kind::Outline, "Close", true).clicked();
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                if link(ui, p, label(Act::Releases), 12.5) {
                    do_it(ui.ctx(), Act::Releases, window);
                }
            });
        });
    });
    if close || act.is_some() || modal.should_close() {
        ctx.data_mut(|d| d.remove_temp::<News>(id));
    }
    if let Some(act) = act {
        do_it(ctx, act, window);
        if act == Act::Download && in_toolbar {
            Popup::open_id(ctx, card_id(window));
        }
    }
}

fn version(ui: &mut Ui, p: &Palette, changes: &Changes) {
    ui.spacing_mut().item_spacing.y = 3.0;
    ui.spacing_mut().interact_size.y = 18.0;
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 7.0;
        ui.label(RichText::new(changes.version.to_string()).font(semibold(13.0)).color(p.fg));
        if let Some(day) = &changes.day {
            ui.label(RichText::new(day).font(sans(12.5)).color(p.faint));
        }
    });
    ui.add_space(3.0);
    for line in &changes.lines {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let (rect, _) = ui.allocate_exact_size(vec2(8.0, 18.0), Sense::hover());
            ui.painter().circle_filled(pos2(rect.right() - 3.0, rect.top() + 9.0), 1.8, p.muted);
            ui.add(Label::new(RichText::new(line).font(sans(12.5)).color(p.fg)).wrap());
        });
    }
}

/// How much of a download has come. While it's on screen, the window looks again.
pub fn meter(ui: &mut Ui, p: &Palette, width: f32, share: f32) {
    ui.add_space(4.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, 4.0), Sense::hover());
    response.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::ProgressIndicator, true, "Downloaded");
        info.value = Some(f64::from(share * 100.0).round());
        info
    });
    ui.painter().rect_filled(rect, 2, p.hov);
    let filled = Rect::from_min_size(rect.min, vec2(rect.width() * share, rect.height()));
    ui.painter().rect_filled(filled, 2, p.accent);
    ui.add_space(2.0);
    ui.ctx().request_repaint_after(PROGRESS);
}

/// Words that do something, in the action colour; underlined when pointed at.
pub fn link(ui: &mut Ui, p: &Palette, text: &str, size: f32) -> bool {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), sans(size), p.accent);
    let (rect, response) = ui.allocate_exact_size(galley.size() + vec2(0.0, 6.0), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, text));
    let at = pos2(rect.left(), rect.center().y - galley.size().y / 2.0);
    let under = at.y + galley.size().y;
    ui.painter().galley(at, galley, p.accent);
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        ui.painter().hline(rect.x_range(), under, Stroke::new(1.0, p.accent));
    }
    widgets::focus_ring(ui, &response, rect.expand2(vec2(3.0, 0.0)), 4);
    response.clicked()
}

/// A button for beside a line of text: shorter than a dialog's.
pub fn small_button(ui: &mut Ui, p: &Palette, kind: Kind, label: &str, enabled: bool) -> Response {
    let main = kind == Kind::Primary;
    let font = if main { semibold(12.0) } else { sans(12.0) };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(vec2(galley.size().x + 22.0, 26.0), sense);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
    let hovered = enabled && response.hovered();
    let (fill, stroke, text) = if main {
        let fill = if hovered { p.accent.gamma_multiply(0.9) } else { p.accent };
        (fill, Stroke::NONE, p.accent_ink)
    } else {
        (if hovered { p.hov } else { p.surface }, Stroke::new(1.0, p.border_strong), p.fg)
    };
    let alpha = if enabled { 1.0 } else { 0.5 };
    ui.painter().rect(rect, 7, fill.gamma_multiply(alpha), stroke, StrokeKind::Inside);
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, text.gamma_multiply(alpha));
    widgets::focus_ring(ui, &response, rect, 7);
    response
}
