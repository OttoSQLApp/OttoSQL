//! The WHERE and ORDER BY a person can read and edit on a table tab (WS-4):
//! checking that what's typed is one clause, and reading it back.
//!
//! The text goes to the server as written, and the server's the judge of what
//! it means. All that's checked here is what would change the shape of the
//! query around it: a second statement, or a comment hiding the LIMIT.

use std::ops::Range;

use crate::editor::sql::{self, Dialect, Kind};

/// What a table tab's rows are narrowed to and put in order by, as SQL.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowsView {
    pub filter: String,
    pub order: String,
}

impl RowsView {
    /// Nothing written by anyone: the rows are read by SQL built here alone.
    pub fn is_plain(&self) -> bool {
        self.filter.is_empty() && self.order.is_empty()
    }
}

/// What's written in a clause's field, without the `keyword` in front that it goes without
/// there, `WHERE` or `ORDER BY`, and without a `;` at its end: a whole clause can be pasted.
pub(crate) fn bare<'a>(text: &'a str, keyword: &str) -> &'a str {
    let text = text.trim().trim_end_matches(';').trim_end();
    let mut rest = text;
    for word in keyword.split(' ') {
        let Some(after) = rest.get(..word.len()).filter(|s| s.eq_ignore_ascii_case(word)) else {
            return text;
        };
        rest = &rest[after.len()..];
        // Only the start of a name: `whereabouts`.
        if rest.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '$')) {
            return text;
        }
        rest = rest.trim_start();
    }
    rest
}

/// Why this text can't go in a clause, when it can't.
///
/// It's read twice, here and as the editor reads its database's SQL, and neither may find what
/// ends the clause or hides what's after it.
pub fn problem(text: &str, d: Dialect) -> Option<&'static str> {
    simple_problem(text).or_else(|| {
        let ends = |t: &sql::Token| match t.kind {
            Kind::Comment => Some(COMMENT),
            Kind::Punct if &text[t.range.clone()] == ";" => Some(ONE),
            _ => None,
        };
        sql::tokens(text, d).iter().find_map(ends)
    })
}

const ONE: &str = "This holds one condition or sort, so it can't contain \";\".";
const COMMENT: &str = "This can't contain a comment.";

/// The same for every database.
fn simple_problem(text: &str) -> Option<&'static str> {
    let mut depth = 0i32;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' | '`' => {
                if !chars.any(|d| d == c) {
                    return Some(match c {
                        '\'' => "A quoted value isn't closed.",
                        _ => "A quoted name isn't closed.",
                    });
                }
            }
            ';' => return Some(ONE),
            '-' if chars.peek() == Some(&'-') => return Some(COMMENT),
            '#' => return Some(COMMENT),
            '/' if chars.peek() == Some(&'*') => return Some(COMMENT),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return Some("There's a \")\" without a \"(\".");
                }
            }
            _ => {}
        }
    }
    (depth > 0).then_some("There's a \"(\" without a \")\".")
}

/// A piece of a clause.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Token {
    Word(String),
    /// A name in quotes.
    Name(String),
    Number(String),
    /// A number made MySQL's `FLOAT`: the 19.99 of `CAST(19.99 AS FLOAT)`.
    Single(String),
    /// Text made MySQL's JSON: the `{}` of `CAST('{}' AS JSON)`.
    Json(String),
    /// A name of a column whose JSON is made something else to be looked through or compared, as
    /// [`Dialect::json_text`] and [`Dialect::beside_json`] have it.
    Made(String, Made),
    /// Bytes, as written: MySQL's `0x05`, SQLite's `X'05'`.
    Bytes(String),
    Text(String),
    Symbol(&'static str),
}

/// What a column's JSON is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Made {
    /// PostgreSQL's `data::text`, MySQL's `CAST(data AS CHAR)`.
    Text,
    /// `data::jsonb`, `CAST(CAST(data AS CHAR) AS JSON)`.
    Json,
}

/// Splits a simple clause into its pieces; `None` for anything else, such as
/// brackets or arithmetic.
pub(crate) fn tokens(text: &str, d: Dialect) -> Option<Vec<Token>> {
    Some(placed_tokens(text, d)?.into_iter().map(|(token, _)| token).collect())
}

/// The same, each with where in the text it is.
pub(crate) fn placed_tokens(text: &str, d: Dialect) -> Option<Vec<(Token, Range<usize>)>> {
    let mut out = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let (token, after) = token(rest, d)?;
        out.push((token, text.len() - rest.len()..text.len() - after.len()));
        rest = after.trim_start();
    }
    Some(out)
}

/// The piece that `rest` starts with, and what's after it.
fn token(rest: &str, d: Dialect) -> Option<(Token, &str)> {
    const SYMBOLS: [&str; 8] = ["<>", "!=", ">=", "<=", "=", ">", "<", ","];
    let c = rest.chars().next()?;
    Some(if c == '\'' {
        let (value, after) = quoted_text(rest, d)?;
        (Token::Text(value), after)
    } else if (c == '"' || c == '`') && d.names_escape() {
        let (name, after) = quoted_text(rest, d)?;
        (Token::Name(name), after)
    } else if c == '"' || c == '`' {
        let after = &rest[1..];
        let end = after.find(c)?;
        made(Token::Name(after[..end].to_owned()), &after[end + 1..], d)
    } else if let Some(bytes) = bytes(rest, d) {
        (Token::Bytes(bytes.to_owned()), &rest[bytes.len()..])
    } else if let Some(number) = number(rest) {
        (Token::Number(number.to_owned()), &rest[number.len()..])
    } else if let Some(cast) = cast(rest, d, true) {
        cast
    } else if c.is_alphabetic() || c == '_' {
        let len = rest.find(|n: char| !(n.is_alphanumeric() || n == '_' || n == '$')).unwrap_or(rest.len());
        made(Token::Word(rest[..len].to_owned()), &rest[len..], d)
    } else {
        let symbol = SYMBOLS.iter().find(|s| rest.starts_with(**s))?;
        (Token::Symbol(symbol), &rest[symbol.len()..])
    })
}

/// The number that `rest` starts with: `-4.5`, `1.5e-7`.
fn number(rest: &str) -> Option<&str> {
    let digits = |text: &str| text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let sign = usize::from(rest.starts_with('-'));
    if digits(&rest[sign..]) == 0 {
        return None;
    }
    let after = &rest[sign..];
    let len = sign + after.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(after.len());
    let exponent = rest[len..].strip_prefix(['e', 'E']).map_or(0, |power| {
        let sign = usize::from(power.starts_with(['+', '-']));
        let digits = digits(&power[sign..]);
        if digits > 0 { 1 + sign + digits } else { 0 }
    });
    Some(&rest[..len + exponent])
}

/// A name, and what's after it, with the type PostgreSQL has it made: `data::text`.
fn made(name: Token, rest: &str, d: Dialect) -> (Token, &str) {
    let how = [("::text", Made::Text), ("::jsonb", Made::Json)].into_iter().find_map(|(cast, how)| {
        let start = rest.get(..cast.len()).filter(|start| start.eq_ignore_ascii_case(cast))?;
        let after = &rest[start.len()..];
        // `::text[]` and `::text_of_mine` are others.
        let ends = !after.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '[' | '('));
        ends.then_some((how, after))
    });
    match (d, how, name) {
        (Dialect::Postgres, Some((how, after)), Token::Word(name) | Token::Name(name)) => {
            (Token::Made(name, how), after)
        }
        (_, _, name) => (name, rest),
    }
}

/// The CAST that `rest` starts with, of those written on MySQL alone, and what's after it: a
/// number made a `FLOAT`, which is a double elsewhere ([`Dialect::beside_single`]), and a JSON
/// column or a value made the other's kind ([`Dialect::beside_json`]). One can hold `another`.
///
/// And of ClickHouse's, which are `toString(data)`, `CAST('{}' AS JSON)` and the `FLOAT`.
fn cast(rest: &str, d: Dialect, another: bool) -> Option<(Token, &str)> {
    match d {
        Dialect::Mysql => {}
        Dialect::Clickhouse => {
            // Its functions are told apart by their capitals.
            if let Some(inside) = rest.strip_prefix("toString(") {
                let (Token::Word(name) | Token::Name(name), rest) = token(inside.trim_start(), d)? else {
                    return None;
                };
                return Some((Token::Made(name, Made::Text), rest.trim_start().strip_prefix(')')?));
            }
        }
        Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb => return None,
    }
    let past = |text: &str, start: &str| {
        text.get(..start.len()).is_some_and(|s| s.eq_ignore_ascii_case(start)).then_some(start.len())
    };
    let inside = rest[past(rest, "CAST(")?..].trim_start();
    let (inner, rest) = if let Some(number) = number(inside) {
        (Token::Number(number.to_owned()), &inside[number.len()..])
    } else if past(inside, "CAST(").is_some() {
        // No further in, however many are pasted.
        if !another {
            return None;
        }
        cast(inside, d, false)?
    } else {
        token(inside, d)?
    };
    let rest = rest.strip_prefix(char::is_whitespace)?.trim_start();
    let rest = rest[past(rest, "AS")?..].strip_prefix(char::is_whitespace)?.trim_start();
    let (to, rest) = rest.split_at(rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len()));
    let cast = match (inner, to.to_ascii_uppercase().as_str()) {
        (Token::Word(_) | Token::Name(_) | Token::Made(..), _) if d == Dialect::Clickhouse => return None,
        (Token::Number(number), "FLOAT") => Token::Single(number),
        (Token::Text(value), "JSON") => Token::Json(value),
        (Token::Word(name) | Token::Name(name), "CHAR") => Token::Made(name, Made::Text),
        (Token::Made(name, Made::Text), "JSON") => Token::Made(name, Made::Json),
        _ => return None,
    };
    Some((cast, rest.trim_start().strip_prefix(')')?))
}

/// The `0x05` that `rest` starts with where that's bytes, as it is to MySQL, or SQLite's
/// `X'05'`. The others that read `0x05` take it for a number, and to ClickHouse bytes are text.
fn bytes(rest: &str, d: Dialect) -> Option<&str> {
    let hex = |text: &str| text.find(|c: char| !c.is_ascii_hexdigit()).unwrap_or(text.len());
    match d {
        Dialect::Mysql => {
            let digits = rest.strip_prefix("0x")?;
            let len = hex(digits);
            // `0x05g` is a name to MySQL.
            let ends = !digits[len..].starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$');
            (len > 0 && ends).then_some(&rest[..len + 2])
        }
        Dialect::Sqlite => {
            let digits = rest.strip_prefix(['X', 'x'])?.strip_prefix('\'')?;
            let len = hex(digits);
            (len.is_multiple_of(2) && digits[len..].starts_with('\'')).then(|| &rest[..len + 3])
        }
        Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => None,
    }
}

/// The value of the quoted text `rest` starts with, and what's after it.
pub(crate) fn quoted_text(rest: &str, d: Dialect) -> Option<(String, &str)> {
    let quote = rest.chars().next()?;
    let mut value = String::new();
    let mut chars = rest.char_indices().skip(1).peekable();
    while let Some((at, c)) = chars.next() {
        if c == '\\' && d.backslash_escapes() {
            value.push(chars.next()?.1);
        } else if c == quote {
            if chars.peek().is_some_and(|(_, next)| *next == quote) {
                chars.next();
                value.push(quote);
            } else {
                return Some((value, &rest[at + 1..]));
            }
        } else {
            value.push(c);
        }
    }
    None
}

/// Each term of an ORDER BY: its column and whether it's descending, or `None`
/// where it's something else, such as an expression.
pub fn order_terms(order: &str, d: Dialect) -> Vec<Option<(String, bool)>> {
    split_at_commas(order).iter().map(|term| order_term(term, d)).collect()
}

fn order_term(term: &str, d: Dialect) -> Option<(String, bool)> {
    let tokens = tokens(term, d)?;
    let mut tokens = tokens.iter();
    let name = match tokens.next()? {
        Token::Word(word) if !word.eq_ignore_ascii_case("NULLS") => word.clone(),
        Token::Name(name) => name.clone(),
        _ => return None,
    };
    let words: Vec<String> = tokens
        .map(|t| match t {
            Token::Word(word) => Some(word.to_ascii_uppercase()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let (descending, nulls) = match words.as_slice() {
        ["ASC", nulls @ ..] => (false, nulls),
        ["DESC", nulls @ ..] => (true, nulls),
        nulls => (false, nulls),
    };
    matches!(nulls, [] | ["NULLS", "FIRST"] | ["NULLS", "LAST"]).then_some((name, descending))
}

/// Whether an ORDER BY's first term goes from high to low, an expression's too.
pub fn falls(order: &str) -> bool {
    let terms = split_at_commas(order);
    let words: Vec<String> =
        terms.first().map(|t| t.split_whitespace().map(str::to_uppercase).collect()).unwrap_or_default();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    matches!(words.as_slice(), [_, .., "DESC"] | [_, .., "DESC", "NULLS", "FIRST" | "LAST"])
}

/// The terms between its top-level commas.
fn split_at_commas(text: &str) -> Vec<&str> {
    let (mut depth, mut quote, mut start) = (0, None, 0);
    let mut terms = Vec::new();
    for (at, c) in text.char_indices() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"' | '`') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth -= 1,
            (None, ',') if depth == 0 => {
                terms.push(&text[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    terms.push(&text[start..]);
    terms.into_iter().map(str::trim).filter(|term| !term.is_empty()).collect()
}

/// A column's name as written in a clause: bare where it can be, to read well.
pub fn name(d: Dialect, column: &str) -> String {
    let mut chars = column.chars();
    let plain = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !d.reserves(column);
    if plain { column.to_owned() } else { d.quote(column) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clause_is_one_clause() {
        for fine in [
            "plan = 'scale' AND mrr > 300",
            "name = 'a;b'",
            "name = 'it''s -- fine'",
            "\"odd;name\" = 1",
            "(plan = 'scale' OR mrr > 1) AND lower(name) LIKE '%x%'",
            "a - b > 1",
            "a / b > 1",
            "",
        ] {
            for d in
                [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse]
            {
                assert_eq!(problem(fine, d), None, "{d:?} {fine}");
            }
        }
        for bad in [
            "1 = 1; DROP TABLE t",
            "1 = 1 -- rest",
            "1 = 1 # rest",
            "1 = 1 /* rest",
            "name = 'open",
            "\"open = 1",
            "(a = 1",
            "a = 1)",
            ") OR (1 = 1",
        ] {
            for d in
                [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse]
            {
                assert!(problem(bad, d).is_some(), "{d:?} {bad}");
            }
        }
    }

    /// What hides the LIMIT from one database and not from another, by how each reads quotes and
    /// comments. Run without it, a table of any size would come whole.
    #[test]
    fn nothing_hides_what_s_after_a_clause() {
        let (pg, my, lite) = (Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite);
        let (duck, click) = (Dialect::Duckdb, Dialect::Clickhouse);
        for (d, text) in [
            (click, "id // rest"),
            (click, "id // 'x'\n"),
            (click, r"'\'' // rest'"),
            (click, r"'\'' -- rest'"),
            (click, r"`a\`` -- rest`"),
            (click, "$$'$$ -- $$'$$"),
            (my, r"'\'' -- rest'"),
            (my, r#""\"" -- rest""#),
            (pg, "$$'$$ -- $$'$$"),
            (duck, "$a$'$a$ -- $a$'$a$"),
        ] {
            assert_eq!(problem(text, d), Some(COMMENT), "{d:?} {text}");
        }
        assert_eq!(problem(r"'\'' ; '", click), Some(ONE));
        // Division there, and what's in a string is only text.
        for (d, text) in [(duck, "id // 2 > 1"), (click, "url = 'https://a.b'"), (click, r"p = 'C:\\'")] {
            assert_eq!(problem(text, d), None, "{d:?} {text}");
        }
        assert_eq!(problem(r"p = 'C:\'", lite), None);
    }

    #[test]
    fn the_terms_of_an_order_by_are_read_back() {
        let d = Dialect::Postgres;
        let term = |name: &str, descending| Some((name.to_owned(), descending));
        assert_eq!(order_terms("", d), vec![]);
        assert_eq!(order_terms("mrr", d), vec![term("mrr", false)]);
        assert_eq!(order_terms("mrr DESC", d), vec![term("mrr", true)]);
        assert_eq!(order_terms("plan asc, mrr desc", d), vec![term("plan", false), term("mrr", true)]);
        assert_eq!(order_terms("\"Odd, name\" DESC NULLS LAST", d), vec![term("Odd, name", true)]);
        assert_eq!(order_terms("mrr NULLS FIRST", d), vec![term("mrr", false)]);
        // An expression is the server's to read, and has no arrow.
        assert_eq!(order_terms("lower(name, 1) DESC, mrr", d), vec![None, term("mrr", false)]);
        assert_eq!(order_terms("mrr + 1", d), vec![None]);
        assert_eq!(order_terms("1", d), vec![None]);
    }

    #[test]
    fn an_order_by_falls_as_its_first_term_does() {
        for order in ["mrr DESC", "lower(name) desc", "a + b DESC NULLS LAST", "f(a, b)\ndesc nulls first, c"]
        {
            assert!(falls(order), "{order}");
        }
        for order in
            ["", "mrr", "mrr ASC", "mrr NULLS LAST", "a, b DESC", "\"x desc\"", "\"desc\"", "f('a desc')"]
        {
            assert!(!falls(order), "{order}");
        }
    }

    #[test]
    fn a_name_goes_bare_where_it_can() {
        let d = Dialect::Postgres;
        assert_eq!(name(d, "mrr"), "mrr");
        assert_eq!(name(d, "signed_up"), "signed_up");
        assert_eq!(name(d, "Name"), "\"Name\"");
        assert_eq!(name(d, "two words"), "\"two words\"");
        assert_eq!(name(d, "select"), "\"select\"");
        assert_eq!(name(Dialect::Mysql, "order"), "`order`");
    }

    #[test]
    fn text_is_quoted_for_its_database() {
        assert_eq!(Dialect::Postgres.text_literal("it's"), "'it''s'");
        assert_eq!(Dialect::Postgres.text_literal("a\\b"), "'a\\b'");
        assert_eq!(Dialect::Mysql.text_literal("a\\b"), "'a\\\\b'");
        let read = |sql: &str, d| tokens(sql, d).unwrap();
        assert_eq!(read("'it''s'", Dialect::Postgres), [Token::Text("it's".into())]);
        assert_eq!(read("'a\\\\b'", Dialect::Mysql), [Token::Text("a\\b".into())]);
        assert_eq!(read("'a\\b'", Dialect::Postgres), [Token::Text("a\\b".into())]);
    }

    #[test]
    fn each_piece_is_where_it_was_typed() {
        for (d, text, pieces) in [
            (Dialect::Postgres, "  plan  =  'it''s'  ", &["plan", "=", "'it''s'"][..]),
            (Dialect::Postgres, "\"Odd Name\"<>-4.5e3", &["\"Odd Name\"", "<>", "-4.5e3"]),
            (Dialect::Postgres, "名前 = '日本' AND é>=1", &["名前", "=", "'日本'", "AND", "é", ">=", "1"]),
            (
                Dialect::Mysql,
                "`f` = cast( 19.99 as float ) or b=0x05",
                &["`f`", "=", "cast( 19.99 as float )", "or", "b", "=", "0x05"],
            ),
            (Dialect::Mysql, "a = 'x\\'y'", &["a", "=", "'x\\'y'"]),
            (Dialect::Sqlite, "b = x'ab'", &["b", "=", "x'ab'"]),
            (Dialect::Duckdb, "", &[]),
            (Dialect::Duckdb, "   ", &[]),
        ] {
            let placed = placed_tokens(text, d).unwrap();
            let read: Vec<&str> = placed.iter().map(|(_, at)| &text[at.clone()]).collect();
            assert_eq!(read, pieces, "{text}");
        }
    }

    #[test]
    fn numbers_are_read_whole() {
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse] {
            for number in ["5", "-4.5", "0.30000000000000004", "1e5", "1.5E-7", "-1.0e+300", "1.2345678e16"] {
                let read = tokens(&format!("a={number} AND b"), d).unwrap();
                assert_eq!(read[2..4], [Token::Number(number.into()), Token::Word("AND".into())], "{number}");
            }
            // An `e` with no digits after it isn't the number's.
            for (text, number, word) in [("5e", "5", "e"), ("5 e5", "5", "e5"), ("5else", "5", "else")] {
                let read = tokens(text, d).unwrap();
                assert_eq!(read, [Token::Number(number.into()), Token::Word(word.into())], "{text}");
            }
            assert_eq!(tokens("5e+", d), None);
            assert_eq!(tokens("a - 5", d), None);
        }
    }

    #[test]
    fn json_made_something_else_is_read_where_it_s_written() {
        let made = |name: &str, how| Some(vec![Token::Made(name.into(), how)]);
        let (my, pg) = (Dialect::Mysql, Dialect::Postgres);
        for (d, sql, read) in [
            (pg, "data::text", made("data", Made::Text)),
            (pg, "\"Odd Name\"::JSONB", made("Odd Name", Made::Json)),
            (my, "CAST(data AS CHAR)", made("data", Made::Text)),
            (my, "cast( `Odd Name`  as char )", made("Odd Name", Made::Text)),
            (my, "CAST(CAST(data AS CHAR) AS JSON)", made("data", Made::Json)),
            (my, r#"CAST('{"a": "it''s \\"q\\""}' AS JSON)"#, {
                Some(vec![Token::Json(r#"{"a": "it's \"q\""}"#.into())])
            }),
            // Others aren't a simple clause's, nor are these on another database.
            (pg, "data::text[]", None),
            (pg, "data::textual", None),
            (pg, "data::int", None),
            (pg, "'{}'::jsonb", None),
            (pg, "CAST(data AS CHAR)", None),
            (my, "data::text", None),
            (my, "CAST(data AS JSON)", None),
            (my, "CAST('{}' AS CHAR)", None),
            (my, "CAST(data AS CHAR(5))", None),
            (my, "CAST(CAST(data AS JSON) AS CHAR)", None),
            (my, "CAST(CAST(CAST(data AS CHAR) AS JSON) AS CHAR)", None),
            (my, "CAST(5 AS JSON)", None),
            (my, "CAST(data AS CHAR", None),
            (my, "CAST(", None),
            (Dialect::Sqlite, "data::text", None),
            (Dialect::Duckdb, "data::text", None),
        ] {
            assert_eq!(tokens(sql, d), read, "{d:?} {sql}");
        }
        // However many are pasted, they're not gone into one by one.
        assert_eq!(tokens(&"CAST(".repeat(1_000_000), my), None);
        assert_eq!(tokens(&format!("{}a", "CAST( ".repeat(1_000_000)), my), None);
    }

    #[test]
    fn a_number_made_a_float_is_read_where_it_s_written() {
        let my = |sql: &str| tokens(sql, Dialect::Mysql);
        for (sql, number) in [
            ("CAST(19.99 AS FLOAT)", "19.99"),
            ("CAST(-0.1 AS FLOAT)", "-0.1"),
            ("CAST(1.2345678e-5 AS FLOAT)", "1.2345678e-5"),
            ("cast( 19.99  as\tfloat )", "19.99"),
        ] {
            assert_eq!(my(sql), Some(vec![Token::Single(number.into())]), "{sql}");
            let read = my(&format!("f > {sql} AND b")).unwrap();
            assert_eq!(read[2..4], [Token::Single(number.into()), Token::Word("AND".into())], "{sql}");
        }
        // Anything else in brackets isn't a simple clause.
        for sql in [
            "CAST(19.99 AS DOUBLE)",
            "CAST(19.99 AS FLOAT(30))",
            "CAST(19.99 AS FLOATS)",
            "CAST(19.99AS FLOAT)",
            "CAST('19.99' AS FLOAT)",
            "CAST(f AS FLOAT)",
            "CAST(19.99 AS FLOAT",
            "CAST(19.99 AS",
            "CAST(",
            "CASTS(19.99 AS FLOAT)",
            "é(19.99 AS FLOAT)",
            "castñ",
        ] {
            assert!(
                my(sql).is_none_or(|all| !all.iter().any(|t| matches!(t, Token::Single(_)))),
                "{sql}: {:?}",
                my(sql)
            );
        }
        // ClickHouse's is written the same.
        let click = |sql: &str| tokens(sql, Dialect::Clickhouse);
        assert_eq!(click("CAST(-0.1 AS FLOAT)"), Some(vec![Token::Single("-0.1".into())]));
        for sql in ["CAST(f AS FLOAT)", "CAST('19.99' AS FLOAT)", "CAST(19.99 AS CHAR)"] {
            assert_eq!(click(sql), None, "{sql}");
        }
        // It's a double to the others, and they have other ways.
        for d in [Dialect::Postgres, Dialect::Sqlite, Dialect::Duckdb] {
            assert_eq!(tokens("CAST(19.99 AS FLOAT)", d), None);
        }
    }

    #[test]
    fn bytes_are_read_where_they_re_written_bare() {
        let my = |sql: &str| tokens(sql, Dialect::Mysql).unwrap();
        let equals = |token| vec![Token::Word("b".into()), Token::Symbol("="), token];
        assert_eq!(my("b = 0x05"), equals(Token::Bytes("0x05".into())));
        assert_eq!(my("b=0xdeadBEEF"), equals(Token::Bytes("0xdeadBEEF".into())));
        assert_eq!(my("b = '0x05'"), equals(Token::Text("0x05".into())));
        assert_eq!(my("b = 0"), equals(Token::Number("0".into())));
        // Names, a capital X among them, which MySQL doesn't read as bytes.
        for not in ["b = 0x", "b = 0x05g", "b = 0x_", "b = 0X05"] {
            assert!(!my(not).iter().any(|t| matches!(t, Token::Bytes(_))), "{not}");
        }
        for d in [Dialect::Postgres, Dialect::Sqlite, Dialect::Duckdb] {
            assert!(!tokens("b = 0x05", d).unwrap().iter().any(|t| matches!(t, Token::Bytes(_))), "{d:?}");
        }
        let lite = |sql: &str| tokens(sql, Dialect::Sqlite);
        assert_eq!(lite("b = X'05'").unwrap(), equals(Token::Bytes("X'05'".into())));
        assert_eq!(lite("b=x'deAD'").unwrap(), equals(Token::Bytes("x'deAD'".into())));
        assert_eq!(lite("b = X''").unwrap(), equals(Token::Bytes("X''".into())));
        assert_eq!(lite("b = 'X''05'''").unwrap(), equals(Token::Text("X'05'".into())));
        for not in ["b = X'0'", "b = X'0G'", "b = X'05", "b = X", "X = 1", "b = xy"] {
            let bytes = lite(not).is_some_and(|all| all.iter().any(|t| matches!(t, Token::Bytes(_))));
            assert!(!bytes, "{not}");
        }
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Duckdb] {
            assert!(!tokens("b = X'05'", d).unwrap().iter().any(|t| matches!(t, Token::Bytes(_))), "{d:?}");
        }
    }
}
