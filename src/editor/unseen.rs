//! Characters nobody can see, which come with SQL copied from a web page, a chat or a document:
//! a space that isn't one, or nothing at all. A server takes them for part of a name, and its
//! error shows none of it (ISSUES-OTHERS.md, 18). They're taken out as they're pasted or typed,
//! so what's sent is still exactly what's on screen.

use egui::{Event, Id, ImeEvent, TextEdit, Ui};

use super::char_to_byte;
use super::sql::{self, Dialect, Kind};

/// What stands for `c` in SQL, if it can't be seen for what it is: a space, a new line, or "".
fn stands_for(c: char) -> Option<&'static str> {
    Some(match c {
        '\t' | '\n' | '\r' | '\u{b}' | '\u{c}' => return None,
        '\u{85}' | '\u{2028}' | '\u{2029}' => "\n",
        // A soft hyphen, those of no width, those that turn text round, and ASCII's own unseen
        // twins. Not the two that join letters, which some languages spell with.
        '\u{ad}'
        | '\u{200b}'
        | '\u{200e}'
        | '\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2060}'
        | '\u{2066}'..='\u{2069}'
        | '\u{feff}'
        | '\u{e0000}'..='\u{e007f}' => "",
        c if c.is_control() => "",
        c if !c.is_ascii() && c.is_whitespace() => " ",
        _ => return None,
    })
}

/// `added` as it's to go in after `before`, where that's not as it is: with what can't be seen
/// taken out, but for what's in quotes, where it may be meant.
pub fn plain(before: &str, added: &str, dialect: Dialect) -> Option<String> {
    added.chars().any(|c| stands_for(c).is_some()).then(|| {
        let all = [before, added].concat();
        let mut out = String::with_capacity(added.len());
        write_plain(&all, before.len(), dialect, &mut out);
        out
    })
}

/// Writes `sql` from `from` on, plain.
fn write_plain(sql: &str, from: usize, dialect: Dialect, out: &mut String) {
    // As it'll be read once they're gone, and as long as it is.
    let spaced: String = sql
        .chars()
        .flat_map(|c| {
            let unseen = stands_for(c).is_some();
            std::iter::repeat_n(if unseen { ' ' } else { c }, if unseen { c.len_utf8() } else { 1 })
        })
        .collect();
    // Of a statement that has SQL in its `$$`: a function's body.
    let (mut starts, mut has_body) = (true, false);
    for token in sql::script_tokens(&spaced, dialect) {
        let written = &spaced[token.range.clone()];
        let word = |words: &[&str]| words.iter().any(|w| w.eq_ignore_ascii_case(written));
        match token.kind {
            Kind::Space | Kind::Comment => {}
            Kind::Punct if written == ";" => (starts, has_body) = (true, false),
            _ => {
                has_body |= starts && word(&["CREATE", "DO"]);
                starts = false;
            }
        }
        let start = token.range.start.max(from);
        if start >= token.range.end {
            continue;
        }
        let text = &sql[start..token.range.end];
        match token.kind {
            Kind::Str if has_body && written.starts_with('$') => {
                let tag = written[1..].find('$').map_or(0, |end| end + 2);
                let body = token.range.start + tag;
                let (opens, inside) = sql[token.range.clone()].split_at(tag);
                out.push_str(opens.get(from.saturating_sub(token.range.start)..).unwrap_or_default());
                write_plain(inside, from.saturating_sub(body), dialect, out);
            }
            Kind::Str | Kind::Quoted => out.push_str(text),
            // It ends at a new line, which would leave the rest of it outside.
            Kind::Comment => write_each(text, " ", out),
            _ => write_each(text, "\n", out),
        }
    }
}

fn write_each(text: &str, new_line: &str, out: &mut String) {
    for c in text.chars() {
        match stands_for(c) {
            Some("\n") => out.push_str(new_line),
            Some(instead) => out.push_str(instead),
            None => out.push(c),
        }
    }
}

/// Before the text box `id`, which has `text`, takes what's pasted or typed: makes it [`plain`].
pub fn make_plain(ui: &Ui, id: Id, text: &str, dialect: Dialect) {
    if !ui.memory(|m| m.has_focus(id)) {
        return;
    }
    let unseen = |event: &Event| match event {
        Event::Paste(added) | Event::Text(added) | Event::Ime(ImeEvent::Commit(added)) => {
            added.chars().any(|c| stands_for(c).is_some())
        }
        _ => false,
    };
    if !ui.input(|input| input.events.iter().any(unseen)) {
        return;
    }
    let cursor = TextEdit::load_state(ui.ctx(), id).and_then(|state| state.cursor.char_range());
    let at = cursor
        .map_or(text.len(), |range| char_to_byte(text, range.primary.index.0.min(range.secondary.index.0)));
    let mut before = text[..at].to_owned();
    ui.input_mut(|input| {
        for event in &mut input.events {
            if let Event::Paste(added) | Event::Text(added) | Event::Ime(ImeEvent::Commit(added)) = event {
                if let Some(plain) = plain(&before, added, dialect) {
                    *added = plain;
                }
                before.push_str(added);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Dialect; 5] =
        [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse];

    fn pasted(sql: &str, d: Dialect) -> String {
        plain("", sql, d).unwrap_or_else(|| sql.to_owned())
    }

    #[test]
    fn what_can_t_be_seen_is_taken_out() {
        for d in ALL {
            // A web page's space, a full-width one from a Japanese keyboard, and one of no width.
            assert_eq!(pasted("select\u{a0}*\u{3000}from\u{202f}t", d), "select * from t", "{d:?}");
            assert_eq!(pasted("\u{feff}select \u{200b}na\u{200b}me from t", d), "select name from t");
            assert_eq!(pasted("select\u{8} 1\u{0}", d), "select 1");
            assert_eq!(pasted("select 1\u{2028}from t", d), "select 1\nfrom t");
            assert_eq!(pasted("sel\u{202e}ect\u{e0041} 1", d), "select 1");
        }
    }

    #[test]
    fn sql_with_none_of_it_is_left_as_it_is() {
        for sql in ["select 1\r\n\tfrom t", "select 'é', \"日本\" -- 👩‍👧", "نام‌ها", "\u{c}select 1"]
        {
            assert_eq!(plain("", sql, Dialect::Postgres), None, "{sql}");
        }
    }

    #[test]
    fn what_s_in_quotes_is_kept() {
        for d in ALL {
            let sql = "select 'a\u{a0}b\u{200b}',\u{a0}\"c\u{a0}d\"";
            assert_eq!(pasted(sql, d), "select 'a\u{a0}b\u{200b}', \"c\u{a0}d\"", "{d:?}");
        }
        assert_eq!(pasted("select\u{a0}`a\u{a0}b`", Dialect::Mysql), "select `a\u{a0}b`");
        // Typed into quotes that are open already, and past where they end.
        let within = |before: &str, added: &str| plain(before, added, Dialect::Postgres).unwrap();
        assert_eq!(within("where name = 'New", "\u{a0}York'\u{a0}and"), "\u{a0}York' and");
        assert_eq!(within("where name = 'x'", "\u{a0}and"), " and");
    }

    #[test]
    fn a_comment_stays_one() {
        // No comment to MySQL without a real space after its dashes.
        assert_eq!(pasted("--\u{a0}it's\nselect\u{a0}1", Dialect::Mysql), "-- it's\nselect 1");
        assert_eq!(pasted("-- a\u{2028}delete\nselect 1", Dialect::Postgres), "-- a delete\nselect 1");
    }

    #[test]
    fn a_function_s_body_is_sql_too() {
        let function =
            "create function f() returns text as $b$\nselect\u{a0}'x\u{a0}y'\u{200b}\n$b$ language\u{a0}sql";
        let plain_one = "create function f() returns text as $b$\nselect 'x\u{a0}y'\n$b$ language sql";
        for d in [Dialect::Postgres, Dialect::Duckdb, Dialect::Clickhouse] {
            assert_eq!(pasted(function, d), plain_one);
            // Elsewhere it's text like any other.
            assert_eq!(pasted("select $$a\u{a0}b$$,\u{a0}1", d), "select $$a\u{a0}b$$, 1");
        }
        // Wherever it's cut in two.
        for (at, _) in function.char_indices() {
            let (before, added) = function.split_at(at);
            let before = pasted(before, Dialect::Postgres);
            let added = plain(&before, added, Dialect::Postgres).unwrap_or_else(|| added.to_owned());
            assert_eq!(before + &added, plain_one, "at {at}");
        }
    }
}
