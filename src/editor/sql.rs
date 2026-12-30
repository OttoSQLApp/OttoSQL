//! A small SQL lexer. It's not a parser: it splits text into tokens good
//! enough to colour, to find the statement under the cursor, to know what
//! autocomplete should offer, and to tell whether a statement writes.
//!
//! It follows each database's own rules where they differ, since getting a
//! string's end wrong means running the wrong text:
//!
//! DuckDB's rules are PostgreSQL's here.
//!
//! |                       | PostgreSQL          | MySQL                   | SQLite              |
//! |-----------------------|---------------------|-------------------------|---------------------|
//! | `"x"`                 | a quoted name       | a string (default mode) | a quoted name       |
//! | backslash in `'...'`  | only in `E'...'`    | escapes the next char   | literal             |
//! | comments              | `--`, nested `/* */`| `-- `, `#`, `/* */`     | `--`, `/* */`       |
//! | other quoting         | `$$...$$` bodies    | `` `x` ``               | `[x]`, `` `x` ``    |
//!
//! MySQL and MariaDB run what's in `/*! … */`, all of them or those of a version and later
//! (`/*!50001 … */`), and MariaDB what's in `/*M! … */`, so it's read as the SQL it is, with
//! the marks around it for comments. Dumps write views, triggers and settings that way.
//!
//! Their own clients read `DELIMITER $$` as a line for themselves: from there on `$$` ends a
//! statement, so a routine's body can have `;` in it. No server knows it, so it's read in a
//! script only ([`script_tokens`], [`statements`], [`Outline`]), never in a statement as it's
//! sent and checked ([`tokens`], [`code`], [`is_write`]).

use std::ops::Range;

pub use crate::db::dialect::Dialect;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Keyword,
    /// An unquoted name: a table, column, alias or function.
    Word,
    /// A quoted name: "name", `name` or [name].
    Quoted,
    /// A string literal: 'text', or a PostgreSQL $$body$$.
    Str,
    Number,
    /// A comment, or what opens or closes one that MySQL runs what's in: `/*!50001`, `*/`.
    Comment,
    /// A `DELIMITER $$` line. Only in a script.
    Command,
    /// The `$$` that ends a statement after it. Only in a script.
    Delimiter,
    Space,
    Punct,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: Kind,
    /// Byte range in the text.
    pub range: Range<usize>,
}

const KEYWORDS: &[&str] = &[
    "ADD",
    "ALL",
    "ALTER",
    "ANALYZE",
    "AND",
    "AS",
    "ASC",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CASCADE",
    "CASE",
    "CAST",
    "CHECK",
    "COLUMN",
    "COMMIT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "DATABASE",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DESCRIBE",
    "DISTINCT",
    "DROP",
    "ELSE",
    "END",
    "EXCEPT",
    "EXISTS",
    "EXPLAIN",
    "FALSE",
    "FETCH",
    "FIRST",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GRANT",
    "GROUP",
    "HAVING",
    "IF",
    "ILIKE",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "JOIN",
    "KEY",
    "LATERAL",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MERGE",
    "NATURAL",
    "NEXT",
    "NOT",
    "NULL",
    "NULLS",
    "OFFSET",
    "ON",
    "ONLY",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PARTITION",
    "PRIMARY",
    "RECURSIVE",
    "REFERENCES",
    "RENAME",
    "REPLACE",
    "RETURNING",
    "REVOKE",
    "RIGHT",
    "ROLLBACK",
    "ROWS",
    "SCHEMA",
    "SELECT",
    "SET",
    "SHOW",
    "TABLE",
    "THEN",
    "TO",
    "TRANSACTION",
    "TRUE",
    "TRUNCATE",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USE",
    "USING",
    "VALUES",
    "VIEW",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
];

/// Statements that change data or schema, by their first keyword, or may: what a CALL or an
/// EXECUTE runs isn't in it.
const WRITES: &[&str] = &[
    "ALTER", "CALL", "CLUSTER", "COMMENT", "COPY", "CREATE", "DELETE", "DO", "DROP", "EXECUTE", "GRANT",
    "IMPORT", "INSERT", "LOCK", "MERGE", "REASSIGN", "REFRESH", "REINDEX", "RENAME", "REPLACE", "REVOKE",
    "SECURITY", "TRUNCATE", "UPDATE", "UPSERT", "VACUUM",
];

pub fn is_keyword(word: &str) -> bool {
    KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(word))
}

pub fn keywords() -> &'static [&'static str] {
    KEYWORDS
}

/// The tokens of a statement, as the server is sent it.
pub fn tokens(sql: &str, dialect: Dialect) -> Vec<Token> {
    lex(sql, dialect, None)
}

/// The tokens of a script, with its `DELIMITER` lines and what they say ends a statement.
pub fn script_tokens(sql: &str, dialect: Dialect) -> Vec<Token> {
    lex(sql, dialect, Some(SEMICOLON))
}

/// What ends a statement until a `DELIMITER` line says otherwise.
const SEMICOLON: &str = ";";

/// `script`: what ends a statement as it starts, for a script.
fn lex(sql: &str, dialect: Dialect, script: Option<&str>) -> Vec<Token> {
    let bytes = sql.as_bytes();
    let at = |i: usize| bytes.get(i).copied();
    let mut out = Vec::new();
    let mut i = 0;
    // In a comment that MySQL runs what's in.
    let mut runs = false;
    let mut delimiter = script.filter(|_| dialect.delimiter_lines());
    // Nothing has come since the last statement's end, or only a `;` that didn't end one.
    let mut may_start = true;
    while i < bytes.len() {
        let start = i;
        let c = bytes[i];
        if let Some(ends) = delimiter.filter(|_| !runs) {
            if ends != SEMICOLON && delimits(sql, i, ends) {
                i += ends.len();
                may_start = true;
                out.push(Token { kind: Kind::Delimiter, range: start..i });
                continue;
            }
            if may_start && let Some((_, named)) = delimiter_line(&sql[i..]) {
                i += sql[i..line_end(bytes, i, true)].trim_end().len();
                delimiter = Some(named);
                out.push(Token { kind: Kind::Command, range: start..i });
                continue;
            }
        }
        let mut kind = match c {
            // The last two are a vertical tab and a page break, which servers skip too.
            b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c => {
                while matches!(at(i), Some(b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)) {
                    i += 1;
                }
                Kind::Space
            }
            b'-' if at(i + 1) == Some(b'-')
                && (!dialect.dash_comment_needs_space()
                    || at(i + 2).is_none_or(|c| c.is_ascii_whitespace())) =>
            {
                i = line_end(bytes, i, dialect.return_ends_comment());
                Kind::Comment
            }
            b'#' if dialect.hash_comments() => {
                i = line_end(bytes, i, dialect.return_ends_comment());
                Kind::Comment
            }
            b'/' if dialect.slash_comments() && at(i + 1) == Some(b'/') => {
                i = line_end(bytes, i, dialect.return_ends_comment());
                Kind::Comment
            }
            b'/' if dialect.version_comments()
                && let Some(mark) = version_mark(&bytes[i..]) =>
            {
                i += mark.len();
                if runs_nowhere(mark) {
                    i = skipped_end(bytes, i);
                } else {
                    runs = true;
                }
                Kind::Comment
            }
            b'*' if runs && at(i + 1) == Some(b'/') => {
                i += 2;
                runs = false;
                Kind::Comment
            }
            b'/' if at(i + 1) == Some(b'*') => {
                i = block_comment_end(bytes, i, dialect.nested_comments());
                Kind::Comment
            }
            b'\'' => {
                i = string_end(bytes, i, b'\'', dialect.backslash_escapes());
                Kind::Str
            }
            b'"' if dialect.double_quoted_strings() => {
                i = string_end(bytes, i, b'"', true);
                Kind::Str
            }
            b'"' | b'`' => {
                i = string_end(bytes, i, c, dialect.names_escape());
                Kind::Quoted
            }
            b'[' if dialect.bracketed_names() => {
                i += 1;
                while at(i).is_some_and(|c| c != b']') {
                    i += 1;
                }
                i = (i + 1).min(bytes.len());
                Kind::Quoted
            }
            b'E' | b'e' if dialect.escape_strings() && at(i + 1) == Some(b'\'') => {
                i = string_end(bytes, i + 1, b'\'', true);
                Kind::Str
            }
            b'$' if dialect.dollar_quotes()
                && let Some(tag) = dollar_tag(&sql[i..]) =>
            {
                // A dollar-quoted body: $$...$$ or $tag$...$tag$.
                i += tag.len();
                i = sql[i..].find(tag).map_or(bytes.len(), |end| i + end + tag.len());
                Kind::Str
            }
            b'$' | b'?' | b':' if at(i + 1).is_some_and(|c| c.is_ascii_digit()) => {
                // A placeholder: $1, ?1, :1.
                i += 1;
                while at(i).is_some_and(|c| c.is_ascii_digit()) {
                    i += 1;
                }
                Kind::Word
            }
            b'0'..=b'9' => {
                while at(i).is_some_and(|c| c.is_ascii_digit() || c == b'.') {
                    i += 1;
                }
                // Only with a power after it: `1E$$` is a number and a name.
                let signed = matches!(at(i + 1), Some(b'+' | b'-'));
                let power = i + 1 + usize::from(signed);
                if matches!(at(i), Some(b'e' | b'E')) && at(power).is_some_and(|c| c.is_ascii_digit()) {
                    i = power;
                    while at(i).is_some_and(|c| c.is_ascii_digit()) {
                        i += 1;
                    }
                }
                Kind::Number
            }
            _ if dialect.spaces(char_at(sql, i)) => {
                while dialect.spaces(char_at(sql, i)) {
                    i += char_at(sql, i).map_or(1, char::len_utf8);
                }
                Kind::Space
            }
            _ if char_at(sql, i).is_some_and(starts_name) => {
                i = word_end(sql, i, dialect);
                if is_keyword(&sql[start..i]) { Kind::Keyword } else { Kind::Word }
            }
            _ => {
                i += sql[i..].chars().next().map_or(1, char::len_utf8);
                Kind::Punct
            }
        };
        // `END$$` is one name to the server.
        if matches!(kind, Kind::Word | Kind::Keyword)
            && let Some(ends) = delimiter.filter(|ends| !runs && *ends != SEMICOLON)
            && let Some((cut, _)) =
                sql[start..i].match_indices(ends).find(|(n, _)| delimits(sql, start + n, ends))
        {
            i = start + cut;
            kind = if is_keyword(&sql[start..i]) { Kind::Keyword } else { Kind::Word };
        }
        if !matches!(kind, Kind::Space | Kind::Comment) || runs {
            may_start = &sql[start..i] == SEMICOLON;
        }
        out.push(Token { kind, range: start..i });
    }
    out
}

/// Whether `ends`, which a `DELIMITER` line named, is at `at`, outside what's quoted. One of
/// letters has to stand alone, so that `go` isn't found in `category` (the clients find it).
fn delimits(sql: &str, at: usize, ends: &str) -> bool {
    let letter = |c: Option<char>| c.is_some_and(|c| starts_name(c) || c.is_ascii_digit());
    let (before, rest) = sql.split_at(at);
    rest.strip_prefix(ends).is_some_and(|after| {
        !(letter(ends.chars().next()) && letter(before.chars().next_back()))
            && !(letter(ends.chars().next_back()) && letter(after.chars().next()))
    })
}

/// A `DELIMITER` line at the start of `rest`: the part of it that the clients read, and what it
/// names, without the quotes. None for one they refuse, with nothing named or a backslash in it:
/// it goes to the server then, which says what's wrong.
pub fn delimiter_line(rest: &str) -> Option<(&str, &str)> {
    let (word, after) = rest.split_at_checked("DELIMITER".len())?;
    if !word.eq_ignore_ascii_case("DELIMITER") || !after.starts_with([' ', '\t']) {
        return None;
    }
    let line = &after[..line_end(after.as_bytes(), 0, true)];
    let written = line.trim_start_matches([' ', '\t']);
    let at = word.len() + line.len() - written.len();
    let (named, quotes) = match written.chars().next()? {
        quote @ ('\'' | '"' | '`') => (written[1..].split_once(quote)?.0, 2),
        _ => (written.split([' ', '\t']).next()?, 0),
    };
    let valid = !named.is_empty() && !named.contains('\\');
    valid.then(|| (&rest[..at + named.len() + quotes], named))
}

fn line_end(bytes: &[u8], from: usize, return_ends: bool) -> usize {
    let ends = |&b: &u8| b == b'\n' || return_ends && b == b'\r';
    bytes[from..].iter().position(ends).map_or(bytes.len(), |n| from + n)
}

/// The end of a /* */ comment; PostgreSQL lets them nest.
fn block_comment_end(bytes: &[u8], from: usize, nests: bool) -> usize {
    let mut depth = 0;
    let mut i = from;
    while i + 1 < bytes.len() {
        if bytes[i] == b'/' && bytes[i + 1] == b'*' && (depth == 0 || nests) {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    bytes.len()
}

/// What opens a comment that MySQL or MariaDB runs what's in, at the start of `rest`: `/*!` or
/// MariaDB's `/*M!`, with the version it's for, if any, in five or six digits.
pub fn version_mark(rest: &[u8]) -> Option<&[u8]> {
    let opens: &[u8] = if rest.starts_with(b"/*!") { b"/*!" } else { b"/*M!" };
    let version = rest.strip_prefix(opens)?.iter().take(6).take_while(|b| b.is_ascii_digit()).count();
    Some(&rest[..opens.len() + if version < 5 { 0 } else { version }])
}

/// Whether a [`version_mark`] is for a version no server will come to. mariadb-dump opens every
/// dump with one, `/*M!999999\- enable the sandbox mode */`, which its client reads.
pub fn runs_nowhere(mark: &[u8]) -> bool {
    mark.ends_with(b"!999999")
}

/// Where a version comment ends, from just after its mark, on a server that skips it: at the
/// first `*/`, a comment inside it aside, whatever is quoted before that.
fn skipped_end(bytes: &[u8], from: usize) -> usize {
    let mut i = from;
    while i + 1 < bytes.len() {
        match &bytes[i..i + 2] {
            b"/*" => i = block_comment_end(bytes, i, false),
            b"*/" => return i + 2,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Which end of a version comment ([`version_mark`]) a token is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    Opens,
    Closes,
}

fn edge(sql: &str, t: &Token, dialect: Dialect) -> Option<Edge> {
    if t.kind != Kind::Comment || !dialect.version_comments() {
        return None;
    }
    let text = sql[t.range.clone()].as_bytes();
    if text == b"*/" {
        return Some(Edge::Closes);
    }
    (version_mark(text) == Some(text) && !runs_nowhere(text)).then_some(Edge::Opens)
}

/// Whether there's a comment in it that MySQL may run what's in.
pub fn has_version_comments(sql: &str, dialect: Dialect) -> bool {
    dialect.version_comments() && tokens(sql, dialect).iter().any(|t| edge(sql, t, dialect).is_some())
}

/// Whether a version comment in it ends in one place on a server that runs it and in another on
/// one that skips it, as `/*!99999 ' */ DROP TABLE a /* ' */` does: what the rest of the statement
/// is depends on the server then.
pub fn reads_two_ways(sql: &str, dialect: Dialect) -> bool {
    if !dialect.version_comments() {
        return false;
    }
    let mut skipped = None;
    let tokens = tokens(sql, dialect);
    let mut edges = tokens.iter().filter_map(|t| Some((edge(sql, t, dialect)?, t.range.end)));
    let differs = edges.any(|(edge, end)| match edge {
        // One in another: the server takes the first end for both.
        Edge::Opens => skipped.replace(skipped_end(sql.as_bytes(), end)).is_some(),
        Edge::Closes => skipped.take() != Some(end),
    });
    differs || skipped.is_some()
}

/// A token of code: not a space or a comment.
pub struct Code {
    pub token: Token,
    /// The version comment it's in, counted from the first, if it's in one: a server older than
    /// its version, or not of its make, runs the statement without it.
    pub within: Option<usize>,
}

impl Code {
    pub fn is_word(&self) -> bool {
        matches!(self.token.kind, Kind::Keyword | Kind::Word)
    }
}

/// The code in `sql`, in order.
pub fn code(sql: &str, dialect: Dialect) -> Vec<Code> {
    let (mut opened, mut within) = (0, None);
    let mut found = Vec::new();
    for token in tokens(sql, dialect) {
        match edge(sql, &token, dialect) {
            Some(Edge::Opens) => {
                within = Some(opened);
                opened += 1;
            }
            Some(Edge::Closes) => within = None,
            None if matches!(token.kind, Kind::Space | Kind::Comment) => {}
            None => found.push(Code { token, within }),
        }
    }
    found
}

/// The words a statement may start with, each as written. There's one, or none, but where
/// version comments come before it: each may be run or not, so the first in each counts too.
pub fn first_words(statement: &str, dialect: Dialect) -> Vec<&str> {
    let mut found = Vec::new();
    let mut seen = None;
    for code in code(statement, dialect) {
        if !code.is_word() {
            // A value where the first word would be: nothing after it starts the statement.
            if code.within.is_none() && !found.is_empty() && code.token.kind != Kind::Punct {
                break;
            }
            continue;
        }
        if code.within.is_some() && code.within == seen {
            continue;
        }
        seen = code.within;
        found.push(&statement[code.token.range]);
        if seen.is_none() {
            break;
        }
    }
    found
}

/// The end of a quoted run starting at `from`: a doubled quote stays inside,
/// and so, where `backslash` is set, does any character after a backslash.
fn string_end(bytes: &[u8], from: usize, quote: u8, backslash: bool) -> usize {
    let mut i = from + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if backslash => i += 2,
            b if b == quote && bytes.get(i + 1) == Some(&quote) => i += 2,
            b if b == quote => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

fn char_at(sql: &str, i: usize) -> Option<char> {
    sql[i..].chars().next()
}

/// Whether a bare name can start with it. Beyond ASCII every database takes anything, a
/// dash or a euro sign too (tried on each, 24 Dec 2026): read otherwise, a `$$` after one
/// would seem to open a string, and hide what follows.
fn starts_name(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()
}

fn word_end(sql: &str, from: usize, dialect: Dialect) -> usize {
    sql[from..]
        .char_indices()
        .find(|&(_, c)| !(starts_name(c) || c.is_ascii_digit() || c == '$') || dialect.spaces(Some(c)))
        .map_or(sql.len(), |(n, _)| from + n)
}

/// `$$` or `$tag$` at the start of `rest`.
fn dollar_tag(rest: &str) -> Option<&str> {
    let body = &rest[1..];
    let len = body.find('$')?;
    let tag = &body[..len];
    let valid = tag.is_empty()
        || (tag.chars().all(|c| starts_name(c) || c.is_ascii_digit())
            && !tag.starts_with(|c: char| c.is_ascii_digit()));
    valid.then(|| &rest[..len + 2])
}

/// The statement around a byte offset: the text between the semicolons on
/// either side, trimmed, without its semicolon. In empty space after a
/// statement, that statement is the one.
pub fn statement_at(sql: &str, cursor: usize, dialect: Dialect) -> Range<usize> {
    Outline::new(sql, dialect).statement_at(cursor)
}

/// A script's statements, found once, to look up as the cursor moves.
pub struct Outline {
    /// Each piece up to what ends it, trimmed, with its `;`; and its code,
    /// from its first token to its last, without comments around it. A
    /// `DELIMITER` line is a piece without code.
    pieces: Vec<(Range<usize>, Option<Range<usize>>)>,
    /// How long what ends each piece is: 1 for a `;`, 2 for a `$$`, 0 where nothing does.
    ended: Vec<usize>,
}

/// What a statement is, by its first word, to a `;` in it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Starts {
    /// A CREATE, which may have a body.
    Create,
    /// One of [`WITHOUT_BODY`].
    Plain,
    Other,
}

/// Statements with no body for a `;` to be in: one ends them after `DELIMITER $$` too, as the
/// server takes several at once from its client there. `DROP PROCEDURE IF EXISTS p;` often
/// comes before the CREATE that's up to the `$$`.
#[rustfmt::skip]
const WITHOUT_BODY: &[&str] = &[
    "ANALYZE", "CALL", "COMMIT", "DEALLOCATE", "DELETE", "DESC", "DESCRIBE", "DO", "DROP", "EXECUTE",
    "EXPLAIN", "FLUSH", "GRANT", "INSERT", "LOAD", "LOCK", "OPTIMIZE", "PREPARE", "RENAME", "REPLACE",
    "REVOKE", "ROLLBACK", "SAVEPOINT", "SELECT", "SET", "SHOW", "START", "TABLE", "TRUNCATE", "UNLOCK",
    "UPDATE", "USE", "VALUES", "WITH",
];

/// Which `;` ends a statement. Inside the `BEGIN … END` body of a CREATE (a
/// MySQL routine, a MySQL or SQLite trigger, PostgreSQL's `BEGIN ATOMIC`), a
/// `;` ends one of the body's own statements, not the CREATE, so the body
/// stays whole, as a PostgreSQL `$$` body does. BEGIN and CASE open a block
/// and END closes one; END IF, END LOOP, END REPEAT and END WHILE close blocks
/// that weren't counted, so they leave it as it was.
///
/// After `DELIMITER $$` none of that has to be worked out: what may have a body goes on to the `$$`.
#[derive(Default)]
struct Ends {
    /// The statement under way; `None` before its first word.
    starts: Option<Starts>,
    depth: u32,
    /// The last word was an END that closed a block.
    after_end: bool,
    /// In a version comment, which a `;` never ends the statement in: a server is sent it
    /// whole, and takes one there only in a body.
    within: bool,
    /// A `DELIMITER` line has named something else than `;`.
    named: bool,
}

/// What a token is to the statement under way.
enum Part {
    /// A space, a comment, or a `;` that doesn't end it after `DELIMITER $$`: part of it only
    /// if there's code on both sides.
    Around,
    Code,
    /// What ends it, after it: `;`, or what a `DELIMITER` line named.
    End,
    /// A `DELIMITER` line, which ends it too, and is no part of any.
    Command,
}

impl Ends {
    /// For a script, or a part of one, where `delimiter` ends a statement as it starts.
    fn at(delimiter: &str) -> Self {
        Self { named: delimiter != SEMICOLON, ..Self::default() }
    }

    /// Takes in the next token.
    fn take(&mut self, sql: &str, t: &Token, dialect: Dialect) -> Part {
        if let Some(edge) = edge(sql, t, dialect) {
            self.within = edge == Edge::Opens;
            return Part::Code;
        }
        match t.kind {
            Kind::Space | Kind::Comment => Part::Around,
            Kind::Command => {
                let named = delimiter_line(&sql[t.range.clone()]).map_or(SEMICOLON, |(_, named)| named);
                *self = Self::at(named);
                Part::Command
            }
            Kind::Delimiter => {
                *self = Self { named: self.named, ..Self::default() };
                Part::End
            }
            Kind::Punct if &sql[t.range.clone()] == SEMICOLON => self.semicolon(),
            _ => {
                self.code(sql, t);
                Part::Code
            }
        }
    }

    fn semicolon(&mut self) -> Part {
        self.after_end = false;
        if self.within {
            return Part::Code;
        }
        let ends = if self.named { self.starts == Some(Starts::Plain) } else { self.depth == 0 };
        if ends {
            self.starts = None;
            return Part::End;
        }
        if self.named { Part::Around } else { Part::Code }
    }

    /// Takes in a token of code that's not a `;`.
    fn code(&mut self, sql: &str, t: &Token) {
        let after_end = std::mem::take(&mut self.after_end);
        if !matches!(t.kind, Kind::Keyword | Kind::Word) {
            return;
        }
        let is = |w: &str| sql[t.range.clone()].eq_ignore_ascii_case(w);
        // Another first word may be one the server skips, with the CREATE after it.
        if self.starts.is_none() && (is("CREATE") || !self.within) {
            self.starts = Some(if is("CREATE") {
                Starts::Create
            } else if WITHOUT_BODY.iter().any(|w| is(w)) {
                Starts::Plain
            } else {
                Starts::Other
            });
        }
        let create = self.starts == Some(Starts::Create);
        // END IF and the like close nothing that was counted: the END is taken back.
        let closes_uncounted = after_end && (is("IF") || is("LOOP") || is("REPEAT") || is("WHILE"));
        let opens = is("BEGIN") || (is("CASE") && !after_end);
        if create && (closes_uncounted || opens) {
            self.depth += 1;
        } else if create && is("END") && self.depth > 0 {
            self.depth -= 1;
            self.after_end = true;
        }
    }
}

impl Outline {
    pub fn new(sql: &str, dialect: Dialect) -> Self {
        let (mut pieces, mut ended) = (Vec::new(), Vec::new());
        let mut from = 0;
        let mut code: Option<Range<usize>> = None;
        let mut ends = Ends::default();
        let mut close = |to: usize, code: Option<Range<usize>>, end: usize| {
            pieces.push((trim(sql, from..to), code));
            ended.push(end);
            from = to;
        };
        for t in script_tokens(sql, dialect) {
            match ends.take(sql, &t, dialect) {
                Part::Around => {}
                Part::End => close(t.range.end, code.take(), t.range.len()),
                Part::Code => code.get_or_insert(t.range.clone()).end = t.range.end,
                Part::Command => {
                    // One that nothing ended before the line.
                    if code.is_some() {
                        close(t.range.start, code.take(), 0);
                    }
                    close(t.range.end, None, 0);
                }
            }
        }
        close(sql.len(), code, 0);
        Self { pieces, ended }
    }

    /// The index of the piece the cursor is in: the one it's inside or just
    /// after (a cursor right after `;` belongs to that statement), or, on
    /// the empty space after the last statement, the last one before it.
    fn index_at(&self, cursor: usize) -> usize {
        let pieces = &self.pieces;
        let here = pieces.iter().position(|(r, _)| cursor <= r.end.max(r.start)).unwrap_or(pieces.len() - 1);
        let mut index = here;
        while index > 0 && pieces[index].0.is_empty() {
            index -= 1;
        }
        if pieces[index].0.is_empty() { here } else { index }
    }

    /// The statement under the cursor, without what ends it.
    pub fn statement_at(&self, cursor: usize) -> Range<usize> {
        let index = self.index_at(cursor);
        let range = self.pieces[index].0.clone();
        range.start..range.end - self.ended[index]
    }

    /// The code of the statement under the cursor: what Run current runs.
    pub fn code_at(&self, cursor: usize) -> Option<Range<usize>> {
        self.pieces[self.index_at(cursor)].1.clone()
    }
}

fn trim(sql: &str, range: Range<usize>) -> Range<usize> {
    let text = &sql[range.clone()];
    let start = range.start + (text.len() - text.trim_start().len());
    let end = range.end - (text.len() - text.trim_end().len());
    start..end.max(start)
}

/// Whether running this statement would change data or schema. In a version comment that some
/// servers run and others skip, it's a write if it is on either; and one that
/// [holds several](holds_several) is taken for one, whatever they are.
pub fn is_write(statement: &str, dialect: Dialect) -> bool {
    let firsts = first_words(statement, dialect);
    if firsts.iter().any(|first| starts_a_write(first, dialect))
        || reads_two_ways(statement, dialect)
        || holds_several(statement, dialect)
        || wrapped(statement, dialect).is_some_and(|run| is_write(run, dialect))
    {
        return true;
    }
    // WITH ... DELETE / UPDATE / INSERT, and SELECT ... INTO
    let has = |words: &[&str]| {
        code(statement, dialect)
            .iter()
            .any(|c| c.is_word() && one_of(words, &statement[c.token.range.clone()]))
    };
    let starts = |words: &[&str]| firsts.iter().any(|first| one_of(words, first));
    starts(&["WITH"]) && has(&["DELETE", "UPDATE", "INSERT", "MERGE"])
        || dialect.select_into_makes_table() && starts(&["SELECT", "WITH"]) && has(&["INTO"])
}

fn one_of(words: &[&str], word: &str) -> bool {
    words.iter().any(|w| w.eq_ignore_ascii_case(word))
}

fn starts_a_write(first: &str, dialect: Dialect) -> bool {
    let its_own: &[&str] = match dialect {
        // RESTORE brings tables back from a backup, and KILL stops others' changes half way.
        Dialect::Clickhouse => {
            &["ATTACH", "DETACH", "EXCHANGE", "KILL", "MOVE", "OPTIMIZE", "RESTORE", "SYSTEM", "UNDROP"]
        }
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => &[],
    };
    one_of(WRITES, first)
        || one_of(its_own, first)
        || dialect.loads_data() && first.eq_ignore_ascii_case("LOAD")
}

/// The statement that another runs: what's in an EXPLAIN ANALYZE, which tells how it went, or in
/// MariaDB's `ANALYZE …` or `SET STATEMENT … FOR …`. A DELETE in one deletes. MySQL's own
/// EXPLAIN ANALYZE only makes as if (8.4), and is taken for the others' all the same.
pub fn wrapped(statement: &str, dialect: Dialect) -> Option<&str> {
    const READS: &[&str] = &["SELECT", "WITH", "VALUES", "TABLE", "FROM"];
    let starts = |words: &[&str]| first_words(statement, dialect).iter().any(|w| one_of(words, w));
    let explains = starts(&["EXPLAIN", "DESCRIBE", "DESC"]);
    let analyzes = dialect.runs_wrapped() && starts(&["ANALYZE"]);
    let sets = dialect.runs_wrapped() && starts(&["SET"]);
    if !explains && !analyzes && !sets {
        return None;
    }
    // What says it's run: options come after it, and none is a word that starts a statement.
    let says: &[&str] = if sets { &["STATEMENT"] } else { &["ANALYZE", "ANALYSE"] };
    let mut runs = false;
    for c in code(statement, dialect).iter().filter(|c| c.is_word()) {
        let word = &statement[c.token.range.clone()];
        let rest = &statement[c.token.range.start..];
        if one_of(says, word) {
            runs = true;
        } else if one_of(READS, word) || starts_a_write(word, dialect) {
            // A server may skip this one, and run what's after it.
            if c.within.is_some() && !is_write(rest, dialect) {
                continue;
            }
            // ANALYZE TABLE gathers statistics.
            let gathers = analyzes && word.eq_ignore_ascii_case("TABLE");
            return (runs && !gathers).then_some(rest);
        }
    }
    None
}

/// 1-based line and column of a byte offset, counting columns in characters.
pub fn line_col(text: &str, offset: usize) -> (usize, usize) {
    let before = &text[..offset.min(text.len())];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    (line, column)
}

/// Every statement in the script `sql`, in order: each from its first token of
/// code to its last, so comments before it and the `;` after it are left out.
/// Pieces with no code (`;;`, a comment on its own, a `DELIMITER` line) are skipped.
pub fn statements(sql: &str, dialect: Dialect) -> Vec<Range<usize>> {
    split(sql, script_tokens(sql, dialect), Ends::default(), dialect)
}

/// The statements in `part` of the script `sql`: a selection, or the statement under the
/// cursor. It's read on its own, but for what a `DELIMITER` line before it says ends one.
pub fn statements_in(sql: &str, part: Range<usize>, dialect: Dialect) -> Vec<Range<usize>> {
    let delimiter = script_tokens(sql, dialect)
        .into_iter()
        .take_while(|t| t.range.end <= part.start)
        .filter(|t| t.kind == Kind::Command)
        .last()
        .and_then(|t| Some(delimiter_line(&sql[t.range])?.1))
        .unwrap_or(SEMICOLON);
    let text = &sql[part.clone()];
    split(text, lex(text, dialect, Some(delimiter)), Ends::at(delimiter), dialect)
        .into_iter()
        .map(|r| r.start + part.start..r.end + part.start)
        .collect()
}

fn split(sql: &str, tokens: Vec<Token>, mut ends: Ends, dialect: Dialect) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut current: Option<Range<usize>> = None;
    for t in tokens {
        match ends.take(sql, &t, dialect) {
            Part::Around => {}
            Part::End | Part::Command => found.extend(current.take()),
            Part::Code => current.get_or_insert(t.range.clone()).end = t.range.end,
        }
    }
    found.extend(current);
    found
}

/// Whether a server is sent more than one statement in it, or one with statements of its own:
/// what's up to the `$$` after a `DELIMITER $$` goes as it is, `BEGIN NOT ATOMIC … END` say.
///
/// ClickHouse joins them by `PARALLEL WITH`: `SET x = 1 PARALLEL WITH DROP TABLE t` drops it (tried
/// 29 Dec 2026). None of them gives rows, so there's no query to be told from.
fn holds_several(statement: &str, dialect: Dialect) -> bool {
    let parallel = || {
        let code = code(statement, dialect);
        let is =
            |c: &Code, word: &str| c.is_word() && statement[c.token.range.clone()].eq_ignore_ascii_case(word);
        code.windows(2).any(|two| is(&two[0], "PARALLEL") && is(&two[1], "WITH"))
    };
    match dialect {
        Dialect::Clickhouse => parallel(),
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => {
            dialect.delimiter_lines()
                && split(statement, tokens(statement, dialect), Ends::default(), dialect).len() > 1
        }
    }
}

/// Whether it's one of ClickHouse's ALTER TABLEs that change rows and leave the table's columns as
/// they are: `UPDATE …`, `DELETE …`, and those that take whole partitions out or put them in.
pub fn alters_rows(statement: &str, dialect: Dialect) -> bool {
    const WHOLE: [&str; 8] = ["DROP", "DETACH", "ATTACH", "REPLACE", "MOVE", "CLEAR", "FETCH", "FORGET"];
    match dialect {
        Dialect::Clickhouse => {}
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => return false,
    }
    let code = code(statement, dialect);
    let text = |at: usize| code.get(at).map_or("", |c| &statement[c.token.range.clone()]);
    let is = |at: usize, any: &[&str]| any.iter().any(|a| a.eq_ignore_ascii_case(text(at)));
    let changes_rows = |at: usize| {
        let named = if is(at + 1, &["DETACHED"]) { at + 2 } else { at + 1 };
        is(at, &["UPDATE", "DELETE"]) || (is(at, &WHOLE) && is(named, &["PARTITION", "PART"]))
    };
    if !is(0, &["ALTER"]) || !is(1, &["TABLE"]) {
        return false;
    }
    // The table's name: `t`, `d.t`, and `ON CLUSTER c`.
    let mut first = if text(3) == "." { 5 } else { 3 };
    if is(first, &["ON"]) && is(first + 1, &["CLUSTER"]) {
        first += 3;
    }
    // Several, with commas between them; an UPDATE has its own between what it sets.
    let mut depth = 0;
    let mut only_rows = changes_rows(first);
    for at in first..code.len() {
        match text(at) {
            "(" => depth += 1,
            ")" => depth -= 1,
            "," if depth == 0 && !matches!(text(at + 2), "=" | ".") => only_rows &= changes_rows(at + 1),
            _ => {}
        }
    }
    only_rows
}

/// What a row limit does to a statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Limited {
    /// A query without a limit of its own: here it is with `LIMIT n` added.
    Added(String),
    /// The query limits itself (LIMIT or FETCH), so it runs as written.
    Own,
    /// Not a query a LIMIT can be added to: a write, SHOW, EXPLAIN, a SELECT
    /// that locks rows or selects INTO something, several joined by UNION on
    /// ClickHouse.
    No,
}

/// Adds `LIMIT n` to a SELECT (or WITH ... SELECT) that has no LIMIT or
/// FETCH of its own at the top level. The LIMIT goes on a line of its own,
/// so a trailing `--` comment can't swallow it.
pub fn limit(statement: &str, n: usize, dialect: Dialect) -> Limited {
    if is_write(statement, dialect) {
        return Limited::No;
    }
    match dialect {
        Dialect::Clickhouse => return clickhouse_limit(statement, n),
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => {}
    }
    let mut depth = 0;
    let mut first = None;
    for c in code(statement, dialect) {
        let text = &statement[c.token.range.clone()];
        match c.token.kind {
            Kind::Punct if text == "(" => depth += 1,
            Kind::Punct if text == ")" => depth -= 1,
            Kind::Keyword | Kind::Word => {
                let word = text.to_ascii_uppercase();
                let top = depth == 0;
                if first.is_none() {
                    first = Some(word.clone());
                    // A server that skips the query would be sent the LIMIT alone.
                    if c.within.is_some() {
                        return Limited::No;
                    }
                }
                if top && (word == "LIMIT" || word == "FETCH") {
                    // One in a version comment may be skipped, and another after it refused.
                    return if c.within.is_some() { Limited::No } else { Limited::Own };
                }
                // A LIMIT can't simply follow these (MySQL wants it before them).
                if top && ["FOR", "INTO", "LOCK"].contains(&word.as_str()) {
                    return Limited::No;
                }
            }
            _ => {}
        }
    }
    match first.as_deref() {
        Some("SELECT" | "WITH") => Limited::Added(format!("{statement}\nLIMIT {n}")),
        Some("FROM") if dialect.from_first() => Limited::Added(format!("{statement}\nLIMIT {n}")),
        _ => Limited::No,
    }
}

/// As [`limit`], in ClickHouse's order: a query's `OFFSET`, `SETTINGS` and `FORMAT` come after its
/// LIMIT, so it goes in before them. At the end of SELECTs joined by UNION it would limit only the
/// last of them, and after one in brackets it's refused, so those get none. `LIMIT 1 BY user` is no
/// limit of the query's own: it's how many rows each user gets (all tried on 26.3 and 26.12, 29 Dec
/// 2026).
fn clickhouse_limit(statement: &str, n: usize) -> Limited {
    const JOINS: [&str; 3] = ["UNION", "INTERSECT", "EXCEPT"];
    let code = code(statement, Dialect::Clickhouse);
    let text = |at: usize| code.get(at).map_or("", |c| &statement[c.token.range.clone()]);
    let word = |at: usize| code.get(at).is_some_and(Code::is_word);
    let is = |at: usize, any: &[&str]| word(at) && any.iter().any(|a| a.eq_ignore_ascii_case(text(at)));
    if !is(0, &["SELECT", "WITH", "FROM"]) {
        return Limited::No;
    }
    // `* EXCEPT (a, b)` leaves columns out, and joins nothing.
    let joins = |at: usize| {
        let next = (at + 1..code.len()).find(|next| text(*next) != "(");
        is(at, &JOINS[..2])
            || (is(at, &JOINS[2..])
                && next.is_some_and(|next| is(next, &["SELECT", "WITH", "FROM", "ALL", "DISTINCT"])))
    };
    // Where the BY of a `LIMIT 1 BY user` is.
    let by = |at: usize| {
        let ends =
            |at: &usize| is(*at, &["BY", "LIMIT", "FETCH", "WITH", "SETTINGS", "FORMAT"]) || joins(*at);
        (at + 1..code.len()).find(ends).filter(|at| is(*at, &["BY"]))
    };
    let (mut depth, mut at) = (0, 0);
    // Whether every SELECT before this one has a limit of its own, and whether this one has.
    let (mut before, mut own) = (None, false);
    let (mut place, mut in_rows) = (None, false);
    while at < code.len() {
        match text(at) {
            "(" => depth += 1,
            ")" => depth -= 1,
            _ if depth > 0 => {}
            _ if joins(at) => {
                before = Some(own && before.unwrap_or(true));
                own = false;
            }
            // A setting can be called that too.
            _ if is(at, &["LIMIT"]) && text(at + 1) != "=" => match by(at) {
                Some(by) => at = by,
                None => own = true,
            },
            _ if is(at, &["FETCH"]) => own = true,
            _ if is(at, &["INTO"]) && !own => return Limited::No,
            _ if is(at, &["OFFSET"]) && code.get(at + 1).is_some_and(|c| c.token.kind == Kind::Number) => {
                place = place.or(Some(at));
                // `OFFSET 3 ROWS` takes a FETCH, not a LIMIT.
                in_rows |= is(at + 2, &["ROW", "ROWS"]);
            }
            _ if is(at, &["SETTINGS"]) && word(at + 1) && text(at + 2) == "=" => place = place.or(Some(at)),
            _ if is(at, &["FORMAT"])
                && word(at + 1)
                && (at + 2 == code.len() || is(at + 2, &["SETTINGS"])) =>
            {
                place = place.or(Some(at));
            }
            _ => {}
        }
        at += 1;
    }
    match (before, own) {
        (None | Some(true), true) => Limited::Own,
        (Some(_), _) => Limited::No,
        (None, false) if in_rows => Limited::No,
        (None, false) => Limited::Added(match place {
            Some(at) => {
                let (query, rest) = statement.split_at(code[at].token.range.start);
                format!("{query}LIMIT {n}\n{rest}")
            }
            None => format!("{statement}\nLIMIT {n}"),
        }),
    }
}

/// Where in `statement` the byte at `at` of `sent` is: that's `statement` with a LIMIT put in it by
/// [`limit`], or as it is.
pub fn place_in(statement: &str, sent: &str, at: usize) -> usize {
    let same = statement.bytes().zip(sent.bytes()).take_while(|(a, b)| a == b).count();
    if at <= same { at } else { at.saturating_sub(sent.len().saturating_sub(statement.len())).max(same) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(sql: &str, dialect: Dialect) -> Vec<(Kind, &str)> {
        tokens(sql, dialect)
            .into_iter()
            .filter(|t| t.kind != Kind::Space)
            .map(|t| (t.kind, &sql[t.range]))
            .collect()
    }

    #[test]
    fn tokens_cover_strings_comments_and_quotes() {
        assert_eq!(
            kinds("select 'it''s' as \"Name\", 3.5e2 -- trailing\nfrom t /* block */;", Dialect::Postgres),
            [
                (Kind::Keyword, "select"),
                (Kind::Str, "'it''s'"),
                (Kind::Keyword, "as"),
                (Kind::Quoted, "\"Name\""),
                (Kind::Punct, ","),
                (Kind::Number, "3.5e2"),
                (Kind::Comment, "-- trailing"),
                (Kind::Keyword, "from"),
                (Kind::Word, "t"),
                (Kind::Comment, "/* block */"),
                (Kind::Punct, ";"),
            ]
        );
    }

    fn texts(sql: &str, dialect: Dialect) -> Vec<&str> {
        statements(sql, dialect).into_iter().map(|r| &sql[r]).collect()
    }

    #[test]
    fn a_begin_end_body_stays_one_statement() {
        // A MySQL function, with a CASE expression ending in a bare END inside it.
        let mysql = "DROP FUNCTION IF EXISTS f;\nCREATE FUNCTION f(a INT) RETURNS INT\nBEGIN\n  \
                     DECLARE b INT;\n  SET b = CASE a WHEN 1 THEN 10 ELSE 0 END;\n  RETURN b;\nEND;\nSELECT f(1);";
        let found = texts(mysql, Dialect::Mysql);
        assert_eq!(found.len(), 3, "{found:#?}");
        assert!(found[1].starts_with("CREATE FUNCTION") && found[1].ends_with("END"), "{}", found[1]);
        // END IF, END LOOP and labels close nothing that was counted.
        let procedure = "CREATE PROCEDURE p()\nBEGIN\n  IF 1 THEN SELECT 1; END IF;\n  l: LOOP LEAVE l; END LOOP l;\n  \
                         CASE WHEN 1 THEN SELECT 2; END CASE;\nEND;\nSELECT 3";
        assert_eq!(texts(procedure, Dialect::Mysql).len(), 2);
        // SQLite's triggers and PostgreSQL's BEGIN ATOMIC bodies too.
        let trigger =
            "CREATE TRIGGER t AFTER INSERT ON a BEGIN UPDATE a SET n = 1; DELETE FROM b; END; SELECT 1";
        assert_eq!(
            texts(trigger, Dialect::Sqlite),
            ["CREATE TRIGGER t AFTER INSERT ON a BEGIN UPDATE a SET n = 1; DELETE FROM b; END", "SELECT 1"]
        );
        let atomic =
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1; SELECT 2; END; SELECT f()";
        assert_eq!(texts(atomic, Dialect::Postgres).len(), 2);
        // A transaction's BEGIN isn't a body: its statements stay apart.
        assert_eq!(texts("BEGIN; UPDATE t SET a = 1; COMMIT;", Dialect::Mysql).len(), 3);
        // The statement under the cursor is the whole CREATE, from inside its body.
        let inside = mysql.find("RETURN b").unwrap();
        let at = statement_at(mysql, inside, Dialect::Mysql);
        assert!(mysql[at].starts_with("CREATE FUNCTION"));
    }

    #[test]
    fn postgres_escape_strings_dollar_bodies_and_nested_comments() {
        assert_eq!(
            kinds("select E'a\\'b', $1, $fn$ body; 'x' $fn$ /* a /* b */ c */", Dialect::Postgres),
            [
                (Kind::Keyword, "select"),
                (Kind::Str, "E'a\\'b'"),
                (Kind::Punct, ","),
                (Kind::Word, "$1"),
                (Kind::Punct, ","),
                (Kind::Str, "$fn$ body; 'x' $fn$"),
                (Kind::Comment, "/* a /* b */ c */"),
            ]
        );
        // Outside E'...', a backslash is just a character.
        assert_eq!(
            kinds(r"select 'C:\'", Dialect::Postgres),
            [(Kind::Keyword, "select"), (Kind::Str, r"'C:\'")]
        );
    }

    /// Tried on each server, 24 Dec 2026: what's after the return runs on PostgreSQL and
    /// DuckDB, so it's read as SQL there and not as a comment.
    #[test]
    fn a_lone_return_ends_a_comment_where_the_database_says_so() {
        let sql = "select 1 -- a\r; delete from t";
        for (dialect, count) in
            [(Dialect::Postgres, 2), (Dialect::Duckdb, 2), (Dialect::Mysql, 1), (Dialect::Sqlite, 1)]
        {
            assert_eq!(statements(sql, dialect).len(), count, "{dialect:?}");
        }
        assert_eq!(kinds("-- a\r\n1", Dialect::Postgres), [(Kind::Comment, "-- a"), (Kind::Number, "1")]);
    }

    /// `a€$$` is a name, so what's after its `;` is a statement, not the inside of a string.
    #[test]
    fn a_name_takes_any_letter_beyond_ascii() {
        for dialect in [Dialect::Postgres, Dialect::Duckdb] {
            for name in ["€$$", "a—$$", "日本$$", "😀$x$", "\u{2028}$$"] {
                let sql = format!("select 1 as {name}; delete from t; select 2 as {name}");
                assert_eq!(statements(&sql, dialect).len(), 3, "{dialect:?}: {sql}");
            }
            let tagged = "select $€$; ' $€$; delete from t --'";
            assert_eq!(statements(tagged, dialect).len(), 2, "{dialect:?}");
        }
        // DuckDB has some of them for spaces, as pasted from a web page; elsewhere they're
        // letters like the others.
        let pasted = "select\u{a0}1;\u{a0}";
        assert_eq!(statements(pasted, Dialect::Duckdb).len(), 1);
        let kinds_of = |d| kinds("select\u{a0}1", d).len();
        assert_eq!((kinds_of(Dialect::Duckdb), kinds_of(Dialect::Postgres)), (2, 1));
    }

    #[test]
    fn mysql_backslashes_double_quoted_strings_and_hash_comments() {
        assert_eq!(
            kinds("select 'it\\'s', \"text\", `col` # note\n--not a comment", Dialect::Mysql),
            [
                (Kind::Keyword, "select"),
                (Kind::Str, "'it\\'s'"),
                (Kind::Punct, ","),
                (Kind::Str, "\"text\""),
                (Kind::Punct, ","),
                (Kind::Quoted, "`col`"),
                (Kind::Comment, "# note"),
                (Kind::Punct, "-"),
                (Kind::Punct, "-"),
                (Kind::Keyword, "not"),
                (Kind::Word, "a"),
                (Kind::Word, "comment"),
            ]
        );
    }

    #[test]
    fn sqlite_brackets_quote_names() {
        assert_eq!(
            kinds("select [my col] from t", Dialect::Sqlite),
            [
                (Kind::Keyword, "select"),
                (Kind::Quoted, "[my col]"),
                (Kind::Keyword, "from"),
                (Kind::Word, "t")
            ]
        );
    }

    #[test]
    fn unterminated_input_runs_to_the_end_without_panicking() {
        for dialect in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite] {
            assert_eq!(kinds("select 'oops", dialect).last(), Some(&(Kind::Str, "'oops")));
            assert_eq!(kinds("x /* open", dialect).last(), Some(&(Kind::Comment, "/* open")));
            assert_eq!(
                kinds("ß é ünïcode", dialect),
                [(Kind::Word, "ß"), (Kind::Word, "é"), (Kind::Word, "ünïcode")]
            );
        }
    }

    #[test]
    fn the_statement_under_the_cursor_ignores_semicolons_in_strings() {
        let sql = "select 1;\n\nselect ';' as semi;\nselect 3";
        let at = |cursor| &sql[statement_at(sql, cursor, Dialect::Postgres)];
        assert_eq!(at(3), "select 1");
        assert_eq!(at(9), "select 1"); // just after the first semicolon
        assert_eq!(at(14), "select ';' as semi");
        assert_eq!(at(sql.len()), "select 3");
    }

    #[test]
    fn a_mysql_escaped_quote_doesnt_split_the_statement() {
        let sql = "select 'it\\';s'; select 2";
        assert_eq!(&sql[statement_at(sql, 3, Dialect::Mysql)], "select 'it\\';s'");
        // Read as PostgreSQL, the same text splits differently.
        assert_eq!(&sql[statement_at(sql, 3, Dialect::Postgres)], "select 'it\\'");
    }

    #[test]
    fn writes_are_recognised() {
        let d = Dialect::Postgres;
        assert!(is_write("UPDATE t SET a = 1", d));
        assert!(is_write("  -- note\n delete from t", d));
        assert!(is_write("with gone as (delete from t returning *) select * from gone", d));
        assert!(!is_write("select * from t", d));
        assert!(!is_write("with x as (select 1) select * from x", d));
        assert!(!is_write("-- update nothing\nselect 1", d));
        assert!(!is_write("# update nothing\nselect 1", Dialect::Mysql));
        // PostgreSQL's makes a table of what it reads.
        for makes in [
            "SELECT * INTO b FROM a",
            "(select 1 as a into temp b)",
            "WITH x AS (SELECT 1) SELECT * INTO b FROM x",
        ] {
            assert!(is_write(makes, d), "{makes}");
        }
        assert!(!is_write("SELECT count(*) INTO @n FROM a", Dialect::Mysql));
        // What was prepared isn't known from its name, and may write.
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse] {
            assert!(is_write("execute gone (1)", d), "{d:?}");
            assert!(!is_write("prepare gone from 'delete from t'", d), "{d:?}: it isn't run yet");
            // MySQL's fills a table; the others' brings in an extension.
            for load in
                ["load data infile 'a.csv' into table t", "LOAD XML INFILE 'a' INTO TABLE t", "LOAD 'json'"]
            {
                assert_eq!(is_write(load, d), d == Dialect::Mysql, "{d:?}: {load}");
            }
        }
        assert!(is_write("/*!50000 LOAD DATA INFILE 'a' INTO TABLE t */", Dialect::Mysql));
    }

    /// What's explained with ANALYZE is run: tried on all but SQLite, 27 Dec 2026.
    #[test]
    fn explaining_a_write_with_analyze_is_a_write() {
        let (pg, my, duck) = (Dialect::Postgres, Dialect::Mysql, Dialect::Duckdb);
        for (sql, d) in [
            ("EXPLAIN ANALYZE DELETE FROM t", pg),
            ("explain analyse verbose delete from t", pg),
            ("EXPLAIN (VERBOSE, ANALYZE) DELETE FROM t", pg),
            ("EXPLAIN (ANALYZE, FORMAT JSON) UPDATE t SET a = 1", pg),
            ("EXPLAIN ANALYZE WITH g AS (DELETE FROM t RETURNING *) SELECT * FROM g", pg),
            ("EXPLAIN ANALYZE EXECUTE gone", pg),
            ("EXPLAIN ANALYZE CREATE TABLE a AS SELECT 1", pg),
            ("EXPLAIN ANALYZE DELETE FROM t", duck),
            ("EXPLAIN (ANALYZE) INSERT INTO t VALUES (1)", duck),
            ("ANALYZE DELETE FROM t", my),
            ("ANALYZE FORMAT=JSON REPLACE INTO t VALUES (1)", my),
            ("/*M!100100 ANALYZE */ DELETE FROM t", my),
            ("ANALYZE /*!50000 DELETE */ FROM t", my),
            ("/*!99999 SELECT */ ANALYZE DELETE FROM t", my),
            ("SET STATEMENT max_statement_time=5, sort_buffer_size=DEFAULT FOR DELETE FROM t", my),
            // MySQL deletes nothing here, but it's asked about like the others.
            ("DESC ANALYZE FORMAT=TREE DELETE a FROM a JOIN b ON a.id = b.id", my),
        ] {
            assert!(is_write(sql, d), "{d:?}: {sql}");
        }
        for (sql, d) in [
            // Only a plan.
            ("EXPLAIN DELETE FROM t", pg),
            ("EXPLAIN (VERBOSE) DELETE FROM t", pg),
            ("EXPLAIN QUERY PLAN DELETE FROM t", Dialect::Sqlite),
            ("DESC DELETE FROM t", my),
            // Run, and it only reads.
            ("EXPLAIN ANALYZE SELECT replace(a, 'b', 'c') FROM t FOR UPDATE", pg),
            ("EXPLAIN (ANALYZE, BUFFERS) (SELECT comment FROM t)", pg),
            ("EXPLAIN ANALYZE FROM t", duck),
            ("EXPLAIN ANALYZE FORMAT=TREE SELECT 1", my),
            ("EXPLAIN ANALYZE TABLE t", my),
            ("ANALYZE SELECT * FROM t", my),
            ("SET STATEMENT max_statement_time=5 FOR SELECT * FROM t", my),
            ("SET @call = 1", my),
            // Gathers statistics, whatever the table's called.
            ("ANALYZE", pg),
            ("ANALYZE comment", pg),
            ("ANALYZE VERBOSE call", pg),
            ("ANALYZE TABLE t", my),
            ("ANALYZE LOCAL TABLE t PERSISTENT FOR ALL", my),
            ("DESCRIBE comment", my),
        ] {
            assert!(!is_write(sql, d), "{d:?}: {sql}");
        }
    }

    #[test]
    fn names_are_quoted_only_when_needed() {
        assert_eq!(Dialect::Postgres.identifier("orders"), "orders");
        assert_eq!(Dialect::Postgres.identifier("Orders"), "\"Orders\"");
        assert_eq!(Dialect::Mysql.identifier("Orders"), "Orders");
        assert_eq!(Dialect::Mysql.identifier("order"), "`order`");
        assert_eq!(Dialect::Sqlite.identifier("my col"), "\"my col\"");
    }

    #[test]
    fn line_and_column_count_characters() {
        assert_eq!(line_col("select\n  ünï x", 12), (2, 5));
    }

    #[test]
    fn a_script_splits_into_statements_without_comments_or_empties() {
        let sql = "-- check\nselect 1;\n\n;; -- nothing\nupdate t set a = ';' -- why\n;\nselect 2";
        let found: Vec<&str> = statements(sql, Dialect::Postgres).into_iter().map(|r| &sql[r]).collect();
        assert_eq!(found, ["select 1", "update t set a = ';'", "select 2"]);
    }

    #[test]
    fn a_limit_is_added_to_queries_without_one() {
        let pg = Dialect::Postgres;
        assert_eq!(limit("select * from t", 100, pg), Limited::Added("select * from t\nLIMIT 100".into()));
        // On its own line, past a trailing comment.
        assert_eq!(limit("select 1 -- one", 5, pg), Limited::Added("select 1 -- one\nLIMIT 5".into()));
        // A limit inside a subquery or CTE doesn't limit the outer query.
        assert!(matches!(limit("select * from (select 1 limit 1) x", 5, pg), Limited::Added(_)));
        assert!(matches!(limit("with a as (select 1 limit 1) select * from a", 5, pg), Limited::Added(_)));
        assert!(matches!(limit("select 1 union select 2", 5, pg), Limited::Added(_)));
    }

    #[test]
    fn queries_with_their_own_limit_run_as_written() {
        assert_eq!(limit("select * from t limit 10", 100, Dialect::Postgres), Limited::Own);
        assert_eq!(limit("select * from t LIMIT 5, 10", 100, Dialect::Mysql), Limited::Own);
        assert_eq!(limit("select * from t fetch first 3 rows only", 100, Dialect::Postgres), Limited::Own);
    }

    #[test]
    fn a_clickhouse_query_s_limit_goes_before_what_it_s_set_to() {
        let limit = |sql: &str| limit(sql, 5, Dialect::Clickhouse);
        for (sql, limited) in [
            ("select 1", "select 1\nLIMIT 5"),
            ("select 1 -- one", "select 1 -- one\nLIMIT 5"),
            ("from t select a", "from t select a\nLIMIT 5"),
            ("select 1 settings max_threads = 1", "select 1 LIMIT 5\nsettings max_threads = 1"),
            ("select 1 -- one\nSETTINGS final=1, a='x'", "select 1 -- one\nLIMIT 5\nSETTINGS final=1, a='x'"),
            ("select 1 FORMAT JSON", "select 1 LIMIT 5\nFORMAT JSON"),
            ("select 1 settings a = 1 format JSON", "select 1 LIMIT 5\nsettings a = 1 format JSON"),
            ("select 1 format JSON settings a = 1", "select 1 LIMIT 5\nformat JSON settings a = 1"),
            ("select a from t offset 3", "select a from t LIMIT 5\noffset 3"),
            ("select a from t offset 3 settings a = 1", "select a from t LIMIT 5\noffset 3 settings a = 1"),
            // A setting of that name is no LIMIT.
            ("select 1 settings limit = 9", "select 1 LIMIT 5\nsettings limit = 9"),
            // What each user gets, not how many rows there are.
            ("select a from t limit 1 by user", "select a from t limit 1 by user\nLIMIT 5"),
            (
                "select a from t limit 1 offset 1 by user, day settings a = 1",
                "select a from t limit 1 offset 1 by user, day LIMIT 5\nsettings a = 1",
            ),
            // Tables and columns of those names.
            ("select * from system.settings", "select * from system.settings\nLIMIT 5"),
            ("select settings, format from t", "select settings, format from t\nLIMIT 5"),
            ("select format('{}', a) from t", "select format('{}', a) from t\nLIMIT 5"),
            ("select a as offset from t", "select a as offset from t\nLIMIT 5"),
            ("select 1 from (select 2 settings a = 1)", "select 1 from (select 2 settings a = 1)\nLIMIT 5"),
            ("select * except (a, b) from t", "select * except (a, b) from t\nLIMIT 5"),
            ("select * except a from t", "select * except a from t\nLIMIT 5"),
        ] {
            assert_eq!(limit(sql), Limited::Added(limited.into()), "{sql}");
        }
        for sql in [
            "select 1 limit 9",
            "select 1 limit 9 settings a = 1",
            "select a from t limit 1 by user limit 9",
            "select 1 order by 1 limit 9 with ties",
            "select a from t order by a offset 3 rows fetch first 9 rows only",
            "select 1 limit 9 union all select 2 limit 9",
        ] {
            assert_eq!(limit(sql), Limited::Own, "{sql}");
        }
        // At the end of these it would be refused, or limit only the last SELECT.
        for sql in [
            "select 1 union all select 2",
            "select 1 union all select 2 limit 9",
            "select 1 limit 9 union all select 2",
            "select 1 limit 9 union all select 2 union all select 3 limit 9",
            "select 1 intersect select 1",
            "select 1 except (select 2)",
            "select 1 except distinct select 2",
            "(select 1)",
            "(select 1) union all (select 2)",
            "select a from t order by a offset 3 rows",
            "select 1 into outfile 'x'",
            "show tables",
            "explain select 1",
            "insert into t select 1",
        ] {
            assert_eq!(limit(sql), Limited::No, "{sql}");
        }
    }

    #[test]
    fn clickhouse_s_alters_of_rows_are_told_from_those_of_columns() {
        for (sql, rows) in [
            ("ALTER TABLE t UPDATE a = 1 WHERE b = 2", true),
            ("alter table d.t on cluster c update a = 1, b = f(2, 3), n.c = 4 where true", true),
            ("ALTER TABLE `my t` DELETE WHERE b IN (1, 2)", true),
            ("ALTER TABLE t UPDATE a = 1 WHERE b, DELETE WHERE c", true),
            ("ALTER TABLE t DROP PARTITION 202401", true),
            ("ALTER TABLE t DROP DETACHED PARTITION 202401", true),
            ("ALTER TABLE t DETACH PART 'all_1_1_0'", true),
            ("ALTER TABLE t MOVE PARTITION 202401 TO TABLE u", true),
            ("ALTER TABLE t ADD COLUMN a Int8", false),
            ("ALTER TABLE t DROP COLUMN partition", false),
            ("ALTER TABLE t DROP CONSTRAINT part", false),
            ("ALTER TABLE t CLEAR COLUMN a IN PARTITION 202401", false),
            ("ALTER TABLE t UPDATE a = 1 WHERE b, DROP COLUMN c", false),
            ("ALTER TABLE t MODIFY COLUMN a String, ADD INDEX i a TYPE minmax", false),
            ("ALTER TABLE t MODIFY TTL d + INTERVAL 1 DAY DELETE", false),
            ("ALTER USER u", false),
            ("DELETE FROM t WHERE a", false),
            ("ALTER", false),
        ] {
            assert_eq!(alters_rows(sql, Dialect::Clickhouse), rows, "{sql}");
            assert!(!alters_rows(sql, Dialect::Mysql), "{sql}");
        }
    }

    #[test]
    fn a_place_in_what_was_sent_is_found_in_what_was_written() {
        let written = "select 1 settings nope = 1";
        let Limited::Added(sent) = limit(written, 5, Dialect::Clickhouse) else { panic!() };
        for word in ["select", "1", "settings", "nope"] {
            let (at, there) = (written.find(word).unwrap(), sent.find(word).unwrap());
            assert_eq!(place_in(written, &sent, there), at, "{word}");
        }
        assert_eq!(place_in(written, written, 9), 9);
        // At its end, the LIMIT's own place is the end of what was written.
        let Limited::Added(sent) = limit("select 1", 5, Dialect::Postgres) else { panic!() };
        assert_eq!(place_in("select 1", &sent, 7), 7);
        assert_eq!(place_in("select 1", &sent, sent.len()), 8);
    }

    #[test]
    fn other_statements_get_no_limit() {
        let pg = Dialect::Postgres;
        for sql in [
            "update t set a = 1",
            "delete from t",
            "with gone as (delete from t returning *) select * from gone",
            "select * from t for update",
            "select * into copy from t",
            "select * from t lock in share mode",
            "show tables",
            "explain select 1",
            "values (1), (2)",
        ] {
            assert_eq!(limit(sql, 100, pg), Limited::No, "{sql}");
        }
    }

    /// The view and the trigger as mysqldump writes them, and a line of mariadb-dump's.
    const DUMPED: [&str; 3] = [
        "/*!50001 CREATE ALGORITHM=UNDEFINED */\n/*!50013 DEFINER=`me`@`%` SQL SECURITY DEFINER */\n\
         /*!50001 VIEW `v` AS select 1 AS `one` */",
        "/*!50003 CREATE*/ /*!50017 DEFINER=`me`@`%`*/ /*!50003 TRIGGER `t` BEFORE INSERT ON `a` FOR EACH ROW \
         BEGIN\n  SET NEW.a = 1; /* why */\n  IF 1 THEN SET NEW.b = ';'; END IF;\nEND */",
        "/*!40101 SET NAMES utf8mb4 */",
    ];

    /// MySQL and MariaDB run what's in `/*! … */`, so it's read as SQL, between two marks that
    /// are comments. Each way of writing one was tried on MySQL 8.4 and MariaDB 11.8, 26 Dec 2026.
    #[test]
    fn a_mysql_version_comment_is_read_as_the_sql_in_it() {
        let my = Dialect::Mysql;
        assert_eq!(
            kinds("/*!50000 SELECT*/ 'a */' /*! , \"*/\" /* why */ -- */\n*/ /*M!100100 b*/", my),
            [
                (Kind::Comment, "/*!50000"),
                (Kind::Keyword, "SELECT"),
                (Kind::Comment, "*/"),
                (Kind::Str, "'a */'"),
                (Kind::Comment, "/*!"),
                (Kind::Punct, ","),
                (Kind::Str, "\"*/\""),
                (Kind::Comment, "/* why */"),
                (Kind::Comment, "-- */"),
                (Kind::Comment, "*/"),
                (Kind::Comment, "/*M!100100"),
                (Kind::Word, "b"),
                (Kind::Comment, "*/"),
            ]
        );
        // Fewer digits than a version has are the SQL's own, and so are more.
        assert_eq!(kinds("/*!5 */", my)[1], (Kind::Number, "5"));
        assert_eq!(kinds("/*!5000001 */", my)[..2], [(Kind::Comment, "/*!500000"), (Kind::Number, "1")]);
        // What no server runs: a comment, a hint, a small m, and a version none has come to,
        // which is how mariadb-dump writes its first line.
        for comment in
            ["/* ! a */", "/*+ a */", "/*m! a */", "/*M!999999\\- enable the ' mode */", "/*!999999 a */"]
        {
            assert_eq!(kinds(comment, my), [(Kind::Comment, comment)]);
        }
        // Outside one, its end is only two signs, and in a string it isn't one.
        assert_eq!(kinds("2 */ 3", my).len(), 4);
        assert_eq!(kinds("'/*! a */'", my).len(), 1);
        // The other databases take all of it for a comment.
        for other in [Dialect::Postgres, Dialect::Sqlite, Dialect::Duckdb] {
            for sql in DUMPED.iter().chain(&["/*M!100100 b */", "/*! a */"]) {
                // A comment in a comment ends both on SQLite.
                let sql = &sql.replace("/* why */", "");
                assert!(kinds(sql, other).iter().all(|(kind, _)| *kind == Kind::Comment), "{other:?}: {sql}");
            }
        }
    }

    #[test]
    fn a_mysql_dump_s_version_comments_are_statements() {
        let my = Dialect::Mysql;
        let script = format!(
            "/*M!999999\\- enable the sandbox mode */ \n-- a dump\n\n{};\nINSERT INTO a VALUES (1);\n{};\n\
             /* only; a comment */;\n{};\nSELECT 1",
            DUMPED[2], DUMPED[0], DUMPED[1]
        );
        let found = texts(&script, my);
        assert_eq!(found, [DUMPED[2], "INSERT INTO a VALUES (1)", DUMPED[0], DUMPED[1], "SELECT 1"]);
        // The one under the cursor is whole too, from its mark, its body or its end.
        let outline = Outline::new(&script, my);
        for dumped in DUMPED {
            let at = script.find(dumped).unwrap();
            for cursor in [at, at + dumped.len() / 2, at + dumped.len() - 1, at + dumped.len() + 1] {
                let code = outline.code_at(cursor).map(|r| &script[r]);
                assert_eq!(code, Some(dumped), "at {cursor}");
            }
        }
        // A plain comment beside one stays out; one inside, or between two, is part of it.
        assert_eq!(
            texts("/* a */ /*! SELECT */ /* b */ 1 /*! ,2 */ -- c", my),
            ["/*! SELECT */ /* b */ 1 /*! ,2 */"]
        );
        // No server takes a `;` in one for its end but where a body has it, so it's sent whole
        // and refused whole, not run by halves.
        assert_eq!(texts("/*! DROP TABLE a; DROP TABLE b */; SELECT 1", my).len(), 2);
        assert_eq!(texts("/*! DROP TABLE a; DROP TABLE b", my).len(), 1);
        // A CREATE after one that may not be run keeps its body.
        let after = "/*!80000 SET x */ CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END; SELECT 3";
        assert_eq!(texts(after, my).len(), 2);
        // Elsewhere there's nothing in it to run.
        for other in [Dialect::Postgres, Dialect::Sqlite, Dialect::Duckdb] {
            let script = script.replace("/* why */", "");
            assert_eq!(texts(&script, other), ["INSERT INTO a VALUES (1)", "SELECT 1"], "{other:?}");
        }
    }

    /// Whether the server's version runs it isn't known here, so a write is one if it's one either way.
    #[test]
    fn a_write_in_a_mysql_version_comment_is_a_write() {
        let my = Dialect::Mysql;
        for write in [
            DUMPED[0],
            DUMPED[1],
            "/*! DROP TABLE a */",
            "/*M! DROP TABLE a */",
            "/*!99999 DROP TABLE a */",
            "/*!50000 DELETE */ FROM a",
            "/*!80000 EXPLAIN */ DELETE FROM a",
            "/*!80000 x */ /*M!100100 y */ DELETE FROM a",
            "/*!50000 WITH b AS (SELECT 1) */ DELETE FROM a",
            "WITH b AS (SELECT 1) /*!50000 DELETE */ FROM a",
            // Skipped, it ends at its first `*/`; run, the text in it goes on past that.
            "/*!99999 ' */ DROP TABLE a /* ' */",
            "/*!99999 ' */ /*!50000 DROP */ TABLE a /* ' */",
            "SELECT 1 /*!99999 # */ INTO b \n */",
        ] {
            assert!(is_write(write, my), "{write}");
            for other in [Dialect::Postgres, Dialect::Sqlite, Dialect::Duckdb] {
                // What's outside the comment is a write there too, as PostgreSQL's INTO is.
                let outside = write.contains("*/ DELETE")
                    || write.contains("*/ DROP")
                    || write.contains("*/ INTO b") && other == Dialect::Postgres;
                assert_eq!(is_write(write, other), outside, "{other:?}: {write}");
            }
        }
        for read in [
            DUMPED[2],
            "/*!40001 SELECT */ 1",
            "SELECT /*!40001 SQL_NO_CACHE */ * FROM a",
            "/*!50000 SELECT REPLACE(a, 'x', 'y'), comment FROM a */",
            "SELECT '/*! DROP TABLE a */'",
            "SELECT 1 /* DROP TABLE a */",
            "/*M!999999\\- drop the ' mode */ SELECT 1",
        ] {
            assert!(!is_write(read, my), "{read}");
        }
    }

    /// A LIMIT is added only where the statement's a query whichever version reads it.
    #[test]
    fn a_limit_keeps_clear_of_mysql_version_comments() {
        let my = Dialect::Mysql;
        let sql = "SELECT /*!40001 SQL_NO_CACHE */ * FROM a /*!50000 WHERE 1 */";
        assert_eq!(limit(sql, 5, my), Limited::Added(format!("{sql}\nLIMIT 5")));
        for sql in [
            "/*!99999 SELECT 1 */",
            "/*!50000 SELECT */ 1",
            "SELECT 1 /*!50000 LIMIT 2 */",
            "SELECT 1 /*!50000 INTO @a */",
        ] {
            assert_eq!(limit(sql, 5, my), Limited::No, "{sql}");
        }
        assert_eq!(limit("SELECT 1 /*!50000 , 2 */ LIMIT 2", 5, my), Limited::Own);
    }

    /// What `mysql` 8.4 and `mariadb` 11.8 send for each, tried 26 Dec 2026, where they agree.
    #[test]
    fn a_delimiter_line_says_what_ends_a_statement() {
        let my = |sql| texts(sql, Dialect::Mysql);
        for (sql, sent) in [
            ("DELIMITER $$\nSELECT 1$$\nDELIMITER ;\nSELECT 2;\n", vec!["SELECT 1", "SELECT 2"]),
            ("  delimiter //\nSELECT 1//\n  delimiter ;\nSELECT 2;", vec!["SELECT 1", "SELECT 2"]),
            ("DELIMITER\t$$\r\nSELECT 1$$\r\nDELIMITER ;\r\nSELECT 2;", vec!["SELECT 1", "SELECT 2"]),
            ("DELIMITER '$$'\nSELECT 1$$ SELECT 2", vec!["SELECT 1", "SELECT 2"]),
            // Nobody reads the rest of the line.
            ("DELIMITER $$ -- note\nSELECT 1$$", vec!["SELECT 1"]),
            ("DELIMITER $$ SELECT 9\nSELECT 1$$", vec!["SELECT 1"]),
            // Quoted or in a comment, it ends nothing.
            ("DELIMITER $$\nSELECT 'a$$b'$$SELECT `a$$b`$$", vec!["SELECT 'a$$b'", "SELECT `a$$b`"]),
            ("DELIMITER $$\nSELECT 1 /* $$ */ + 1 -- $$\n+ 1$$", vec!["SELECT 1 /* $$ */ + 1 -- $$\n+ 1"]),
            // It ends a name, which could have a `$` in it.
            ("DELIMITER $$\nSELECT 1 AS a$$\nSELECT a$b$$", vec!["SELECT 1 AS a", "SELECT a$b"]),
            ("DELIMITER #\nSELECT 1#\nSELECT 2#", vec!["SELECT 1", "SELECT 2"]),
            ("DELIMITER --\nSELECT 1--\nSELECT 2--", vec!["SELECT 1", "SELECT 2"]),
            ("DELIMITER go\nSELECT 'x' AS a go\nSELECT 2 go", vec!["SELECT 'x' AS a", "SELECT 2"]),
            // As it's written, capitals and all.
            ("DELIMITER GO\nSELECT 1 AS a go\nGO", vec!["SELECT 1 AS a go"]),
            // Refused: the server is asked, and names it.
            ("DELIMITER\nSELECT 1;", vec!["DELIMITER\nSELECT 1"]),
            ("DELIMITER;\nSELECT 1;", vec!["DELIMITER", "SELECT 1"]),
            ("DELIMITER \\\\\nSELECT 1;", vec!["DELIMITER \\\\\nSELECT 1"]),
            ("DELIMITER ''\nSELECT 1;", vec!["DELIMITER ''\nSELECT 1"]),
            // Not one: a column's name, on a line of its own too.
            (
                "SELECT a.delimiter AS x,\n  delimiter AS y FROM a;",
                vec!["SELECT a.delimiter AS x,\n  delimiter AS y FROM a"],
            ),
            // `$$` has nothing left to end.
            ("DELIMITER $$\n$$ ; $$\nDELIMITER ;\n;", vec![]),
        ] {
            assert_eq!(my(sql), sent, "{sql}");
        }
        // Where the clients send what the server refuses, or what nobody meant.
        for (sql, meant) in [
            ("DELIMITER $$\nCALL p();\nDELIMITER ;\nSELECT 2;", vec!["CALL p()", "SELECT 2"]),
            (
                "DELIMITER $$\nCREATE PROCEDURE p() BEGIN SELECT 1; END;\nDELIMITER ;\nCALL p();",
                vec!["CREATE PROCEDURE p() BEGIN SELECT 1; END", "CALL p()"],
            ),
            ("DELIMITER go\nSELECT 1 AS category go", vec!["SELECT 1 AS category"]),
            ("DELIMITER ;;\nSELECT 1 /*! + 1;; */;;", vec!["SELECT 1 /*! + 1;; */"]),
            ("DELIMITER ;;\nSELECT 1;;;\nSELECT 2;;", vec!["SELECT 1", "SELECT 2"]),
            ("SELECT 1; DELIMITER $$\nSELECT 2$$", vec!["SELECT 1", "SELECT 2"]),
            ("-- why\nDELIMITER $$\nSELECT 2$$", vec!["SELECT 2"]),
        ] {
            assert_eq!(my(sql), meant, "{sql}");
        }
        // One that's missing its `$$` is sent whole, for the server to say where it goes wrong.
        assert_eq!(my("DELIMITER $$\nCREATE VIEW a AS SELECT 1\nDELIMITER ;\nSELECT 2;").len(), 1);
    }

    #[test]
    fn a_body_goes_on_to_what_the_delimiter_line_named() {
        let my = |sql| texts(sql, Dialect::Mysql);
        // Each has a `;` that would end it without the line.
        for body in [
            "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW IF NEW.b THEN SET NEW.c = 1; END IF",
            "BEGIN NOT ATOMIC DELETE FROM a; SELECT 1; END",
            "IF 1 THEN SELECT 1; ELSE SELECT 2; END IF",
            "ALTER EVENT e DO BEGIN DELETE FROM a; DELETE FROM b; END",
            "/*!50003 CREATE*/ /*!50020 DEFINER=`a`@`b`*/ /*!50003 PROCEDURE p() BEGIN SELECT 1; END */",
        ] {
            let sql = format!("DELIMITER $$\nDROP TABLE a;\n{body}$$\n{body};$$\nDELIMITER ;\nSELECT 2;");
            assert_eq!(texts(&sql, Dialect::Mysql), ["DROP TABLE a", body, body, "SELECT 2"], "{body}");
            assert!(is_write(body, Dialect::Mysql), "{body}");
        }
        // One without a body ends at its `;`, as the server ends it there itself.
        assert_eq!(
            my("DELIMITER $$\nSELECT 1; SELECT 2$$\nSELECT 3$$"),
            ["SELECT 1", "SELECT 2", "SELECT 3"]
        );
    }

    #[test]
    fn a_delimiter_line_is_mysql_s_and_only_in_a_script() {
        let sql = "DELIMITER $$\nSELECT 1$$\n";
        for d in [Dialect::Postgres, Dialect::Sqlite, Dialect::Duckdb] {
            assert_eq!(script_tokens(sql, d), tokens(sql, d), "{d:?}");
            assert_eq!(
                texts("DELIMITER //\nSELECT 1; SELECT 2;", d),
                ["DELIMITER //\nSELECT 1", "SELECT 2"],
                "{d:?}"
            );
        }
        // A statement is checked as the server reads it, and no server knows the line.
        let my = Dialect::Mysql;
        assert!(tokens(sql, my).iter().all(|t| !matches!(t.kind, Kind::Command | Kind::Delimiter)));
        assert!(is_write("SELECT 1; DROP TABLE a", my));
        assert!(is_write("DELIMITER a\nSELECT 1; DROP TABLE a", my));
        assert!(!is_write("SELECT 1;", my));
        assert_eq!(limit("SELECT 1; SELECT 2", 5, my), Limited::No);
    }

    #[test]
    fn the_cursor_finds_its_statement_between_delimiter_lines() {
        let sql = "SELECT 0;\nDELIMITER $$ -- note\nCREATE PROCEDURE p() BEGIN\n  SELECT 1;\nEND$$\n\nDROP TABLE a;\nCALL p()\n$$\nDELIMITER ;\nSELECT 2;\n";
        let my = Dialect::Mysql;
        let outline = Outline::new(sql, my);
        let runs = |cursor: usize| -> Vec<&str> {
            statements_in(sql, outline.statement_at(cursor), my).into_iter().map(|r| &sql[r]).collect()
        };
        let create = "CREATE PROCEDURE p() BEGIN\n  SELECT 1;\nEND";
        let at = |text: &str| sql.find(text).unwrap();
        for (cursor, want) in [
            (at("SELECT 0"), vec!["SELECT 0"]),
            (at("SELECT 0;") + 9, vec!["SELECT 0"]),
            // On the line there's nothing to run.
            (at("DELIMITER $$"), vec![]),
            (at("note"), vec![]),
            (at("CREATE"), vec![create]),
            (at("SELECT 1;") + 9, vec![create]),
            (at("END$$") + 5, vec![create]),
            (at("DROP"), vec!["DROP TABLE a"]),
            (at("CALL"), vec!["CALL p()"]),
            (at("DELIMITER ;"), vec![]),
            (at("SELECT 2"), vec!["SELECT 2"]),
            (sql.len(), vec!["SELECT 2"]),
        ] {
            assert_eq!(runs(cursor), want, "at {cursor}: {}", &sql[cursor..]);
            assert_eq!(outline.code_at(cursor).map(|r| &sql[r]), want.first().copied(), "at {cursor}");
        }
        // A selection is read with what's in force where it starts.
        let part = |from: usize, to: usize| -> Vec<&str> {
            statements_in(sql, from..to, my).into_iter().map(|r| &sql[r]).collect()
        };
        assert_eq!(part(at("CREATE"), at("CALL")), [create, "DROP TABLE a"]);
        assert_eq!(part(at("DROP"), sql.len()), ["DROP TABLE a", "CALL p()", "SELECT 2"]);
        assert_eq!(part(at("SELECT 1"), at("END$$")), ["SELECT 1"]);
        assert_eq!(part(0, sql.len()), texts(sql, my));
    }

    #[test]
    fn script_tokens_cover_the_text() {
        let samples = [
            "DELIMITER $$ x\nSELECT a$$b$$\n",
            "DELIMITER ü\nSELECT 'ü'ü üü\n",
            "DELIMITER ;;\r\nSELECT 1;;;",
            "delimiter",
            "delimiter ",
            "delimiter '",
            "delimiter '$",
            "delimiter $$\nü$$",
            "DELIMITER $$\n/*! SELECT $$ */$$",
        ];
        for sql in samples {
            for d in [Dialect::Mysql, Dialect::Postgres, Dialect::Sqlite, Dialect::Duckdb] {
                let mut at = 0;
                for t in script_tokens(sql, d) {
                    assert_eq!(t.range.start, at, "{d:?}: {sql}");
                    assert!(t.range.end > at, "{d:?}: {sql}");
                    at = t.range.end;
                }
                assert_eq!(at, sql.len(), "{d:?}: {sql}");
                for cursor in (0..=sql.len()).filter(|&c| sql.is_char_boundary(c)) {
                    let part = statement_at(sql, cursor, d);
                    statements_in(sql, part, d);
                    statements_in(sql, cursor..sql.len(), d);
                    statements_in(sql, 0..cursor, d);
                }
            }
        }
    }
}
