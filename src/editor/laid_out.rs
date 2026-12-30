//! The editor's text, coloured and laid out, kept from one key to the next a line at a time: a
//! key lays out only the lines it changed, and the rest are put back together around them.
//!
//! egui keeps each line too, but only while every frame asks for it, and hashing a long script
//! to ask costs more than drawing it. So a frame that changes nothing takes the whole layout
//! from here, and egui has forgotten the lines by the next key: letting go of a key draws such
//! a frame, so until 2026-12-27 each key laid the whole script out again.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use egui::text::{ByteIndex, LayoutJob, LayoutSection};
use egui::{FontId, Galley, Ui};

use super::highlight;
use super::sql::Dialect;
use crate::fonts;
use crate::theme::Palette;

pub struct LaidOut {
    text: String,
    look: Look,
    whole: Arc<Galley>,
    /// The text's lines, and some it had lately, by what's in them and how it's coloured. An
    /// opening quote colours everything after it anew and the closing one changes it back:
    /// lines from before it are still here then.
    lines: HashMap<u64, Arc<Galley>>,
}

/// What a layout is made for besides its text. Made for another, it's no use.
struct Look {
    dark: bool,
    font: FontId,
    letters: Arc<Galley>,
}

impl Look {
    fn now(ui: &Ui, font: &FontId) -> Self {
        Self { dark: ui.visuals().dark_mode, font: font.clone(), letters: fonts::letters(ui.ctx()) }
    }
}

impl PartialEq for Look {
    fn eq(&self, other: &Self) -> bool {
        self.dark == other.dark && self.font == other.font && Arc::ptr_eq(&self.letters, &other.letters)
    }
}

/// The text coloured and laid out: as it was, while nothing changed, which comparing the text
/// tells far sooner than colouring it does.
pub fn lay_out(
    kept: &mut Option<LaidOut>,
    ui: &Ui,
    text: &str,
    p: &Palette,
    dialect: Dialect,
    font: &FontId,
) -> Arc<Galley> {
    let look = Look::now(ui, font);
    let mut lines = match kept.take() {
        Some(k) if k.look == look && k.text == text => return kept.insert(k).whole.clone(),
        Some(k) if k.look == look => k.lines,
        _ => HashMap::new(),
    };
    let whole = put_together(ui, highlight(text, p, dialect, font), &mut lines);
    kept.insert(LaidOut { text: text.to_owned(), look, whole, lines }).whole.clone()
}

/// SQL that's shown, not edited (a table's DDL, a function's definition, a run in History),
/// coloured and laid out: kept until it changes, or the look it's made for does.
#[derive(Default)]
pub struct Shown(Option<(String, Look, Arc<Galley>)>);

impl Shown {
    /// What was made from `of`, or `job` laid out now and kept if that was something else.
    pub fn get(&mut self, ui: &Ui, of: &str, font: &FontId, job: impl FnOnce() -> LayoutJob) -> Arc<Galley> {
        let look = Look::now(ui, font);
        match &self.0 {
            Some((made_of, made_for, galley)) if made_of == of && *made_for == look => galley.clone(),
            _ => {
                let galley = ui.painter().layout_job(job());
                self.0 = Some((of.to_owned(), look, galley.clone()));
                galley
            }
        }
    }
}

/// The job laid out from the lines in `kept` and, for those not there, new ones, which are kept.
fn put_together(ui: &Ui, job: LayoutJob, kept: &mut HashMap<u64, Arc<Galley>>) -> Arc<Galley> {
    if !job.text.contains('\n') {
        return ui.painter().layout_job(job);
    }
    let mut used = Vec::new();
    let lines: Vec<Arc<Galley>> = split(&job)
        .map(|line| {
            let key = egui::util::hash(&line);
            used.push(key);
            kept.entry(key).or_insert_with(|| ui.painter().layout_job(line.job())).clone()
        })
        .collect();
    // Room for the text's lines coloured two ways, and for a line's versions as it's typed.
    if kept.len() > 2 * lines.len() + 100 {
        let used: std::collections::HashSet<u64> = used.into_iter().collect();
        kept.retain(|key, _| used.contains(key));
    }
    Arc::new(Galley::concat(Arc::new(job), &lines, ui.pixels_per_point()))
}

/// One line of a job, without its line end.
struct Line<'a> {
    whole: &'a LayoutJob,
    range: Range<usize>,
    /// The sections with any of it, those that only touch it too: they say how tall an empty one is.
    sections: &'a [LayoutSection],
}

impl Line<'_> {
    fn sections(&self) -> impl Iterator<Item = (Range<usize>, &LayoutSection)> {
        let Range { start, end } = self.range;
        self.sections.iter().map(move |s| {
            let from = s.byte_range.start.0.saturating_sub(start);
            (from..s.byte_range.end.0.min(end) - start, s)
        })
    }

    /// To be laid out by itself.
    fn job(&self) -> LayoutJob {
        LayoutJob {
            text: self.whole.text[self.range.clone()].to_owned(),
            sections: self
                .sections()
                .map(|(range, section)| LayoutSection {
                    byte_range: ByteIndex(range.start)..ByteIndex(range.end),
                    ..section.clone()
                })
                .collect(),
            wrap: self.whole.wrap,
            ..Default::default()
        }
    }
}

/// What makes one line's layout unlike another's, within a [`Look`]: [`highlight`] sets no more.
impl Hash for Line<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.whole.text[self.range.clone()].hash(state);
        for (range, section) in self.sections() {
            (range, section.format.color, section.format.italics).hash(state);
        }
    }
}

/// A job's lines, as egui splits them. The last one keeps its line end, if it has one: the empty
/// line after it comes from there.
fn split(job: &LayoutJob) -> impl Iterator<Item = Line<'_>> {
    let (mut start, mut first) = (0, 0);
    std::iter::from_fn(move || {
        let text = &job.text;
        if start >= text.len() {
            return None;
        }
        let end = match text[start..].find('\n') {
            Some(at) if start + at + 1 < text.len() => start + at,
            _ => text.len(),
        };
        while job.sections.get(first).is_some_and(|s| s.byte_range.end.0 <= start) {
            first += 1;
        }
        let touching = job.sections[first..].iter().take_while(|s| s.byte_range.start.0 <= end).count();
        let line = Line { whole: job, range: start..end, sections: &job.sections[first..first + touching] };
        start = end + 1;
        Some(line)
    })
}
