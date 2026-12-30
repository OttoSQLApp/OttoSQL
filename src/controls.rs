//! Control characters in a value, drawn by name: the GS between a barcode's fields, the CR a
//! Windows file left at a line's end. They looked like a space, or like nothing (until 27 Dec
//! 2026; ISSUES-OTHERS.md, 27). Only what's drawn: copying, editing and exports have the
//! characters themselves.

use egui::Color32;
use egui::text::{LayoutJob, TextFormat};

const NAMES: [&str; 32] = [
    "NUL", "SOH", "STX", "ETX", "EOT", "ENQ", "ACK", "BEL", "BS", "TAB", "LF", "VT", "FF", "CR", "SO", "SI",
    "DLE", "DC1", "DC2", "DC3", "DC4", "NAK", "SYN", "ETB", "CAN", "EM", "SUB", "ESC", "FS", "GS", "RS",
    "US",
];

/// The first control character in `text` to draw by name: where it is, and its name. Not a tab
/// or a line's end, which text is full of.
fn first(text: &str) -> Option<(usize, String)> {
    text.char_indices().find_map(|(at, c)| {
        let name = match c {
            '\t' | '\n' => return None,
            '\r' if text[at + 1..].starts_with('\n') => return None,
            '\u{7f}' => "<DEL>".to_owned(),
            c if c.is_ascii_control() => format!("<{}>", NAMES[c as usize]),
            c if c.is_control() => format!("<U+{:04X}>", u32::from(c)),
            _ => return None,
        };
        Some((at, name))
    })
}

/// `text` to lay out in `format`, with its control characters' names in `quiet`, so they're not
/// taken for text of its own.
pub fn job(text: &str, format: TextFormat, quiet: Color32) -> LayoutJob {
    let mut rest = text;
    let mut job = LayoutJob::default();
    while let Some((at, name)) = first(rest) {
        let (before, after) = rest.split_at(at);
        if !before.is_empty() {
            job.append(before, 0.0, format.clone());
        }
        job.append(&name, 0.0, TextFormat { color: quiet, ..format.clone() });
        rest = after.get(after.chars().next().map_or(0, char::len_utf8)..).unwrap_or_default();
    }
    if job.sections.is_empty() {
        return LayoutJob::single_section(rest.to_owned(), format);
    }
    if !rest.is_empty() {
        job.append(rest, 0.0, format);
    }
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_named_apart_from_the_text() {
        let quiet = Color32::RED;
        let drawn = |text: &str| {
            let job = job(text, TextFormat::default(), quiet);
            let piece = |s: &egui::text::LayoutSection| {
                let range = s.byte_range.start.0..s.byte_range.end.0;
                (job.text[range].to_owned(), s.format.color == quiet)
            };
            job.sections.iter().map(piece).collect::<Vec<_>>()
        };
        let own = |text: &str| (text.to_owned(), false);
        let named = |text: &str| (text.to_owned(), true);
        assert_eq!(drawn("0104\u{1d}2110"), [own("0104"), named("<GS>"), own("2110")]);
        assert_eq!(drawn("\0a\u{7f}\u{85}"), [named("<NUL>"), own("a"), named("<DEL><U+0085>")]);
        assert_eq!(drawn("a\r"), [own("a"), named("<CR>")]);
        // Its own angle brackets are its own, and so are its lines and tabs.
        assert_eq!(drawn("<GS>"), [own("<GS>")]);
        assert_eq!(drawn("a\tb\r\nc\n"), [own("a\tb\r\nc\n")]);
        assert_eq!(drawn(""), [own("")]);
    }
}
