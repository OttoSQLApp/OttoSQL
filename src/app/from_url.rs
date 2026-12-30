//! Connecting from a pasted URL (CONN-20, design/paste-a-url.html): "Paste URL"
//! on a new connection's form opens a small dialog, and ⌘V does the same
//! without it, in Host, in Database file, or with no box in use. It only fills
//! the form in. What it did is said over the boxes, with an Undo; the URL
//! itself isn't kept.

use egui::text::{CCursor, CCursorRange, LayoutJob};
use egui::{
    Align, Context, CursorIcon, Event, Frame, Id, Key, Layout, Margin, Modal, Rect, Response, RichText, Role,
    Sense, Stroke, TextEdit, TextFormat, Ui, UiBuilder, ViewportCommand, WidgetInfo, pos2, vec2,
};

use super::{Banner, ConnectApp, Dialog, Target};
use crate::from_url::{self, FromUrl, NotRead};
use crate::model::{Draft, Environment, Field, HttpTls, expand_home};
use crate::theme::{Palette, sans, semibold};
use crate::widgets::{self, InputOpts, Kind};

/// How long the clipboard has to answer before the dialog says it's empty.
const PASTE_WAIT: f64 = 0.4;
/// How much of a text that's no URL the dialog's box shows.
const SHOWN: usize = 500;

/// What a URL did to the form, until it's saved or left.
pub(super) struct Filled {
    /// The form before the first URL pasted in it, for Undo.
    before: Draft,
    /// The environment as it was left, to tell whether one was picked since.
    environment: Option<Environment>,
    file: Option<String>,
    notes: Vec<Note>,
    /// The words the URL had where its password goes, until one is typed.
    pub(super) missing_password: Option<String>,
}

struct Note {
    strong: String,
    rest: String,
    /// It's about the file the URL named, and goes once another is chosen.
    about_file: bool,
}

/// The dialog's box, and what came of the last try.
#[derive(Default)]
pub(super) struct UrlBox {
    text: String,
    wrong: Option<NotRead>,
    /// When the clipboard was asked for.
    asked: Option<f64>,
    nothing: bool,
    focus: bool,
    /// Its text is to be selected, so that what's pasted or typed next replaces it.
    select: bool,
}

impl ConnectApp {
    pub(super) fn host_id(&self) -> Id {
        Id::unique(("form-host", self.view_id))
    }

    pub(super) fn path_id(&self) -> Id {
        Id::unique(("form-path", self.view_id))
    }

    /// Takes a pasted URL before the box in use gets it as text. Anything else
    /// pasted goes where it always has.
    pub(super) fn catch_paste(&mut self, ctx: &Context) {
        let pasted = ctx.input(|i| {
            i.events.iter().rev().find_map(|e| match e {
                Event::Paste(text) => Some(text.clone()),
                _ => None,
            })
        });
        let Some(text) = pasted else { return };
        let caught = match self.view.dialog {
            Some(Dialog::Url) => self.pasted_in_the_dialog(&text),
            Some(_) => false,
            None => self.pasted_on_the_form(&text, ctx),
        };
        if caught {
            ctx.input_mut(|i| i.events.retain(|e| !matches!(e, Event::Paste(_))));
        }
    }

    fn pasted_in_the_dialog(&mut self, text: &str) -> bool {
        self.view.url.asked = None;
        self.view.url.nothing = false;
        match from_url::read(text) {
            Ok(url) => self.read_in_the_dialog(&url),
            // A piece for the URL being typed there.
            Err(_) if !self.view.url.text.is_empty() => return false,
            Err(wrong) => {
                let line = text.trim().lines().next().unwrap_or_default();
                self.view.url.text = line.chars().take(SHOWN).collect();
                self.view.url.wrong = Some(wrong);
                self.view.url.select = true;
            }
        }
        true
    }

    fn pasted_on_the_form(&mut self, text: &str, ctx: &Context) -> bool {
        let focused = ctx.memory(|m| m.focused());
        let its_own_box = focused == Some(self.host_id()) || focused == Some(self.path_id());
        if !its_own_box && focused.is_some() {
            return false;
        }
        match from_url::read(text) {
            Ok(url) if its_own_box => self.fill(&url),
            Ok(url) => {
                self.view.waiting = Some(url);
                self.request(Target::Url);
            }
            Err(NotRead::NotAUrl) => return false,
            Err(wrong) => {
                let (title, hint) = wrong.says();
                self.view.banner =
                    Some(Banner { ok: false, title, hint: Some(hint.to_owned()), trust: None });
            }
        }
        true
    }

    /// The dialog has its URL: it goes, and the form behind it is filled in.
    fn read_in_the_dialog(&mut self, url: &FromUrl) {
        self.view.dialog = None;
        self.view.url = UrlBox::default();
        self.fill(url);
    }

    /// Fills the form in from `url`. A saved connection keeps its environment,
    /// and a new one what was picked for it; otherwise it's Local for this
    /// computer and left to be picked for any other.
    pub(super) fn fill(&mut self, url: &FromUrl) {
        let saved = self.password_saved();
        let last = self.view.filled.take();
        let was = last.as_ref().map_or(self.view.baseline.environment, |f| f.environment);
        let draft = &mut self.view.draft;
        let picked = draft.environment != was;
        let mut before = last.map_or_else(|| draft.clone(), |f| f.before);
        // One picked since the last URL isn't its to undo.
        if picked {
            before.environment = draft.environment;
        }
        // Nothing of the last URL's stays with this one's.
        draft.unfill(&before);
        draft.fill(url, saved);
        if self.view.selected.is_none() && !picked {
            draft.environment = draft.likely_environment();
        }
        let has_password = draft.password.as_ref().map_or(saved, |p| !p.is_empty());
        let missing_password = url.missing_password.clone().filter(|_| !has_password);
        if missing_password.is_some() {
            self.view.focus = Some(Field::Password);
        }
        self.view.filled = Some(Filled {
            before,
            environment: draft.environment,
            file: draft.driver.is_file().then(|| draft.path.clone()),
            notes: notes(url, draft),
            missing_password,
        });
        self.view.invalid = None;
        self.view.banner = None;
        self.view.testing = None;
    }

    /// Puts the boxes back as they were; an environment picked since stays.
    fn undo_fill(&mut self) {
        let Some(filled) = self.view.filled.take() else { return };
        let picked = self.view.draft.environment != filled.environment;
        self.view.draft.unfill(&filled.before);
        if !picked {
            self.view.draft.environment = filled.before.environment;
        }
        self.view.invalid = None;
        self.view.banner = None;
        self.view.testing = None;
    }

    /// Whether the password a URL had only words for is still to be typed,
    /// which then points the form at it.
    pub(super) fn lacks_password(&mut self) -> bool {
        let file = self.view.draft.driver.is_file();
        let missing = self.view.filled.as_ref().and_then(|f| f.missing_password.as_ref());
        let Some(words) = missing.filter(|_| !file) else { return false };
        self.view.banner = Some(Banner {
            ok: false,
            title: "The password is still missing".to_owned(),
            hint: Some(format!("The URL had {words} where it goes.")),
            trust: None,
        });
        self.view.invalid = Some(Field::Password);
        self.view.focus = Some(Field::Password);
        true
    }

    /// A section's heading, with Paste URL across from it on a new connection.
    /// Once a URL has filled it in, that and Undo are there instead, and what
    /// else there is to know is under it.
    ///
    /// A saved connection has no such button: it keeps its name and environment
    /// whatever is pasted, so a production URL put in the sample's form would be
    /// opened as Local. Pasting in Host is there for changing one on purpose.
    pub(super) fn section_heading(&mut self, ui: &mut Ui, p: &Palette, name: &str) {
        let heading = widgets::caps_sans(ui, p, name).rect;
        // Beside the heading without making its line taller, so no box moves.
        let line = Rect::from_center_size(heading.center(), vec2(0.0, 22.0));
        let line =
            Rect::from_min_max(pos2(heading.right(), line.top()), pos2(ui.max_rect().right(), line.bottom()));
        let mut beside =
            ui.new_child(UiBuilder::new().max_rect(line).layout(Layout::right_to_left(Align::Center)));
        let draft = &self.view.draft;
        let Some(filled) = self.view.filled.as_ref().filter(|f| f.file.is_some() == draft.driver.is_file())
        else {
            if self.view.selected.is_none() && paste_button(&mut beside, p).clicked() {
                self.view.url = UrlBox { focus: true, ..Default::default() };
                self.view.dialog = Some(Dialog::Url);
            }
            return;
        };
        beside.spacing_mut().item_spacing.x = 3.0;
        let undo = widgets::link(&mut beside, p, "Undo");
        beside.label(RichText::new("Filled in from the URL ·").font(sans(12.0)).color(p.muted));

        let same_file = filled.file.as_ref().is_none_or(|f| *f == draft.path);
        let mut told = filled.notes.iter().filter(|n| same_file || !n.about_file).peekable();
        if told.peek().is_some() {
            ui.add_space(2.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                for note in told {
                    let mut job = LayoutJob::default();
                    job.append(&note.strong, 0.0, TextFormat::simple(sans(12.0), p.fg));
                    job.append(&note.rest, 0.0, TextFormat::simple(sans(12.0), p.muted));
                    ui.label(job);
                }
            });
        }
        if undo {
            self.undo_fill();
        }
    }

    pub(super) fn url_dialog(&mut self, ctx: &Context, p: &Palette) {
        const TITLE: &str = "New connection from a URL";
        let frame = Frame::new()
            .fill(p.surface)
            .stroke(Stroke::new(1.0, p.border_strong))
            .corner_radius(10)
            .inner_margin(Margin::same(20));
        let now = ctx.input(|i| i.time);
        let state = &mut self.view.url;
        if let Some(asked) = state.asked {
            if now - asked > PASTE_WAIT {
                state.asked = None;
                state.nothing = true;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }

        let (mut go, mut cancel) = (false, false);
        let modal = Modal::new(Id::unique(("from-url", self.view_id))).frame(frame).show(ctx, |ui| {
            ui.set_width(480.0);
            let title = ui.label(RichText::new(TITLE).font(semibold(15.0)).color(p.fg));
            ui.add_space(8.0);
            let options = InputOpts {
                hint: "postgres://user:password@host/database",
                mono: false,
                invalid: state.wrong.is_some(),
                labelled_by: Some(title.id),
                ..Default::default()
            };
            let url = widgets::input(ui, p, &mut state.text, options);
            if url.changed() {
                state.wrong = None;
                state.nothing = false;
            }
            if url.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                go = true;
            }
            if std::mem::take(&mut state.focus) || go {
                url.request_focus();
            }
            if std::mem::take(&mut state.select)
                && let Some(mut edit) = TextEdit::load_state(ctx, url.id)
            {
                let end = CCursor::new(state.text.chars().count());
                edit.cursor.set_char_range(Some(CCursorRange::two(CCursor::default(), end)));
                edit.store(ctx, url.id);
            }
            ui.add_space(6.0);
            if let Some(wrong) = state.wrong {
                let (title, hint) = wrong.says();
                widgets::banner(ui, (p.err, p.err_tint), &title, Some(hint));
            } else {
                let line = if state.nothing {
                    "There's nothing to paste yet: copy the URL first."
                } else {
                    "Paste it here. You can check everything before connecting."
                };
                widgets::note_sans(ui, p, line);
            }
            ui.add_space(14.0);
            widgets::button_row(ui, |ui| {
                let label = if state.text.trim().is_empty() { "Paste and fill in" } else { "Fill in" };
                go |= widgets::button(ui, p, Kind::Primary, label, true).clicked();
                cancel = widgets::button(ui, p, Kind::Outline, "Cancel", true).clicked();
            });
        });
        if cancel || (!go && modal.should_close()) {
            self.view.dialog = None;
            self.view.url = UrlBox::default();
        } else if go && self.view.url.text.trim().is_empty() {
            // The clipboard comes as if ⌘V were pressed, and `catch_paste` reads it.
            self.view.url.asked = Some(now);
            self.view.url.focus = true;
            ctx.send_viewport_cmd(ViewportCommand::RequestPaste);
            ctx.request_repaint();
        } else if go {
            match from_url::read(&self.view.url.text) {
                Ok(url) => self.read_in_the_dialog(&url),
                Err(wrong) => self.view.url.wrong = Some(wrong),
            }
        }
    }
}

/// "Paste URL", in the accent's colour, its end in line with the boxes' under it.
fn paste_button(ui: &mut Ui, p: &Palette) -> Response {
    const WORDS: &str = "Paste URL";
    let galley = ui.painter().layout_no_wrap(WORDS.to_owned(), sans(12.5), p.accent);
    let (rect, response) = ui.allocate_exact_size(vec2(galley.size().x, 22.0), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, WORDS));
    let at = pos2(rect.left(), rect.center().y - galley.size().y / 2.0);
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        let under = at.y + galley.size().y;
        ui.painter().hline(rect.x_range(), under, Stroke::new(1.0, p.accent));
    }
    ui.painter().galley(at, galley, p.accent);
    widgets::focus_ring(ui, &response, rect.expand2(vec2(4.0, 0.0)), 4);
    response
}

/// What to know about a form just filled in: what was changed on the way, and
/// what has no box.
fn notes(url: &FromUrl, draft: &Draft) -> Vec<Note> {
    let note = |strong: &str, rest: String| Note { strong: strong.to_owned(), rest, about_file: false };
    let mut notes = Vec::new();
    if url.direct {
        let rest = " OttoSQL connects to Neon directly.".to_owned();
        notes.push(note("“-pooler” taken out of the host:", rest));
    }
    if let Some(port) = &url.native_port {
        let rest = format!(" ClickHouse's own programs use {port}. OttoSQL uses {}.", draft.port);
        notes.push(note("Another port:", rest));
    }
    if url.unchecked && draft.http_tls != HttpTls::Unchecked {
        let rest = " pick “On, certificate not checked” under TLS if you know the server is yours.";
        notes.push(note("The URL skips checking the certificate:", rest.to_owned()));
    }
    if url.servers > 1 {
        notes.push(note("", format!("The URL names {} servers. This is the first.", url.servers)));
    }
    if draft.driver.is_file() {
        let path = draft.path.trim();
        let file = expand_home(path);
        if path.is_empty() {
            let rest = "The URL names no file: use Browse… to choose one.".to_owned();
            notes.push(Note { about_file: true, ..note("", rest) });
        } else if !file.is_absolute() || !file.exists() {
            let rest = " a URL's path often starts from its project's folder. Use Browse… to choose it.";
            notes.push(Note { about_file: true, ..note("No such file:", rest.to_owned()) });
        }
    }
    let (named, more) = url.left_out.split_at(url.left_out.len().min(3));
    let more = (!more.is_empty()).then(|| format!("{} more", more.len()));
    let names: Vec<&str> = named.iter().chain(&more).map(String::as_str).collect();
    let listed = match names.as_slice() {
        [] => return notes,
        [one] => format!("Left out: {one}, which has no box here."),
        [first @ .., last] => format!("Left out: {} and {last}, which have no box here.", first.join(", ")),
    };
    notes.push(note("", listed));
    notes
}
