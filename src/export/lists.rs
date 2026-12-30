//! ClickHouse's lists, maps and tuples as JSON. They come as the text the server prints,
//! `['a','b']`, `{'k':1}` or `(1,'a')`, whose words are in quotes and whose numbers aren't. So
//! what each value is can be told from the text, all but the names of a tuple's parts and which
//! words are JSON, which only the column's type says.

use super::{json_number, json_string};
use crate::db::dialect::unwrapped;

/// How deep lists can be in one another before one's left as text.
const DEEPEST: usize = 64;
/// What a value is read as when nothing says its type.
static PLAIN: Lists = Lists::Plain(String::new());

/// What a list, a map or a tuple has in it.
#[derive(Clone, Debug, PartialEq)]
pub enum Lists {
    /// Whatever its text shows it to be; its type.
    Plain(String),
    /// Text that is JSON.
    Json,
    List(Box<Lists>),
    /// By the types of its keys, which are words in JSON whatever they were, and its values.
    Map(String, Box<Lists>),
    /// Each part, and its name where they have them.
    Tuple(Vec<(Option<String>, Lists)>),
}

impl Lists {
    /// Of a column of this type, if it holds any. No other database names its types so.
    pub fn of(type_name: &str) -> Option<Lists> {
        Some(Self::read(type_name, 0)?).filter(|of| !matches!(of, Lists::Plain(_) | Lists::Json))
    }

    fn read(type_name: &str, depth: usize) -> Option<Lists> {
        if depth > DEEPEST {
            return None;
        }
        let t = unwrapped(type_name);
        let list = |of: Lists| Lists::List(Box::new(of));
        let part = || (None, Lists::Plain("Float64".to_owned()));
        let point = || Lists::Tuple(vec![part(), part()]);
        // Shapes on a map are lists of points, in one another.
        match t {
            "Point" => return Some(point()),
            "Ring" | "LineString" | "MultiPoint" => return Some(list(point())),
            "Polygon" | "MultiLineString" => return Some(list(list(point()))),
            "MultiPolygon" => return Some(list(list(list(point())))),
            "JSON" => return Some(Lists::Json),
            _ => {}
        }
        let Some((name, inside)) = t.strip_suffix(')').and_then(|t| t.split_once('(')) else {
            return Some(Lists::Plain(type_name.trim().to_owned()));
        };
        Some(match name {
            "JSON" => Lists::Json,
            "Array" => list(Self::read(inside, depth + 1)?),
            "Map" => {
                let [key, value] = parts(inside)?.try_into().ok()?;
                Lists::Map(key.to_owned(), Box::new(Self::read(value, depth + 1)?))
            }
            "Tuple" | "Nested" => {
                let part = |part| {
                    let (name, of) = named(part)?;
                    Some((name, Self::read(of, depth + 1)?))
                };
                let tuple = Lists::Tuple(parts(inside)?.into_iter().map(part).collect::<Option<_>>()?);
                if name == "Nested" { list(tuple) } else { tuple }
            }
            _ => Lists::Plain(type_name.trim().to_owned()),
        })
    }

    /// The text of one as JSON, or `None` if it can't be read as what it's said to be.
    pub fn json(&self, text: &str) -> Option<String> {
        let mut out = String::with_capacity(text.len() + 16);
        let rest = self.value(text, &mut out, 0)?;
        rest.is_empty().then_some(out)
    }

    /// Adds the value `text` starts with to `out`, and gives what's after it.
    fn value<'t>(&self, text: &'t str, out: &mut String, depth: usize) -> Option<&'t str> {
        if depth > DEEPEST {
            return None;
        }
        match text.chars().next()? {
            '\'' => {
                let (word, rest) = quoted(text)?;
                // As it is, on one line: a line break in it can only be space between its parts.
                if *self == Lists::Json && serde_json::from_str::<serde::de::IgnoredAny>(&word).is_ok() {
                    out.push_str(&word.replace(['\n', '\r'], " "));
                } else {
                    out.push_str(&json_string(&word));
                }
                Some(rest)
            }
            '[' => {
                let of = if let Lists::List(of) = self { of } else { &PLAIN };
                out.push('[');
                let rest = each(&text[1..], ']', |at, rest| {
                    out.push_str(if at > 0 { ", " } else { "" });
                    of.value(rest, out, depth + 1)
                })?;
                out.push(']');
                Some(rest)
            }
            '{' => {
                let of = if let Lists::Map(_, of) = self { of } else { &PLAIN };
                out.push('{');
                let rest = each(&text[1..], '}', |at, rest| {
                    let (key, rest) = if rest.starts_with('\'') {
                        quoted(rest)?
                    } else {
                        let (key, rest) = rest.split_at(rest.find(':')?);
                        (key.to_owned(), rest)
                    };
                    out.push_str(if at > 0 { ", " } else { "" });
                    out.push_str(&json_string(&key));
                    out.push_str(": ");
                    of.value(rest.strip_prefix(':')?, out, depth + 1)
                })?;
                out.push('}');
                Some(rest)
            }
            '(' => {
                let parts: &[_] = if let Lists::Tuple(parts) = self { parts } else { &[] };
                // Two of a name would be one in JSON, and the other lost.
                let has_names = !parts.is_empty()
                    && parts.iter().enumerate().all(|(i, (name, _))| {
                        name.is_some() && parts[..i].iter().all(|(before, _)| before != name)
                    });
                out.push(if has_names { '{' } else { '[' });
                let mut found = 0;
                let rest = each(&text[1..], ')', |at, rest| {
                    found = at + 1;
                    out.push_str(if at > 0 { ", " } else { "" });
                    let part = parts.get(at);
                    if let (true, Some((Some(name), _))) = (has_names, part) {
                        out.push_str(&json_string(name));
                        out.push_str(": ");
                    }
                    part.map_or(&PLAIN, |(_, of)| of).value(rest, out, depth + 1)
                })?;
                if !parts.is_empty() && found != parts.len() {
                    return None;
                }
                out.push(if has_names { '}' } else { ']' });
                Some(rest)
            }
            _ => {
                let (bare, rest) = text.split_at(text.find([',', ']', '}', ')']).unwrap_or(text.len()));
                let odd = |c: char| !c.is_ascii_alphanumeric() && !['+', '-', '.', '_'].contains(&c);
                match bare {
                    "" => return None,
                    _ if bare.contains(odd) => return None,
                    "NULL" => out.push_str("null"),
                    "true" | "false" => out.push_str(bare),
                    // JSON has no nan or inf.
                    _ if !json_number(bare) => out.push_str(&json_string(bare)),
                    _ => out.push_str(bare),
                }
                Some(rest)
            }
        }
    }
}

/// Has `one` read each value up to the closing mark, given its place and the text from there on,
/// and gives what's after the mark.
fn each<'t>(
    text: &'t str,
    close: char,
    mut one: impl FnMut(usize, &'t str) -> Option<&'t str>,
) -> Option<&'t str> {
    if let Some(rest) = text.strip_prefix(close) {
        return Some(rest);
    }
    let mut rest = text;
    for at in 0.. {
        rest = one(at, rest)?;
        if let Some(rest) = rest.strip_prefix(close) {
            return Some(rest);
        }
        rest = rest.strip_prefix(',')?;
    }
    None
}

/// The words in quotes `text` starts with, and what's after them.
pub(crate) fn quoted(text: &str) -> Option<(String, &str)> {
    let mut word = String::new();
    let mut chars = text.char_indices().skip(1);
    while let Some((at, c)) = chars.next() {
        match c {
            '\'' => return Some((word, &text[at + 1..])),
            '\\' => match chars.next()?.1 {
                '0' => word.push('\0'),
                'a' => word.push('\u{7}'),
                'b' => word.push('\u{8}'),
                't' => word.push('\t'),
                'n' => word.push('\n'),
                'v' => word.push('\u{b}'),
                'f' => word.push('\u{c}'),
                'r' => word.push('\r'),
                other @ ('\\' | '\'') => word.push(other),
                // `\xFF`, a byte that isn't text, is written as it's shown.
                other => word.extend(['\\', other]),
            },
            _ => word.push(c),
        }
    }
    None
}

/// What's between the commas of a type's brackets, but for those in brackets or quotes further in.
fn parts(inside: &str) -> Option<Vec<&str>> {
    let (mut found, mut from) = (Vec::new(), 0);
    outside(inside, |at, c| {
        if c == ',' {
            found.push(inside[from..at].trim());
            from = at + 1;
        }
        true
    })?;
    let last = inside[from..].trim();
    if !last.is_empty() {
        found.push(last);
    }
    Some(found)
}

/// `id Int32` as its name and its type, or a type alone.
fn named(part: &str) -> Option<(Option<String>, &str)> {
    let mut space = None;
    outside(part, |at, c| {
        if c == ' ' {
            space = Some(at);
        }
        space.is_none()
    })?;
    let Some(space) = space else { return Some((None, part)) };
    let (name, of) = (&part[..space], part[space..].trim());
    let bare = name.strip_prefix('`').and_then(|n| n.strip_suffix('`'));
    let name = bare
        .map_or_else(|| name.to_owned(), |n| n.replace("``", "`").replace("\\`", "`").replace("\\\\", "\\"));
    Some((Some(name), of))
}

/// Tells `each` of every character that's in no brackets and no quotes, until it says to stop.
/// `None` when they don't close.
fn outside(text: &str, mut each: impl FnMut(usize, char) -> bool) -> Option<()> {
    let (mut depth, mut quote) = (0_usize, None);
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match (quote, c) {
            (Some(_), '\\') => {
                chars.next();
            }
            (Some(open), _) if c == open => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '`') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.checked_sub(1)?,
            (None, _) if depth == 0 && !each(at, c) => return Some(()),
            (None, _) => {}
        }
    }
    (depth == 0 && quote.is_none()).then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(type_name: &str, text: &str) -> Option<String> {
        let json = Lists::of(type_name)?.json(text)?;
        assert!(serde_json::from_str::<serde_json::Value>(&json).is_ok(), "{json}");
        Some(json)
    }

    /// Each as ClickHouse 26.12 prints it, and as its own JSON has it, but for nan and inf,
    /// which it makes null (29 Dec 2026).
    #[test]
    fn lists_are_lists_in_json() {
        for (type_name, text, wanted) in [
            ("Array(Nullable(UInt8))", "[1,2,NULL]", "[1, 2, null]"),
            ("Array(String)", r#"['it\'s\\ "x"\n\t','b','']"#, r#"["it's\\ \"x\"\n\t", "b", ""]"#),
            ("Array(String)", "['a,b]','NULL','1','[','é🦆']", r#"["a,b]", "NULL", "1", "[", "é🦆"]"#),
            ("Array(String)", r"['\xFF\0']", r#"["\\xFF\u0000"]"#),
            ("Array(UInt8)", "[]", "[]"),
            ("Array(Bool)", "[true,false]", "[true, false]"),
            ("Array(Float64)", "[1.5,-1e-7,nan,-inf]", r#"[1.5, -1e-7, "nan", "-inf"]"#),
            ("Array(UInt64)", "[18446744073709551615]", "[18446744073709551615]"),
            ("Array(Array(UInt8))", "[[1,2],[]]", "[[1, 2], []]"),
            ("Array(DateTime64(3, 'UTC'))", "['2026-01-02 03:04:05.123']", r#"["2026-01-02 03:04:05.123"]"#),
            ("Array(Enum8('a,(' = 1, 'b' = 2))", "['a,(']", r#"["a,("]"#),
            ("Array(LowCardinality(Nullable(String)))", "['a',NULL]", r#"["a", null]"#),
            ("Map(String, UInt8)", r"{'k':1,'o\'k':2}", r#"{"k": 1, "o'k": 2}"#),
            ("Map(UInt8, Array(UInt8))", "{1:[1,2]}", r#"{"1": [1, 2]}"#),
            (
                "Map(LowCardinality(String), Map(String, String))",
                "{'a:b':{'c':'d'}}",
                r#"{"a:b": {"c": "d"}}"#,
            ),
            ("Map(String, String)", "{}", "{}"),
            ("Tuple(UInt8, String, Nullable(String))", "(1,'a',NULL)", r#"[1, "a", null]"#),
            ("Tuple(String)", "('x')", r#"["x"]"#),
            ("Tuple()", "()", "[]"),
            ("Tuple(id Int32, name String)", "(1,'a')", r#"{"id": 1, "name": "a"}"#),
            ("Tuple(`odd, name` Int32, `b(` String)", "(1,'a')", r#"{"odd, name": 1, "b(": "a"}"#),
            (
                "Tuple(at DateTime64(3, 'UTC'), n Decimal(18, 2))",
                "('2026-01-02',1.1)",
                r#"{"at": "2026-01-02", "n": 1.1}"#,
            ),
            ("Nested(id Int32, s String)", "[(1,'q')]", r#"[{"id": 1, "s": "q"}]"#),
            ("Array(Tuple(a Int8, b Tuple(c Array(Int8))))", "[(1,([2]))]", r#"[{"a": 1, "b": {"c": [2]}}]"#),
            ("Array(JSON)", r#"['{"a":1}','{}']"#, r#"[{"a":1}, {}]"#),
            ("Map(String, JSON(max_dynamic_paths=8, a UInt8))", r#"{'k':'{"a":1}'}"#, r#"{"k": {"a":1}}"#),
            ("Array(String)", r#"['{"a":1}']"#, r#"["{\"a\":1}"]"#),
            ("Array(Variant(Int32, String))", "[1,'z']", r#"[1, "z"]"#),
            ("Array(Dynamic)", "[5,'s',[1],('a',2)]", r#"[5, "s", [1], ["a", 2]]"#),
            ("Point", "(1.5,2)", "[1.5, 2]"),
            ("Ring", "[(0,0),(1,0)]", "[[0, 0], [1, 0]]"),
            ("MultiPolygon", "[[[(0,0),(1,0)]]]", "[[[[0, 0], [1, 0]]]]"),
        ] {
            assert_eq!(json(type_name, text).as_deref(), Some(wanted), "{type_name}");
        }
    }

    /// Anything that doesn't read as what its type says stays the text it was.
    #[test]
    fn what_can_t_be_read_is_left_alone() {
        for t in
            ["String", "UInt8", "JSON", "Variant(Array(String), UInt8)", "Dynamic", "text[]", "map(a, b)", ""]
        {
            assert_eq!(Lists::of(t), None, "{t}");
        }
        for t in
            ["Array(", "Array(String", "Map(String)", "Tuple(a Int8))", "Tuple('", "Array(Tuple(`a Int8))"]
        {
            assert!(Lists::of(t).is_none_or(|of| of.json("[1]").is_none_or(|j| j == "[1]")), "{t}");
        }
        for text in
            ["", "[", "[1", "[1,", "[1,]", "[1]x", "['a]", r"['a\", "[1 2", "{1}", "{'a'}", "(1", "[,1]"]
        {
            assert_eq!(json("Array(Int8)", text), None, "{text}");
        }
        assert_eq!(json("Tuple(a Int8, b Int8)", "(1)"), None, "a part is missing");
        assert_eq!(json("Tuple(a Int8, b Int8)", "(1,2,3)"), None, "and one too many");
        // Two of one name would be one, so they've none.
        assert_eq!(json("Tuple(a Int8, a Int8)", "(1,2)").as_deref(), Some("[1, 2]"));
        // However deep it's said to be, or is.
        let deep = 200_000;
        assert_eq!(Lists::of(&format!("{}Int8{}", "Array(".repeat(deep), ")".repeat(deep))), None);
        assert_eq!(json("Array(Dynamic)", &format!("{}{}", "[".repeat(deep), "]".repeat(deep))), None);
    }
}
