//! The values a column can only have, where the database says: an enum's, and those a check lists
//! (`status in ('new', 'paid')`). They come from the table's definition, never from its rows.

use std::ops::Range;

use super::scope::{innermost_open, is, is_any, text_of, unquote};
use super::sql::{self, Dialect, Kind, Token};

/// The values a type lists: MySQL's `enum('a','b')` and `set(…)`, DuckDB's ENUM and ClickHouse's
/// Enum8 and Enum16. PostgreSQL's types only have a name.
pub fn of_type(type_name: &str, dialect: Dialect) -> Vec<String> {
    let tokens = sql::tokens(type_name, dialect);
    let mut words = tokens.iter().filter(|t| t.kind != Kind::Space).skip_while(|t| {
        // What only says that there can be NULLs, or how it's kept.
        ["nullable", "lowcardinality", "("].iter().any(|w| type_name[t.range.clone()].eq_ignore_ascii_case(w))
    });
    let listed = ["enum", "enum8", "enum16", "set"];
    let named = words.next().map(|t| &type_name[t.range.clone()]).unwrap_or_default();
    if !listed.iter().any(|l| l.eq_ignore_ascii_case(named)) {
        return Vec::new();
    }
    words.filter(|t| t.kind == Kind::Str).map(|t| said(&type_name[t.range.clone()], dialect)).collect()
}

/// The column a check is about and the texts it can only be, where that's all it says:
/// `status in ('a', 'b')`, `status = 'a' or status = 'b'`, and as each database writes them.
/// Nothing for one that says anything else, as its list wouldn't be all there is to it.
pub fn of_check(expression: &str, dialect: Dialect) -> Option<(String, Vec<String>)> {
    let tokens = sql::tokens(expression, dialect);
    let words: Vec<&Token> =
        tokens.iter().filter(|t| !matches!(t.kind, Kind::Space | Kind::Comment)).collect();
    let (mut column, mut values) = (None::<String>, Vec::new());
    let mut i = 0;
    while let Some(word) = words.get(i) {
        let text = &expression[word.range.clone()];
        i += 1;
        match word.kind {
            Kind::Str => {
                let value = said(text, dialect);
                if !values.contains(&value) {
                    values.push(value);
                }
            }
            // `'a'::text`, `(status)::character varying(20)`, `::text[]`: what it's read as.
            Kind::Punct if text == ":" && is(expression, words.get(i), ":") => {
                i += 1;
                while words
                    .get(i)
                    .is_some_and(|t| matches!(t.kind, Kind::Word | Kind::Keyword | Kind::Quoted))
                    && !is_any(expression, words.get(i), &["OR", "IN"])
                    || is_any(expression, words.get(i), &[".", "["])
                    || is(expression, words.get(i), "]") && is(expression, words.get(i - 1), "[")
                {
                    i += 1;
                }
                if is(expression, words.get(i), "(")
                    && words.get(i + 1).is_some_and(|t| t.kind == Kind::Number)
                    && is(expression, words.get(i + 2), ")")
                {
                    i += 3;
                }
            }
            Kind::Punct if ["(", ")", "[", "]", ",", "="].contains(&text) => {}
            _ if ["IN", "ANY", "ARRAY", "OR", "CHECK"].iter().any(|w| text.eq_ignore_ascii_case(w)) => {}
            // `status is null or …`: NULL isn't one of its values, but the rest are all there are.
            _ if text.eq_ignore_ascii_case("IS") && is(expression, words.get(i), "NULL") => i += 1,
            // MySQL's `_utf8mb4'new'`.
            Kind::Word if text.starts_with('_') && words.get(i).is_some_and(|t| t.kind == Kind::Str) => {}
            Kind::Word | Kind::Quoted | Kind::Keyword => {
                let name = unquote(text);
                if text.eq_ignore_ascii_case("NOT") || column.as_ref().is_some_and(|c| *c != name) {
                    return None;
                }
                column = Some(name);
            }
            _ => return None,
        }
    }
    column.filter(|_| !values.is_empty()).map(|column| (column, values))
}

/// What a string literal says, without its quotes.
fn said(literal: &str, dialect: Dialect) -> String {
    let inside = literal.trim_start_matches(['E', 'e', 'N', 'n']);
    let inside = inside.strip_prefix('\'').unwrap_or(inside);
    let inside = inside.strip_suffix('\'').unwrap_or(inside).replace("''", "'");
    if !dialect.backslash_escapes() {
        return inside;
    }
    let mut out = String::with_capacity(inside.len());
    let mut letters = inside.chars();
    while let Some(c) = letters.next() {
        out.push(match (c, if c == '\\' { letters.next() } else { None }) {
            (_, Some('n')) => '\n',
            (_, Some('r')) => '\r',
            (_, Some('t')) => '\t',
            (_, Some('0')) => '\0',
            (_, Some(other)) => other,
            (c, None) => c,
        });
    }
    out
}

/// A column that what's next is compared with, or is given to.
#[derive(Debug, PartialEq, Eq)]
pub struct Compared {
    /// The name in front of it: `o` in `o.status`.
    pub of: Option<String>,
    pub column: String,
}

/// The column that a value after `before` goes with: `status = `, `o.status <> `, `status in (`,
/// `status not in ('new', `.
pub fn compared(text: &str, before: &[&Token]) -> Option<Compared> {
    let last = before.len().checked_sub(1)?;
    let joined = |i: usize| i > 0 && before[i - 1].range.end == before[i].range.start;
    let at = |i: usize| text_of(text, before.get(i));
    let end = if at(last) == "=" {
        match last.checked_sub(1).filter(|_| joined(last)).map(at) {
            Some("=" | "!") => last - 1,
            // `<=`, `:=`, `->=`: something else is asked.
            Some(sign) if sign.chars().all(|c| c.is_ascii_punctuation() && !"\"`])".contains(c)) => {
                return None;
            }
            _ => last,
        }
    } else if at(last) == ">" && joined(last) && at(last - 1) == "<" {
        last - 1
    } else if ["(", ","].contains(&at(last)) {
        let open = innermost_open(text, before)?;
        let listed = |t: &&&Token| matches!(t.kind, Kind::Str | Kind::Number) || is(text, Some(*t), ",");
        let only_values = before[open + 1..].iter().all(|t| listed(&t));
        let on = open.checked_sub(1).filter(|i| only_values && is(text, before.get(*i), "IN"))?;
        if on > 0 && is(text, before.get(on - 1), "NOT") { on - 1 } else { on }
    } else {
        return None;
    };
    let name = |i: usize| {
        let named = before.get(i).filter(|t| matches!(t.kind, Kind::Word | Kind::Quoted | Kind::Keyword));
        named.map(|t| unquote(&text[t.range.clone()]))
    };
    let column = name(end.checked_sub(1)?)?;
    let of = end.checked_sub(3).filter(|i| at(i + 1) == ".").and_then(name);
    Some(Compared { of, column })
}

/// What a choice made inside the string at `token` replaces, and what's typed of it: its quotes
/// too. `None` where it can't be told what's in the string: one that isn't closed goes on to the
/// next quote there is, whosever that is.
pub fn string_at(
    text: &str,
    token: &Token,
    cursor: usize,
    values: &[String],
) -> Option<(Range<usize>, String)> {
    let start = token.range.start;
    if !text[start..].starts_with('\'') || cursor <= start {
        return None;
    }
    let typed = text[start + 1..cursor].to_owned();
    if typed.contains(['\'', '\n', '\\']) {
        return None;
    }
    // The quotes left on the line: an odd one is this string's.
    let line = &text[cursor..cursor + text[cursor..].find('\n').unwrap_or(text.len() - cursor)];
    if line.matches('\'').count() % 2 == 1 {
        let rest = &line[..line.find('\'')?];
        let whole = format!("{typed}{rest}").to_lowercase();
        let is_one = rest.is_empty() || values.iter().any(|v| v.to_lowercase().starts_with(&whole));
        return is_one.then(|| (start..cursor + rest.len() + 1, typed));
    }
    let word = line.chars().take_while(|c| c.is_alphanumeric() || *c == '_');
    Some((start..cursor + word.map(char::len_utf8).sum::<usize>(), typed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_type_s_values() {
        let my = Dialect::Mysql;
        assert_eq!(of_type("enum('new','it''s','a,b')", my), ["new", "it's", "a,b"]);
        assert_eq!(of_type("set('x','y')", my), ["x", "y"]);
        assert_eq!(of_type("ENUM('happy', 'sad')", Dialect::Duckdb), ["happy", "sad"]);
        let ch = Dialect::Clickhouse;
        assert_eq!(of_type(r"Enum8('new' = 1, 'it\'s' = 2)", ch), ["new", "it's"]);
        assert_eq!(of_type("LowCardinality(Nullable(Enum16('x' = -1)))", ch), ["x"]);
        // A list of them isn't one of them, and these list none.
        assert!(of_type("Array(Enum8('new' = 1))", ch).is_empty());
        for other in ["varchar(20)", "mood", "", "DateTime('UTC')"] {
            assert!(of_type(other, ch).is_empty(), "{other}");
        }
    }

    #[test]
    fn a_check_that_lists_values_as_each_database_writes_it() {
        let two = |c: &str| Some((c.to_owned(), vec!["new".to_owned(), "paid".to_owned()]));
        for (check, dialect) in [
            ("status in ('new', 'paid')", Dialect::Sqlite),
            ("\"status\" IN ('new', 'paid')", Dialect::Sqlite),
            ("CHECK ((status = ANY (ARRAY['new'::text, 'paid'::text])))", Dialect::Postgres),
            (
                "((status)::text = ANY ((ARRAY['new'::character varying, 'paid'::character varying])::text[]))",
                Dialect::Postgres,
            ),
            ("(((status)::text = 'new'::text) OR ((status)::text = 'paid'::text))", Dialect::Postgres),
            ("status = ANY (ARRAY['new'::public.\"State\", 'paid'::public.\"State\"])", Dialect::Postgres),
            ("(status = ('new'::character varying(20))::text) OR (status = 'paid')", Dialect::Postgres),
            ("(`status` in (_utf8mb4'new',_latin1'paid'))", Dialect::Mysql),
            ("`status` = 'new' or `status` = 'paid'", Dialect::Mysql),
            ("(status IN ('new', 'paid'))", Dialect::Duckdb),
            ("status IN ('new', 'paid')", Dialect::Clickhouse),
            ("status is null or status in ('new', 'paid')", Dialect::Sqlite),
        ] {
            assert_eq!(of_check(check, dialect), two("status"), "{check}");
        }
        let odd = of_check(r"`v` = _latin1'it\'s'", Dialect::Mysql);
        assert_eq!(odd, Some(("v".to_owned(), vec!["it's".to_owned()])));
    }

    #[test]
    fn a_check_that_says_more_lists_nothing() {
        for check in [
            "status not in ('new')",
            "status <> 'new'",
            "status > 'a'",
            "lower(status) in ('new')",
            "status in ('new') and total > 0",
            "status = 'new' or kind = 'x'",
            "status = 'new' or total = 5 * 2",
            "status is not null",
            "status || 'x' = 'newx'",
            "status like 'n%'",
            "total in (1, 2)",
            "length(status) = 3",
            "",
        ] {
            for dialect in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite] {
                assert_eq!(of_check(check, dialect), None, "{check}");
            }
        }
    }

    #[test]
    fn the_column_a_value_goes_with() {
        let find = |sql: &str| {
            let tokens = sql::tokens(sql, Dialect::Postgres);
            let words: Vec<&Token> = tokens.iter().filter(|t| t.kind != Kind::Space).collect();
            compared(sql, &words).map(|c| format!("{}{}", c.of.map_or(String::new(), |o| o + "."), c.column))
        };
        for sql in [
            "where status =",
            "where status = ",
            "where status !=",
            "where status <> ",
            "where status == ",
            "where status in (",
            "where status not in (",
            "where status in ('new', ",
            "set total = 5, status = ",
            "where (status = ",
        ] {
            assert_eq!(find(sql).as_deref(), Some("status"), "{sql}");
        }
        assert_eq!(find("where o.status = ").as_deref(), Some("o.status"));
        assert_eq!(find("where shop.\"Order\".\"Status\" in (").as_deref(), Some("Order.Status"));
        for sql in [
            "where status >= ",
            "where status <= ",
            "where status > ",
            "where status ",
            "where lower(status) = ",
            "f(status := ",
            "f(status => ",
            "values (",
            "values ('a', ",
            "where status in (select ",
            "where (a, status) in ((",
            "= ",
            "(",
            "",
        ] {
            assert_eq!(find(sql), None, "{sql}");
        }
    }

    #[test]
    fn what_a_choice_in_a_string_replaces() {
        let values = ["paid".to_owned(), "in progress".to_owned()];
        let at = |marked: &str| {
            let cursor = marked.find('|').unwrap();
            let text = marked.replacen('|', "", 1);
            let tokens = sql::tokens(&text, Dialect::Postgres);
            let token = tokens.iter().find(|t| t.kind == Kind::Str && t.range.end >= cursor)?;
            let (range, typed) = string_at(&text, token, cursor, &values)?;
            Some((text[range].to_owned(), typed))
        };
        let some = |range: &str, typed: &str| Some((range.to_owned(), typed.to_owned()));
        assert_eq!(at("status = '|"), some("'", ""));
        assert_eq!(at("status = '|'"), some("''", ""));
        assert_eq!(at("status = 'pa|"), some("'pa", "pa"));
        assert_eq!(at("status = 'pa|'"), some("'pa'", "pa"));
        assert_eq!(at("status = 'p|aid'"), some("'paid'", "p"));
        assert_eq!(at("status = 'in pro|gress'"), some("'in progress'", "in pro"));
        // Not closed: what's after it isn't in it, though another string's quote is.
        assert_eq!(at("status = 'pa| and kind = 'x'"), some("'pa", "pa"));
        assert_eq!(at("status = 'pa|\nand kind = 'x'"), some("'pa", "pa"));
        assert_eq!(at("(status = 'pa|)"), some("'pa", "pa"));
        // A quote in a comment isn't this one's, and nothing's lost to find out.
        assert_eq!(at("status = 'pa| -- it's paid"), None);
        assert_eq!(at("status = 'pa\n|x'"), None);
    }
}
