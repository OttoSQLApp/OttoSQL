//! As much of ClickHouse's SQL as the driver has to understand by itself, before it's sent: how
//! a statement starts, and whether totals come after its rows.

use crate::db::dialect::Dialect;
use crate::editor::sql::{self, Kind};

/// A word outside quotes and comments, and how many brackets it's in.
struct Word<'a> {
    text: &'a str,
    depth: usize,
}

/// `None` when it can't be told where a comment ends: servers have differed on whether one can
/// be inside another, and what's a comment to one could be run by the next.
fn words(sql: &str) -> Option<Vec<Word<'_>>> {
    let bytes = sql.as_bytes();
    let (mut at, mut depth, mut found) = (0, 0_usize, Vec::new());
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    while let Some(&byte) = bytes.get(at) {
        let rest = &sql.as_bytes()[at..];
        match byte {
            b'-' if rest.starts_with(b"--") => at += line(rest),
            b'#' if rest.starts_with(b"# ") || rest.starts_with(b"#!") => at += line(rest),
            b'/' if rest.starts_with(b"//") => at += line(rest),
            b'/' if rest.starts_with(b"/*") => {
                let inside = rest[2..].windows(2).position(|two| two == b"*/").unwrap_or(rest.len() - 2);
                if rest[2..2 + inside].windows(2).any(|two| two == b"/*") {
                    return None;
                }
                at = (at + inside + 4).min(bytes.len());
            }
            b'\'' | b'"' | b'`' => at += quoted(rest, byte),
            b'$' => at += heredoc(rest),
            b'(' => {
                depth += 1;
                at += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                at += 1;
            }
            _ if is_word(byte) => {
                let long = rest.iter().position(|b| !is_word(*b)).unwrap_or(rest.len());
                found.push(Word { text: &sql[at..at + long], depth });
                at += long;
            }
            _ => at += 1,
        }
    }
    Some(found)
}

/// To the end of the line.
fn line(rest: &[u8]) -> usize {
    rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len())
}

/// Past what's quoted. A quote in it is written twice, which reads as two next to each other, or
/// after a backslash.
fn quoted(rest: &[u8], quote: u8) -> usize {
    let mut at = 1;
    while let Some(byte) = rest.get(at) {
        match byte {
            b'\\' => at += 2,
            _ if *byte == quote => return at + 1,
            _ => at += 1,
        }
    }
    rest.len()
}

/// Past `$name$ … $name$`, which is text too; one byte when it isn't that.
fn heredoc(rest: &[u8]) -> usize {
    let name = rest[1..].iter().position(|b| !b.is_ascii_alphanumeric() && *b != b'_');
    let Some(name) = name.filter(|at| rest[1 + at] == b'$') else { return 1 };
    let mark = &rest[..name + 2];
    let inside = &rest[mark.len()..];
    let end = inside.windows(mark.len()).position(|part| part == mark);
    end.map_or(1, |end| end + 2 * mark.len())
}

/// Whether `sql` is one of the statements the reading side sends. Under `readonly=1` the server
/// refuses what would change data, but it still made a backup and stopped someone's query (tried
/// 29 Dec 2026), so neither is ever asked of it from there.
pub(super) fn reads(sql: &str) -> bool {
    const READS: [&str; 6] = ["SELECT", "WITH", "SHOW", "DESCRIBE", "DESC", "EXISTS"];
    let is = |word: &Word, any: &[&str]| any.iter().any(|a| a.eq_ignore_ascii_case(word.text));
    // The first of anything but brackets, too: `1 SELECT` isn't one.
    match words(sql).as_deref() {
        // 26.12 runs what it explains when it's told to ANALYZE it, which is only ever a SELECT
        // for now.
        Some([first, rest @ ..]) if is(first, &["EXPLAIN"]) => {
            let what = rest.iter().position(|word| is(word, &["SELECT", "WITH"]));
            what.is_some_and(|at| !rest[..at].iter().any(|word| is(word, &["KILL", "BACKUP", "RESTORE"])))
        }
        Some([first, ..]) => is(first, &READS),
        Some([]) | None => false,
    }
}

/// A setting's name and what it's set to.
pub(super) type Setting = (String, String);

/// A query without the `SETTINGS` at its end, and those, to be sent beside it: in it the server
/// refuses any from the reading side, and without them it could give other rows, `final = 1` for
/// one. `None` when it has none, or any that isn't plainly only that query's: one of several joined
/// by UNION may keep its own to itself. Never `readonly`, nor a profile, which could hold one.
pub(super) fn own_settings(sql: &str) -> Option<(String, Vec<Setting>)> {
    words(sql)?;
    let tokens: Vec<_> = sql::tokens(sql, Dialect::Clickhouse)
        .into_iter()
        .filter(|token| !matches!(token.kind, Kind::Space | Kind::Comment))
        .collect();
    let text = |at: usize| tokens.get(at).map_or("", |token| &sql[token.range.clone()]);
    let is = |at: usize, words: &[&str]| words.iter().any(|word| word.eq_ignore_ascii_case(text(at)));
    let (mut depth, mut from) = (0_usize, None);
    for at in 0..tokens.len() {
        match text(at) {
            "(" => depth += 1,
            ")" => depth = depth.checked_sub(1)?,
            _ if depth > 0 => {}
            _ if is(at, &["UNION", "INTERSECT"]) => return None,
            // `* EXCEPT (a, b)` leaves columns out, and joins no queries.
            _ if is(at, &["EXCEPT"]) => {
                let next = (at + 1..).find(|next| text(*next) != "(")?;
                if is(next, &["SELECT", "WITH", "FROM", "ALL", "DISTINCT"]) {
                    return None;
                }
            }
            _ if is(at, &["SETTINGS"]) => from = Some(at),
            _ => {}
        }
    }
    let from = from?;
    let (mut at, mut found) = (from + 1, Vec::new());
    loop {
        let name = text(at);
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
        if name.is_empty()
            || !name.chars().all(plain)
            || is(at, &["readonly", "profile"])
            || text(at + 1) != "="
        {
            return None;
        }
        at += 2;
        let minus = if text(at) == "-" { "-" } else { "" };
        at += minus.len();
        let value = text(at);
        let value = match tokens.get(at)?.kind {
            Kind::Number => format!("{minus}{value}"),
            _ if !minus.is_empty() => return None,
            Kind::Str if !value.contains('\\') => {
                value.strip_prefix('\'')?.strip_suffix('\'')?.replace("''", "'")
            }
            _ if is(at, &["true"]) => "1".to_owned(),
            _ if is(at, &["false"]) => "0".to_owned(),
            _ => return None,
        };
        found.push((name.to_owned(), value));
        at += 1;
        if text(at) != "," {
            break;
        }
        at += 1;
    }
    let last = |at: usize| text(at).is_empty() || (text(at) == ";" && text(at + 1).is_empty());
    let ends = last(at) || (is(at, &["FORMAT"]) && last(at + 2));
    let after = tokens.get(at).map_or(sql.len(), |token| token.range.start);
    ends.then(|| (format!("{}{}", &sql[..tokens[from].range.start], &sql[after..]), found))
}

/// Where `name` first is in `sql` as a name: not in a string or a comment, nor inside another.
pub(super) fn place_of(sql: &str, name: &str) -> Option<usize> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    sql::tokens(sql, Dialect::Clickhouse)
        .into_iter()
        .filter(|token| !matches!(token.kind, Kind::Space | Kind::Comment | Kind::Str))
        .map(|token| token.range.start)
        // One in quotes starts with those.
        .flat_map(|at| [at, at + 1])
        .find(|at| {
            let after = sql.get(*at..).and_then(|rest| rest.strip_prefix(name));
            after.is_some_and(|after| !after.starts_with(word))
        })
}

/// Whether the statement asks for totals of the rows it gives itself, not inside it.
pub(super) fn has_totals(sql: &str) -> bool {
    let all: Vec<_> = words(sql).unwrap_or_default().into_iter().filter(|w| w.depth == 0).collect();
    all.windows(2)
        .any(|two| two[0].text.eq_ignore_ascii_case("WITH") && two[1].text.eq_ignore_ascii_case("TOTALS"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_reads_is_told_from_what_doesn_t() {
        for sql in [
            "SELECT 1",
            "  select 1",
            "((SELECT 1))",
            "-- BACKUP\nSELECT 1",
            "/* KILL QUERY */ WITH 1 AS x SELECT x",
            "#! a note\nEXPLAIN SELECT 1",
            "// it's a note\nSELECT 1",
            "EXPLAIN ANALYZE actions = 1 WITH 1 AS x SELECT x",
            "EXPLAIN PLAN SELECT backup FROM t",
            "SHOW TABLES",
            "DESC t",
            "DESCRIBE TABLE t",
            "EXISTS t",
        ] {
            assert!(reads(sql), "{sql}");
        }
        for sql in [
            "",
            "-- SELECT",
            "BACKUP TABLE t TO File('x')",
            "/* SELECT */ KILL QUERY WHERE 1",
            "-- SELECT\nKILL QUERY WHERE 1",
            "//SELECT\nBACKUP TABLE t TO File('x')",
            "// SELECT\nKILL QUERY WHERE 1",
            "// it's\nKILL QUERY WHERE 'x' = 'x'",
            "EXPLAIN KILL QUERY WHERE 1",
            "EXPLAIN ANALYZE BACKUP TABLE t TO File('x') SETTINGS id = (SELECT 1)",
            "'SELECT' BACKUP TABLE t TO File('x')",
            "\"SELECT\" BACKUP TABLE t TO File('x')",
            "INSERT INTO t SELECT 1",
            "SYSTEM RELOAD CONFIG",
            "SET readonly = 0",
            "USE other",
            "SELECTED",
            "SELECT_1",
            "éSELECT 1",
            // A comment to one server, and two of them to another.
            "/* /* */ SELECT 1 */ BACKUP TABLE t TO File('x')",
        ] {
            assert!(!reads(sql), "{sql}");
        }
    }

    #[test]
    fn a_query_s_own_settings_are_told_from_it() {
        for (sql, without, settings) in [
            ("SELECT 1 SETTINGS max_threads = 2", "SELECT 1 ", "max_threads=2"),
            ("SELECT 1 settings final=1 , log_comment = 'it''s' ;", "SELECT 1 ;", "final=1 log_comment=it's"),
            ("SELECT * EXCEPT (a) FROM t SETTINGS final = true", "SELECT * EXCEPT (a) FROM t ", "final=1"),
            ("SELECT * EXCEPT a FROM t SETTINGS a = false -- so", "SELECT * EXCEPT a FROM t ", "a=0"),
            ("SELECT 1 SETTINGS a = -1.5, b = 'x' FORMAT JSON", "SELECT 1 FORMAT JSON", "a=-1.5 b=x"),
            (
                "SELECT 1 FROM (SELECT 2 UNION ALL SELECT 3 SETTINGS a = 1) SETTINGS b = 2",
                "SELECT 1 FROM (SELECT 2 UNION ALL SELECT 3 SETTINGS a = 1) ",
                "b=2",
            ),
        ] {
            let (left, found) = own_settings(sql).unwrap_or_else(|| panic!("{sql}"));
            let found: Vec<String> = found.iter().map(|(name, value)| format!("{name}={value}")).collect();
            assert_eq!((left.as_str(), found.join(" ").as_str()), (without, settings), "{sql}");
        }
        for sql in [
            "SELECT 1",
            "SELECT settings FROM system.query_log ORDER BY settings",
            "SELECT settings, a = 1 FROM t",
            "SELECT 'x SETTINGS a = 1'",
            "SELECT 1 -- SETTINGS a = 1",
            "SELECT * FROM (SELECT 1 SETTINGS a = 1)",
            // Whether it only reads is the app's to say, whichever way it's put.
            "SELECT 1 SETTINGS readonly = 0",
            "SELECT 1 SETTINGS a = 1, readonly = 0",
            "SELECT 1 SETTINGS READONLY = 0",
            "SELECT 1 SETTINGS `readonly` = 0",
            "SELECT 1 SETTINGS profile = 'default'",
            "SELECT 1 SETTINGS a = 1, Profile = 'default'",
            // Which of the two it's for can't be told.
            "SELECT 1 UNION ALL SELECT 2 SETTINGS a = 1",
            "SELECT 1 EXCEPT (SELECT 2) SETTINGS a = 1",
            "(SELECT 1) INTERSECT SELECT 2 SETTINGS a = 1",
            // What isn't a plain name and value, or isn't all there is.
            "SELECT 1 SETTINGS a = DEFAULT",
            "SELECT 1 SETTINGS a = 'x\\'y'",
            "SELECT 1 SETTINGS a = {b:UInt8}",
            "SELECT 1 SETTINGS a = (1, 2)",
            "SELECT 1 SETTINGS a = - 'x'",
            "SELECT 1 SETTINGS a = 1,",
            "SELECT 1 SETTINGS a = 1 b = 2",
            "SELECT 1 SETTINGS a = 1; DROP TABLE t",
            "SELECT 1 SETTINGS a",
            "SELECT 1 SETTINGS",
            "SELECT 1) SETTINGS a = 1",
            "/* /* */ SELECT 1 SETTINGS a = 1",
            "SETTINGS",
            "",
        ] {
            assert_eq!(own_settings(sql), None, "{sql}");
        }
    }

    #[test]
    fn only_the_statement_s_own_totals_count() {
        for sql in
            ["SELECT a FROM t GROUP BY a WITH TOTALS", "SELECT a FROM t GROUP BY a with\n totals ORDER BY a"]
        {
            assert!(has_totals(sql), "{sql}");
        }
        for sql in [
            "SELECT 'WITH TOTALS'",
            "SELECT `WITH TOTALS` FROM t",
            "SELECT a -- WITH TOTALS",
            "SELECT a /* WITH TOTALS */",
            "SELECT * FROM (SELECT a FROM t GROUP BY a WITH TOTALS)",
            "SELECT $x$ WITH TOTALS $x$",
            "SELECT 'it\\'s WITH TOTALS'",
            "SELECT 'it''s WITH TOTALS'",
        ] {
            assert!(!has_totals(sql), "{sql}");
        }
        for odd in ["'", "'\\", "$", "$$", "$a", "/*", "/*/", "`", "--", "#", "(", ")", "é$é"] {
            has_totals(odd);
            reads(odd);
        }
    }
}
