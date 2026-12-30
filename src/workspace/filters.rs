//! Filters on a table tab (WS-4, proposal 18, design/filters-screen.html): the
//! SQL bar, and the panel whose rows write what's in it. The bar is the truth:
//! rows read it back when they can, and say so when they can't.

use std::sync::Arc;

use egui::{
    Align, Align2, Area, Color32, ComboBox, CursorIcon, Frame, Id, Key, Layout, Margin, Order, Pos2,
    Response, RichText, Sense, Stroke, StrokeKind, TextEdit, Ui, WidgetInfo, vec2,
};

use crate::db::browse::{self, Column};
use crate::db::bytes::Form;
use crate::db::can::Can;
use crate::db::clause::{self, Made, RowsView, Token};
use crate::db::dialect::Json;
use crate::db::values::ValueWarning;
use crate::editor::bar::{Bar, BarList};
use crate::editor::clause::{Clause, Known};
use crate::editor::sql::Dialect;
use crate::editor::unseen;
use crate::theme::{Palette, mono, sans, semibold};
use crate::widgets::{self, Icon, Kind};

/// What a condition can do with a column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Equal,
    NotEqual,
    Greater,
    GreaterOrEqual,
    Less,
    LessOrEqual,
    Contains,
    StartsWith,
    EndsWith,
    Between,
    IsNull,
    IsNotNull,
}

impl Op {
    pub fn label(self) -> &'static str {
        match self {
            Op::Equal => "=",
            Op::NotEqual => "≠",
            Op::Greater => ">",
            Op::GreaterOrEqual => "≥",
            Op::Less => "<",
            Op::LessOrEqual => "≤",
            Op::Contains => "contains",
            Op::StartsWith => "starts with",
            Op::EndsWith => "ends with",
            Op::Between => "between",
            Op::IsNull => "is NULL",
            Op::IsNotNull => "is not NULL",
        }
    }

    /// How many values it takes.
    pub fn values(self) -> usize {
        match self {
            Op::IsNull | Op::IsNotNull => 0,
            Op::Between => 2,
            _ => 1,
        }
    }

    fn symbol(self) -> Option<&'static str> {
        match self {
            Op::Equal => Some("="),
            Op::NotEqual => Some("<>"),
            Op::Greater => Some(">"),
            Op::GreaterOrEqual => Some(">="),
            Op::Less => Some("<"),
            Op::LessOrEqual => Some("<="),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColumnKind {
    Text,
    Number,
    Date,
    Boolean,
    Other,
}

/// What the panel knows about a column.
#[derive(Clone, Debug, PartialEq)]
pub struct FilterColumn {
    pub name: String,
    kind: ColumnKind,
    /// Its numbers are single-precision, so one it's compared with is written as
    /// [`Dialect::beside_single`] has it: with a cast on MySQL, where the server `casts`.
    single: bool,
    casts: bool,
    /// They're ClickHouse's doubles, which are compared with [`Dialect::beside_double`].
    double: bool,
    /// Its bytes are written bare, as a cell shows them: `0xAB` on MySQL, `X'AB'` on SQLite.
    binary: bool,
    /// It holds JSON, which is compared and looked through as [`Dialect::beside_json`] and
    /// [`Dialect::json_text`] have it.
    json: Option<Json>,
    /// It has numbers and text alike, and 5 isn't '5' there: see [`Dialect::keeps_as_written`].
    /// In a box a number is one, and text that would be read as one is in quotes.
    as_written: bool,
    /// What the value is, where it's one cell's: on SQLite a column can hold any of them.
    cell: Option<Form>,
    /// Whether "is NULL" is worth offering. Until the table's structure has
    /// been read it might be, so it's offered.
    nullable: bool,
}

impl FilterColumn {
    pub fn new(d: Dialect, can: Can, column: &Column, nullable: Option<bool>) -> Self {
        let type_name = column.type_name.to_ascii_lowercase();
        let kind = if column.numeric {
            ColumnKind::Number
        } else if type_name.contains("bool") {
            ColumnKind::Boolean
        } else if type_name.contains("date") || type_name.contains("time") {
            ColumnKind::Date
        } else if browse::is_textual(&column.type_name) {
            ColumnKind::Text
        } else {
            ColumnKind::Other
        };
        Self {
            name: column.name.clone(),
            kind,
            single: d.is_single(column),
            casts: can.float_casts,
            double: d.is_double(column),
            binary: d.filters_bytes(column),
            json: d.json(column),
            as_written: d.keeps_as_written(column),
            cell: None,
            nullable: nullable.unwrap_or(true),
        }
    }

    /// The same, for one cell's value, which says itself what it is.
    pub fn holding(self, form: Form) -> Self {
        Self { cell: Some(form), ..self }
    }

    /// Whether it holds text and nothing else, whose values are written in quotes.
    pub fn is_plain_text(&self) -> bool {
        self.kind == ColumnKind::Text && !self.as_written && !self.binary && self.json.is_none()
    }

    /// What its rows can be picked by.
    pub fn ops(&self) -> Vec<Op> {
        let mut ops = match self.kind {
            _ if self.as_written => vec![
                Op::Equal,
                Op::NotEqual,
                Op::Greater,
                Op::GreaterOrEqual,
                Op::Less,
                Op::LessOrEqual,
                Op::Between,
                Op::Contains,
                Op::StartsWith,
                Op::EndsWith,
            ],
            ColumnKind::Text => vec![
                Op::Equal,
                Op::NotEqual,
                Op::Contains,
                Op::StartsWith,
                Op::EndsWith,
                Op::Greater,
                Op::GreaterOrEqual,
                Op::Less,
                Op::LessOrEqual,
                Op::Between,
            ],
            ColumnKind::Number | ColumnKind::Date => vec![
                Op::Equal,
                Op::NotEqual,
                Op::Greater,
                Op::GreaterOrEqual,
                Op::Less,
                Op::LessOrEqual,
                Op::Between,
            ],
            // Rarely looked for whole: it's what's in it that's known.
            ColumnKind::Other if self.json.is_some() => vec![Op::Equal, Op::NotEqual, Op::Contains],
            ColumnKind::Boolean | ColumnKind::Other => vec![Op::Equal, Op::NotEqual],
        };
        if self.nullable {
            ops.extend([Op::IsNull, Op::IsNotNull]);
        }
        ops
    }

    pub fn placeholder(&self) -> &'static str {
        match self.kind {
            ColumnKind::Number => "0",
            ColumnKind::Date => "2026-01-31",
            ColumnKind::Boolean => "true",
            ColumnKind::Text | ColumnKind::Other => "value",
        }
    }

    /// A value as this column's SQL: bare where it's a number or a boolean there, unless the
    /// column's are single-precision, which 0.1 alone is never the same as. Bytes are bare too:
    /// in quotes they'd be the letters they show as.
    fn literal(&self, d: Dialect, value: &str) -> String {
        let form = self.cell.unwrap_or(if self.binary { Form::Bytes } else { Form::Text });
        // As the cell shows it, unless that's infinity, which is a name.
        if form == Form::Number && d.bare_number(value) {
            return value.to_owned();
        }
        if let Some(literal) = d.cell_literal(form, value) {
            return literal;
        }
        if self.as_written {
            return match (self.cell, self.quoted(d, value)) {
                (None, Some(text)) => d.text_literal(&text),
                (None, None) if d.bare_number(value) && !only_text(value) => value.to_owned(),
                _ => d.text_literal(value),
            };
        }
        let bare = match self.kind {
            ColumnKind::Number
                if self.single && (d.bare_number(value) || d.beside_double(value).is_some()) =>
            {
                return d.beside_single(value, self.casts);
            }
            ColumnKind::Number if self.double => match d.beside_double(value) {
                Some(number) => return number,
                None => false,
            },
            ColumnKind::Number => d.bare_number(value),
            ColumnKind::Boolean => value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false"),
            _ => false,
        };
        if bare { value.to_owned() } else { d.text_literal(value) }
    }

    /// Both sides of a comparison with a value: the column, by its `name` as it's written, and
    /// what it's compared with.
    fn sides(&self, d: Dialect, name: &str, value: &str) -> (String, String) {
        match self.json {
            Some(json) => d.beside_json(json, name, value),
            None => (name.to_owned(), self.literal(d, value)),
        }
    }

    /// The value a piece of the bar holds, as a row's box has it: what [`Self::literal`] makes
    /// the same piece of again. `None` where it's no value, or a box can't say it.
    fn value(&self, d: Dialect, token: &Token) -> Option<String> {
        let same = |value: &str, sql: &str| self.literal(d, value.trim()) == sql;
        match token {
            Token::Bytes(value) => self.binary.then(|| value.clone()),
            Token::Text(value) if self.as_written => {
                let sql = d.text_literal(value);
                Some(if !value.is_empty() && same(value, &sql) { value.clone() } else { sql })
            }
            Token::Number(value) | Token::Word(value) if self.as_written => {
                same(value, value).then(|| value.clone())
            }
            // Where no bytes at all are written as empty text.
            Token::Text(value)
                if self.binary && value.is_empty() && d.bytes_literal("").as_deref() == Some("''") =>
            {
                Some(d.shown_bytes(""))
            }
            // In a box these letters would be bytes.
            Token::Text(value) if self.binary && d.cell_bytes_literal(value).is_some() => None,
            Token::Single(value) => self.single.then(|| value.clone()),
            Token::Json(value) => self.json.map(|_| value.clone()),
            Token::Number(value) | Token::Text(value) => Some(value.clone()),
            Token::Word(word) if word.eq_ignore_ascii_case("true") || word.eq_ignore_ascii_case("false") => {
                Some(word.clone())
            }
            Token::Word(_) | Token::Name(_) | Token::Made(..) | Token::Symbol(_) => None,
        }
    }

    /// The text a box has in quotes, `'5'`, which is how it says it isn't the number. In a
    /// column that's only for one of them the quotes would be part of the value.
    fn quoted(&self, d: Dialect, value: &str) -> Option<String> {
        if !self.as_written || !value.starts_with('\'') {
            return None;
        }
        clause::quoted_text(value, d).filter(|(_, after)| after.is_empty()).map(|(text, _)| text)
    }
}

/// Whether what could be a number is one no cell shows, and so can only be text there: a post
/// code, `02134`, or a phone number, `+14155550100`.
fn only_text(value: &str) -> bool {
    let digits = value.trim_start_matches('-');
    digits.starts_with('+')
        || digits.strip_prefix('0').is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

/// One row of the panel.
#[derive(Clone, Debug, PartialEq)]
pub struct Condition {
    pub column: String,
    pub op: Op,
    pub value: String,
    pub second: String,
    /// The words it was read from, which it's written as until it's changed. Its boxes can't
    /// say all that those can: that text is empty or has spaces at its ends, or that a
    /// pattern's letters are in their own case.
    pub words: Option<String>,
}

impl Condition {
    pub fn blank(columns: &[FilterColumn]) -> Self {
        let column = columns.first().map_or_else(String::new, |c| c.name.clone());
        Self { column, op: Op::Equal, value: String::new(), second: String::new(), words: None }
    }

    /// Goes back to `=` where the column just picked for it doesn't offer what it did.
    fn suit_column(&mut self, columns: &[FilterColumn]) {
        let column = columns.iter().find(|c| c.name == self.column);
        if !column.is_some_and(|c| c.ops().contains(&self.op)) {
            self.op = Op::Equal;
        }
    }

    /// Its SQL, once it has what it needs.
    pub fn sql(&self, d: Dialect, columns: &[FilterColumn]) -> Option<String> {
        if let Some(words) = &self.words {
            return Some(words.clone());
        }
        let column = columns.iter().find(|c| c.name == self.column)?;
        let name = clause::name(d, &column.name);
        let value = self.value.trim();
        if self.op.values() > 0 && value.is_empty() {
            return None;
        }
        let like = d.like_any_case();
        let text = if column.json.is_some() { d.json_text(&name) } else { name.clone() };
        let pattern = |part: String| format!("{text} {like} {}", d.text_literal(&part));
        // A pattern's always text, which needs no quotes to say so but may have them.
        let part = column.quoted(d, value);
        let part = part.as_deref().unwrap_or(value);
        Some(match self.op {
            Op::IsNull => format!("{name} IS NULL"),
            Op::IsNotNull => format!("{name} IS NOT NULL"),
            Op::Contains => pattern(format!("%{part}%")),
            Op::StartsWith => pattern(format!("{part}%")),
            Op::EndsWith => pattern(format!("%{part}")),
            Op::Between => {
                let second = self.second.trim();
                if second.is_empty() {
                    return None;
                }
                format!("{name} BETWEEN {} AND {}", column.literal(d, value), column.literal(d, second))
            }
            op => {
                let (name, value) = column.sides(d, &name, value);
                format!("{name} {} {value}", op.symbol()?)
            }
        })
    }
}

/// The rows' SQL together, leaving out those not finished.
pub fn rows_sql(rows: &[Condition], any: bool, d: Dialect, columns: &[FilterColumn]) -> String {
    let joiner = if any { " OR " } else { " AND " };
    rows.iter().filter_map(|row| row.sql(d, columns)).collect::<Vec<_>>().join(joiner)
}

/// The rows a filter reads as, and whether they're joined by OR; `None` when
/// it has more than rows can show.
pub fn read_rows(filter: &str, d: Dialect, columns: &[FilterColumn]) -> Option<(Vec<Condition>, bool)> {
    let (tokens, places): (Vec<_>, Vec<_>) = clause::placed_tokens(filter, d)?.into_iter().unzip();
    let mut rest = tokens.as_slice();
    let mut rows = Vec::new();
    let mut joiner: Option<bool> = None;
    loop {
        let start = tokens.len() - rest.len();
        let row = read_condition(&mut rest, d, columns)?;
        let end = tokens.len() - rest.len();
        let words = filter[places[start].start..places[end - 1].end].to_owned();
        rows.push(Condition { words: Some(words), ..row });
        let Some((Token::Word(word), after)) = rest.split_first() else {
            return rest.is_empty().then_some((rows, joiner.unwrap_or(false)));
        };
        let any = if word.eq_ignore_ascii_case("OR") {
            true
        } else if word.eq_ignore_ascii_case("AND") {
            false
        } else {
            return None;
        };
        if joiner.is_some_and(|j| j != any) {
            return None;
        }
        joiner = Some(any);
        rest = after;
    }
}

fn read_condition(rest: &mut &[Token], d: Dialect, columns: &[FilterColumn]) -> Option<Condition> {
    let (first, after) = rest.split_first()?;
    let (name, made) = match first {
        Token::Word(name) | Token::Name(name) => (name, None),
        Token::Made(name, how) => (name, Some(*how)),
        _ => return None,
    };
    let column = columns.iter().find(|c| c.name == *name || c.name.eq_ignore_ascii_case(name))?;
    // Only a row about JSON says that again.
    if made.is_some() && column.json.is_none() {
        return None;
    }
    let build = |op, value: String, second: String| Condition {
        column: column.name.clone(),
        op,
        value,
        second,
        words: None,
    };
    let is_word =
        |token: &Token, wanted: &str| matches!(token, Token::Word(w) if w.eq_ignore_ascii_case(wanted));
    let (next, after) = after.split_first()?;
    let suits = match made {
        None => true,
        Some(Made::Json) => matches!(next, Token::Symbol(_)),
        Some(Made::Text) => is_word(next, "LIKE") || is_word(next, "ILIKE"),
    };
    if !suits {
        return None;
    }
    match next {
        Token::Symbol(symbol) => {
            let op = match *symbol {
                "=" => Op::Equal,
                "<>" | "!=" => Op::NotEqual,
                ">" => Op::Greater,
                ">=" => Op::GreaterOrEqual,
                "<" => Op::Less,
                "<=" => Op::LessOrEqual,
                _ => return None,
            };
            let (token, after) = after.split_first()?;
            *rest = after;
            let value = column.value(d, token)?;
            // MySQL's JSON beside text, and beside JSON, are two conditions, and a box says one.
            if column.json.is_some() {
                let (own, beside) = column.sides(d, &clause::name(d, &column.name), value.trim());
                let own = match clause::tokens(&own, d)?.as_slice() {
                    [Token::Made(_, how)] => Some(*how),
                    _ => None,
                };
                if own != made || clause::tokens(&beside, d)?.as_slice() != std::slice::from_ref(token) {
                    return None;
                }
            }
            Some(build(op, value, String::new()))
        }
        word if is_word(word, "IS") => {
            let (op, after) = match after {
                [not, null, after @ ..] if is_word(not, "NOT") && is_word(null, "NULL") => {
                    (Op::IsNotNull, after)
                }
                [null, after @ ..] if is_word(null, "NULL") => (Op::IsNull, after),
                _ => return None,
            };
            *rest = after;
            Some(build(op, String::new(), String::new()))
        }
        word if is_word(word, "LIKE") || is_word(word, "ILIKE") => {
            let (Token::Text(pattern), after) = after.split_first()? else { return None };
            let (op, value) = match (pattern.strip_prefix('%'), pattern.strip_suffix('%')) {
                (Some(_), Some(_)) if pattern.len() > 1 => (Op::Contains, &pattern[1..pattern.len() - 1]),
                (Some(value), None) => (Op::EndsWith, value),
                (None, Some(value)) => (Op::StartsWith, value),
                _ => return None,
            };
            *rest = after;
            // Its own quotes would be taken for the box's.
            let quoted = column.quoted(d, value).is_some();
            let value = if quoted { d.text_literal(value) } else { value.to_owned() };
            Some(build(op, value, String::new()))
        }
        word if is_word(word, "BETWEEN") => {
            let [low, and, high, after @ ..] = after else { return None };
            if !is_word(and, "AND") {
                return None;
            }
            *rest = after;
            Some(build(Op::Between, column.value(d, low)?, column.value(d, high)?))
        }
        _ => None,
    }
}

/// A filter with one more condition. AND binds tighter than OR, so a filter
/// holding an OR goes in brackets first.
pub fn with_condition(filter: &str, d: Dialect, condition: &str) -> String {
    let filter = clause::bare(filter, "WHERE");
    if filter.is_empty() {
        return condition.to_owned();
    }
    let has_or = clause::tokens(filter, d).is_none_or(|tokens| {
        tokens.iter().any(|t| matches!(t, Token::Word(w) if w.eq_ignore_ascii_case("OR")))
    });
    if has_or { format!("({filter}) AND {condition}") } else { format!("{filter} AND {condition}") }
}

/// What the header's click makes of the ORDER BY: this column ascending, then
/// descending, then none.
pub fn next_order(order: &str, d: Dialect, column: &str) -> String {
    let terms = clause::order_terms(order, d);
    let name = clause::name(d, column);
    match terms.as_slice() {
        [Some((sorted, false))] if sorted.eq_ignore_ascii_case(column) => format!("{name} DESC"),
        [Some((sorted, true))] if sorted.eq_ignore_ascii_case(column) => String::new(),
        _ => format!("{name} ASC"),
    }
}

/// The conditions a value offers in the grid's right-click menu.
pub fn value_conditions(d: Dialect, column: &FilterColumn, value: Option<&str>) -> Vec<String> {
    let name = clause::name(d, &column.name);
    let Some(value) = value else {
        return vec![format!("{name} IS NULL"), format!("{name} IS NOT NULL")];
    };
    let (name, literal) = column.sides(d, &name, value);
    let mut conditions = vec![format!("{name} = {literal}"), format!("{name} <> {literal}")];
    // In a column that holds anything, it's the value that says if it's a number.
    let number = column.as_written && column.cell == Some(Form::Number);
    if number || matches!(column.kind, ColumnKind::Number | ColumnKind::Date) {
        conditions.extend([format!("{name} > {literal}"), format!("{name} < {literal}")]);
    }
    conditions
}

/// A table tab's SQL bar and panel: what's typed, whether or not it has run yet.
#[derive(Default)]
pub struct FilterBar {
    pub filter: String,
    pub order: String,
    /// The panel is open.
    pub open: bool,
    pub rows: Vec<Condition>,
    /// The rows are joined by OR.
    pub any: bool,
    /// The filter holds more than rows can show.
    pub too_much: bool,
    pub error: Option<BarError>,
    /// The row whose value takes the keyboard next.
    focus_row: Option<usize>,
    /// The words for the AI.
    pub describe: String,
    /// The question the AI is answering, whose answer goes in the bar.
    pub asking: Option<u64>,
    /// The questions so far, to number the next.
    pub asks: u64,
    /// What came of the last question.
    pub note: Option<AiNote>,
    /// The filter the AI last wrote: it can't see the rows, so its values may be wrong.
    pub written: Option<String>,
    /// A value in what it wrote that no row holds.
    pub warning: Option<ValueWarning>,
    focus_describe: bool,
    focus_where: bool,
    /// What the two fields have to offer as they're typed in, and which version of the
    /// window's names it was made from. `None` once anything else in it has changed.
    pub known: Option<(u64, Known)>,
    where_list: BarList,
    order_list: BarList,
}

/// What came of asking the AI.
#[derive(Clone, Debug, PartialEq)]
pub struct AiNote {
    pub bad: bool,
    pub text: String,
}

/// A filter and sort the AI wrote.
#[derive(Clone, Debug, PartialEq)]
pub struct Written {
    pub filter: String,
    pub order: String,
}

/// What the AI answered, once it's known to be something that can go in the bar.
pub fn read_written(reply: &str, d: Dialect) -> Result<Written, String> {
    let unreadable = "The AI's answer couldn't be read. Try again, or pick conditions below.".to_owned();
    let (Some(start), Some(end)) = (reply.find('{'), reply.rfind('}')) else { return Err(unreadable) };
    if end < start {
        return Err(unreadable);
    }
    let Ok(answer) = serde_json::from_str::<serde_json::Value>(&reply[start..=end]) else {
        return Err(unreadable);
    };
    if let Some(reason) = answer["error"].as_str().filter(|reason| !reason.trim().is_empty()) {
        return Err(reason.trim().to_owned());
    }
    let clause_of =
        |key: &str, word: &str| clause::bare(answer[key].as_str().unwrap_or_default(), word).to_owned();
    let written = Written { filter: clause_of("where", "WHERE"), order: clause_of("order_by", "ORDER BY") };
    if written.filter.is_empty() && written.order.is_empty() {
        return Err("The AI didn't write a filter for that. Try saying it another way.".to_owned());
    }
    if let Some(problem) = clause::problem(&written.filter, d).or_else(|| clause::problem(&written.order, d))
    {
        return Err(format!("What the AI wrote can't go in the bar. {problem}"));
    }
    Ok(written)
}

/// Why what's in the bar didn't run. What's on screen stays.
pub struct BarError {
    /// It's the ORDER BY's, not the WHERE's.
    pub in_order: bool,
    pub message: String,
    /// The connection's, not the bar's: neither field is marked (CONN-15).
    pub broken: bool,
}

/// What the bar or the panel asks of the table tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarAction {
    /// Run it, and close the panel if it can run.
    Apply,
    /// No filter, at once. A sort stays, with its own ×.
    ClearFilter,
    /// No filter, no sort and nothing in the panel, at once. The panel stays open.
    Reset,
    /// Reset, and close the panel.
    Clear,
    ClearOrder,
    Close,
    /// Back to what's running.
    RevertFilter,
    RevertOrder,
    /// Ask the AI to write what's described.
    Describe,
    OpenSettings,
}

impl FilterBar {
    /// With a filter, or while the panel is open. A sort from a header doesn't
    /// bring it up: the arrow says so, and the rows don't jump down.
    pub fn visible(&self, applied: &RowsView) -> bool {
        self.open || !applied.filter.is_empty() || !self.filter.trim().is_empty() || self.error.is_some()
    }

    /// The rows from what's in the WHERE.
    pub fn read_rows(&mut self, d: Dialect, columns: &[FilterColumn]) {
        let filter = clause::bare(&self.filter, "WHERE");
        if filter.is_empty() {
            self.rows = vec![Condition::blank(columns)];
            self.too_much = false;
            return;
        }
        match read_rows(filter, d, columns) {
            Some((rows, any)) => {
                self.rows = rows;
                self.any = any;
                self.too_much = false;
            }
            None => self.too_much = true,
        }
    }

    /// Opens the panel, ready to describe the rows, or if the AI's not there, to type a value.
    pub fn open_panel(&mut self, d: Dialect, columns: &[FilterColumn], ai: bool) {
        self.open = true;
        self.read_rows(d, columns);
        if ai {
            self.focus_describe = true;
        } else {
            self.focus_row = Some(0);
        }
    }

    /// The AI's answer has come, with what looking up its values found.
    pub fn answered(
        &mut self,
        result: Result<Written, String>,
        warning: Option<ValueWarning>,
        d: Dialect,
        columns: &[FilterColumn],
    ) {
        self.asking = None;
        self.warning = warning;
        match result {
            Ok(written) => {
                if !written.filter.is_empty() {
                    self.filter.clone_from(&written.filter);
                    self.written = Some(written.filter);
                    self.read_rows(d, columns);
                }
                if !written.order.is_empty() {
                    self.order = written.order;
                }
                self.error = None;
                self.focus_where = true;
                let text = "Written in the bar above. Check it, then press ↩.".to_owned();
                self.note = Some(AiNote { bad: false, text });
            }
            Err(text) => self.note = Some(AiNote { bad: true, text }),
        }
    }

    /// Puts a value the column holds in place of the one it doesn't. The AI isn't asked again.
    fn swap_value(&mut self, value: &str, d: Dialect, columns: &[FilterColumn]) {
        let Some(warning) = self.warning.take() else { return };
        self.filter = warning.swapped(d, value);
        self.written = Some(self.filter.clone());
        self.read_rows(d, columns);
        self.error = None;
        self.focus_where = true;
        let text = format!("Changed to '{value}'. Check it, then press ↩.");
        self.note = Some(AiNote { bad: false, text });
    }

    fn rows_changed(&mut self, d: Dialect, columns: &[FilterColumn]) {
        self.filter = rows_sql(&self.rows, self.any, d, columns);
        if self.error.as_ref().is_some_and(|e| !e.in_order) {
            self.error = None;
        }
    }
}

/// The button in the strip: amber with a count while a filter runs, so a
/// filtered table never passes for the whole table. Its funnel alone without
/// `word`, where the strip hasn't the room.
pub fn filters_button(
    ui: &mut Ui,
    p: &Palette,
    running: bool,
    open: bool,
    count: Option<usize>,
    word: bool,
) -> Response {
    let galley = word.then(|| where_word(ui, running));
    let badge = count.map(|n| count_text(ui, n));
    let size = vec2(filters_width(galley.as_deref(), badge.as_deref()), 32.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::labeled(egui::Role::Button, true, "Where"));
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let lit = response.hovered() || open;
    // At rest the funnel in the toolbar's icon buttons' grey and the word a step
    // darker, so it reads as dark as the icons; darker when hovered or open
    // (2026-11-14); the accent while a condition applies.
    let (fill, stroke, color, word_color) = if running {
        (p.accent_tint, p.accent, p.accent, p.accent)
    } else if lit {
        (p.hov, p.border_strong, p.fg, p.fg)
    } else {
        (p.surface, p.border_strong, p.muted, p.muted_text)
    };
    let painter = ui.painter();
    painter.rect(rect, 8, fill, Stroke::new(1.0, stroke), StrokeKind::Inside);
    let mut x = rect.left() + filters_side(word);
    Icon::Funnel.paint_sized(painter, egui::pos2(x + 7.0, rect.center().y), color, 14.0);
    x += 20.0;
    if let Some(galley) = galley {
        let size = galley.size();
        painter.galley(egui::pos2(x, rect.center().y - size.y / 2.0), galley, word_color);
        x += size.x + 6.0;
    }
    if let Some(badge) = badge {
        let width = count_width(&badge);
        let pill = egui::Rect::from_min_size(egui::pos2(x, rect.center().y - 8.0), vec2(width, 16.0));
        painter.rect_filled(pill, 8, p.accent);
        painter.galley(pill.center() - badge.size() / 2.0, badge, p.accent_ink);
    }
    response
}

/// How wide `filters_button` is, given whether a filter runs and how many
/// conditions it has, to see whether it fits.
pub fn filters_button_width(ui: &Ui, (running, count): (bool, Option<usize>), word: bool) -> f32 {
    let galley = word.then(|| where_word(ui, running));
    let count = count.map(|n| count_text(ui, n));
    filters_width(galley.as_deref(), count.as_deref())
}

/// SQL's word for it (2026-11-14; Filters before).
fn where_word(ui: &Ui, running: bool) -> Arc<egui::Galley> {
    let font = if running { semibold(12.5) } else { sans(12.5) };
    ui.painter().layout_no_wrap("Where".to_owned(), font, Color32::PLACEHOLDER)
}

fn count_text(ui: &Ui, n: usize) -> Arc<egui::Galley> {
    ui.painter().layout_no_wrap(n.to_string(), semibold(10.5), Color32::PLACEHOLDER)
}

fn count_width(count: &egui::Galley) -> f32 {
    (count.size().x + 8.0).max(16.0)
}

/// The room at the button's sides: without its word it's square, as icon buttons are.
fn filters_side(word: bool) -> f32 {
    if word { 14.0 } else { 9.0 }
}

fn filters_width(word: Option<&egui::Galley>, count: Option<&egui::Galley>) -> f32 {
    filters_side(word.is_some()) * 2.0
        + 14.0
        + word.map_or(0.0, |w| 6.0 + w.size().x)
        + count.map_or(0.0, |c| 6.0 + count_width(c))
}

/// Says what's in a field hasn't run yet.
const RUN_HINT: &str = "↩ to run";

struct Field<'a> {
    label: &'static str,
    placeholder: &'static str,
    clear: &'static str,
    text: &'a mut String,
    applied: &'a str,
    bad: bool,
    width: f32,
    take_focus: bool,
    clause: Clause,
    known: Option<&'a Known>,
    list: &'a mut BarList,
}

#[derive(Default)]
struct FieldEvents {
    run: bool,
    escape: bool,
    clear: bool,
    changed: bool,
}

fn field(ui: &mut Ui, over: &Palette, tint: Color32, d: Dialect, field: Field<'_>) -> FieldEvents {
    let p = &over.on_panel();
    let mut events = FieldEvents::default();
    let Field { label, placeholder, clear, text, applied, bad, width, take_focus, clause, known, list } =
        field;
    let id = ui.make_persistent_id(label);
    let bar = known.map(|known| Bar { id, clause, known, dialect: d });
    if let Some(bar) = bar {
        events.changed = list.keys(ui, bar, text);
    }
    let running = text.trim() == applied;
    let size = vec2(width, 28.0);
    ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let name = ui.label(RichText::new(label).font(mono(10.5)).color(p.muted));
        let on = !bad && running && !applied.is_empty();
        let (fill, stroke) = if bad {
            (p.err_tint, p.err)
        } else if on {
            (tint, Color32::TRANSPARENT)
        } else {
            (p.surface, p.border_strong)
        };
        let boxed = Frame::new()
            .fill(fill)
            .stroke(Stroke::new(1.0, stroke))
            .corner_radius(7)
            .inner_margin(Margin { left: 8, right: 3, top: 0, bottom: 0 })
            .show(ui, |ui| {
                // Its own height, not the taller one text boxes have elsewhere.
                ui.spacing_mut().interact_size.y = 18.0;
                ui.set_height(26.0);
                ui.spacing_mut().item_spacing.x = 4.0;
                let hint = !running && !bad;
                // Exactly what's beside the text, so the field keeps its width whatever shows.
                let mut room = ui.available_width();
                if !text.is_empty() {
                    room -= 24.0;
                }
                if hint {
                    let font = semibold(11.0);
                    room -=
                        ui.painter().layout_no_wrap(RUN_HINT.to_owned(), font, Color32::PLACEHOLDER).size().x
                            + 4.0;
                }
                unseen::make_plain(ui, id, text, d);
                let edit = TextEdit::singleline(text)
                    .id(id)
                    .frame(egui::Frame::NONE)
                    .margin(Margin::ZERO)
                    .align(Align2::LEFT_CENTER)
                    .font(mono(12.5))
                    .desired_width(room.max(40.0))
                    .hint_text(RichText::new(placeholder).font(sans(12.0)).color(p.faint));
                let edit = edit.show(ui);
                let response = (*edit.response).clone().labelled_by(name.id);
                if take_focus {
                    response.request_focus();
                }
                events.changed |= response.changed();
                let pressed = |key| ui.input(|i| i.key_pressed(key));
                if response.lost_focus() {
                    events.run = pressed(Key::Enter);
                    events.escape = pressed(Key::Escape);
                }
                if hint {
                    ui.label(RichText::new(RUN_HINT).font(semibold(11.0)).color(p.accent));
                }
                if !text.is_empty() {
                    events.clear = widgets::small_mark(ui, p, "×", clear).clicked();
                }
                edit
            });
        if let Some(bar) = bar {
            events.changed |= list.show(ui, over, bar, text, &boxed.inner, boxed.response.rect);
        }
    });
    events
}

/// The SQL bar: WHERE beside ORDER BY, and under them why they didn't run.
pub fn bar(
    ui: &mut Ui,
    p: &Palette,
    tint: Color32,
    state: &mut FilterBar,
    applied: &RowsView,
    d: Dialect,
    columns: &[FilterColumn],
) -> Option<BarAction> {
    let mut action = None;
    let full = ui.available_width();
    let (where_bad, order_bad) = match &state.error {
        // A server out of reach is no fault of what's written (found 2026-12-18).
        Some(error) if error.broken => (false, false),
        Some(error) => (!error.in_order, error.in_order),
        None => (false, false),
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        let where_width = ((full - 14.0) * 0.6).floor();
        let filter = field(
            ui,
            p,
            tint,
            d,
            Field {
                label: "WHERE",
                placeholder: "Type a condition, or use the panel",
                clear: "Clear the filter",
                text: &mut state.filter,
                applied: &applied.filter,
                bad: where_bad,
                width: where_width,
                take_focus: std::mem::take(&mut state.focus_where),
                clause: Clause::Where,
                known: state.known.as_ref().map(|(_, known)| known),
                list: &mut state.where_list,
            },
        );
        let order = field(
            ui,
            p,
            tint,
            d,
            Field {
                label: "ORDER BY",
                placeholder: "Click a column header, or type",
                clear: "Clear the sort",
                text: &mut state.order,
                applied: &applied.order,
                bad: order_bad,
                width: full - 14.0 - where_width,
                take_focus: false,
                clause: Clause::OrderBy,
                known: state.known.as_ref().map(|(_, known)| known),
                list: &mut state.order_list,
            },
        );
        if filter.changed {
            if where_bad {
                state.error = None;
            }
            state.read_rows(d, columns);
        }
        if order.changed && order_bad {
            state.error = None;
        }
        action = if filter.run || order.run {
            Some(BarAction::Apply)
        } else if filter.clear {
            Some(BarAction::ClearFilter)
        } else if order.clear {
            Some(BarAction::ClearOrder)
        } else if (filter.escape || order.escape) && state.open {
            Some(BarAction::Close)
        } else if filter.escape {
            Some(BarAction::RevertFilter)
        } else if order.escape {
            Some(BarAction::RevertOrder)
        } else {
            None
        };
    });
    if let Some(error) = &state.error {
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            // The server's words are code's; a connection's are said plainly.
            let font = if error.broken { sans(12.0) } else { mono(12.0) };
            ui.label(RichText::new(&error.message).font(font).color(p.err));
            ui.label(RichText::new("Still showing the last results.").font(sans(12.0)).color(p.muted));
        });
    }
    action
}

/// The panel, over the rows just under the bar, so the bar stays in view.
#[allow(clippy::too_many_arguments)]
pub fn panel(
    ui: &Ui,
    p: &Palette,
    state: &mut FilterBar,
    d: Dialect,
    columns: &[FilterColumn],
    top_right: Pos2,
    salt: u64,
    blocked: Option<&str>,
) -> Option<BarAction> {
    let mut action = None;
    let mut changed = false;
    let mut swap = None;
    // Over the rows but under its own dropdowns, whatever order clicks raise things in.
    Area::new(Id::unique(("filter-panel", salt)))
        .order(Order::Middle)
        .pivot(Align2::RIGHT_TOP)
        .fixed_pos(top_right)
        .show(ui.ctx(), |ui| {
            Frame::new()
                .fill(p.surface)
                .stroke(Stroke::new(1.0, p.border_strong))
                .corner_radius(10)
                .shadow(ui.visuals().popup_shadow)
                .show(ui, |ui| {
                    ui.set_width(470.0);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    Frame::new().inner_margin(Margin::symmetric(14, 12)).show(ui, |ui| {
                        describe_section(ui, p, state, blocked, &mut action, &mut swap);
                    });
                    rule(ui, p);
                    Frame::new().inner_margin(Margin::symmetric(14, 12)).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.horizontal(|ui| {
                            widgets::caps(ui, p, "Pick conditions");
                            if !state.too_much && widgets::plus_button(ui, p, "Add a condition").clicked() {
                                state.rows.push(Condition::blank(columns));
                                state.focus_row = Some(state.rows.len() - 1);
                            }
                            if !state.too_much && state.rows.len() > 1 {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let options = [(false, "Match all"), (true, "Match any")];
                                    changed |= widgets::segmented(ui, p, &mut state.any, &options);
                                });
                            }
                        });
                        if state.too_much {
                            ui.label(
                                RichText::new(
                                    "This filter has more than rows can show, such as brackets, a function, or \
                                     AND and OR together. Edit it in the bar above.",
                                )
                                .font(sans(12.5))
                                .color(p.muted),
                            );
                            if widgets::button(ui, p, Kind::Outline, "Start over with rows", true).clicked() {
                                state.too_much = false;
                                state.rows = vec![Condition::blank(columns)];
                                changed = true;
                            }
                        } else {
                            changed |= condition_rows(ui, p, state, columns, &mut action);
                        }
                    });
                    rule(ui, p);
                    Frame::new().fill(p.panel).inner_margin(Margin::symmetric(14, 10)).show(ui, |ui| {
                        let p = &p.on_panel();
                        ui.horizontal(|ui| {
                            if widgets::button(ui, p, Kind::Ghost, "Clear", true).clicked() {
                                action = Some(BarAction::Clear);
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if widgets::button_with_key(ui, p, Kind::Primary, "Apply", Some("↩"), true).clicked() {
                                    action = Some(BarAction::Apply);
                                }
                                if widgets::button(ui, p, Kind::Ghost, "Reset", true).clicked() {
                                    action = Some(BarAction::Reset);
                                }
                            });
                        });
                    });
                });
        });
    if changed {
        state.rows_changed(d, columns);
    }
    if let Some(value) = swap {
        state.swap_value(&value, d, columns);
    }
    if action.is_none() && !ui.ctx().any_popup_open() && ui.input(|i| i.key_pressed(Key::Escape)) {
        action = Some(BarAction::Close);
    }
    action
}

fn rule(ui: &mut Ui, p: &Palette) {
    let (rule, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(rule.x_range(), rule.center().y, Stroke::new(1.0, p.border));
}

/// The room between the edge of the Ask button and what's in it, and the spark's size.
const ASK_PAD: f32 = 14.0;
const ASK_SPARK: f32 = 13.0;

fn ask_size(ui: &Ui) -> egui::Vec2 {
    let word = ui.painter().layout_no_wrap("Ask".to_owned(), sans(12.5), Color32::PLACEHOLDER).size().x;
    vec2(ASK_PAD + word + 6.0 + ASK_SPARK + ASK_PAD, 32.0)
}

/// Ask, with the spark that marks the AI elsewhere after it.
fn ask_button(ui: &mut Ui, p: &Palette, enabled: bool) -> Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(ask_size(ui), sense);
    response.widget_info(|| WidgetInfo::labeled(egui::Role::Button, enabled, "Ask"));
    let hovered = enabled && response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let alpha = if enabled { 1.0 } else { 0.5 };
    let fill = if hovered { p.hov } else { p.surface };
    let stroke = Stroke::new(1.0, p.border_strong.gamma_multiply(alpha));
    ui.painter().rect(rect, 8, fill.gamma_multiply(alpha), stroke, StrokeKind::Inside);
    let galley = ui.painter().layout_no_wrap("Ask".to_owned(), sans(12.5), Color32::PLACEHOLDER);
    let y = rect.center().y;
    let word_width = galley.size().x;
    let at = egui::pos2(rect.left() + ASK_PAD, y - galley.size().y / 2.0);
    ui.painter().galley(at, galley, p.fg.gamma_multiply(alpha));
    let spark = egui::pos2(rect.left() + ASK_PAD + word_width + 6.0 + ASK_SPARK / 2.0, y);
    Icon::Spark.paint_sized(ui.painter(), spark, p.accent.gamma_multiply(alpha), ASK_SPARK);
    response.on_hover_text("Ask the AI to write this")
}

/// A value a column holds, to swap in for one it doesn't: smaller than a button,
/// as there may be several.
fn stored_value(ui: &mut Ui, p: &Palette, value: &str) -> Response {
    let galley = ui.painter().layout_no_wrap(value.to_owned(), sans(12.0), Color32::PLACEHOLDER);
    let (rect, response) = ui.allocate_exact_size(vec2(galley.size().x + 16.0, 24.0), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(egui::Role::Button, true, value));
    let hovered = response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let fill = if hovered { p.hov } else { p.surface };
    ui.painter().rect(rect, 6, fill, Stroke::new(1.0, p.border_strong), StrokeKind::Inside);
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, p.fg);
    response
}

/// A box to describe the rows in, and what the AI sees or what came of asking it.
fn describe_section(
    ui: &mut Ui,
    p: &Palette,
    state: &mut FilterBar,
    blocked: Option<&str>,
    action: &mut Option<BarAction>,
    swap: &mut Option<String>,
) {
    ui.spacing_mut().item_spacing.y = 6.0;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (mark, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
        Icon::Spark.paint_sized(ui.painter(), mark.center(), p.accent, 14.0);
        widgets::caps(ui, p, "Describe the rows you want");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::small_mark(ui, p, "×", "Close").clicked() {
                *action = Some(BarAction::Close);
            }
        });
    });
    if let Some(reason) = blocked {
        ui.label(RichText::new(reason).font(sans(12.0)).color(p.muted));
        if widgets::button(ui, p, Kind::Outline, "Open Settings → AI", true).clicked() {
            *action = Some(BarAction::OpenSettings);
        }
        return;
    }
    let asking = state.asking.is_some();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let ask = ask_size(ui).x;
        let edit = TextEdit::singleline(&mut state.describe)
            .id_salt("filter-describe")
            .font(sans(12.5))
            .interactive(!asking)
            .desired_width(ui.available_width() - ask - 6.0)
            .hint_text(RichText::new("In your own words").font(sans(12.5)).color(p.faint));
        let response = ui.add(edit);
        ui.ctx().accesskit_node_builder(response.id, |node| node.set_label("Describe the rows you want"));
        if std::mem::take(&mut state.focus_describe) {
            response.request_focus();
        }
        if response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            *action = Some(BarAction::Describe);
        }
        if ask_button(ui, p, !asking).clicked() {
            *action = Some(BarAction::Describe);
        }
    });
    // One height whatever it says, so what's below stays put as it goes from one to the next. Only
    // a complaint long enough to wrap takes more, as it has to be read.
    let height = ui.painter().layout_no_wrap("Ag".to_owned(), sans(12.0), Color32::PLACEHOLDER).size().y;
    let width = ui.available_width();
    if asking {
        // A row here would be a control's height, however little is in it.
        ui.allocate_ui_with_layout(vec2(width, height), Layout::left_to_right(Align::Center), |ui| {
            ui.set_height(height);
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.add(egui::Spinner::new().size(height.min(12.0)).color(p.accent));
            ui.label(RichText::new("Writing it…").font(sans(12.0)).color(p.muted));
        });
    } else if let Some(warning) = state.warning.as_ref().filter(|w| w.filter == state.filter) {
        ui.label(RichText::new(&warning.text).font(sans(12.0)).color(p.accent));
        if !warning.stored.is_empty() {
            // Its rows as tall as what's in them, not the taller one controls have elsewhere.
            ui.spacing_mut().interact_size.y = 24.0;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
                ui.label(RichText::new("Stored values:").font(sans(12.0)).color(p.muted));
                for value in &warning.stored {
                    if stored_value(ui, p, value).clicked() {
                        *swap = Some(value.clone());
                    }
                }
            });
        }
    } else if let Some(note) = &state.note {
        let color = if note.bad { p.err } else { p.ok };
        ui.label(RichText::new(&note.text).font(sans(12.0)).color(color));
    } else {
        let text = "The AI sees your words and the columns, never the rows.";
        ui.label(RichText::new(text).font(sans(12.0)).color(p.faint));
    }
}

/// The rows. Returns whether any changed.
fn condition_rows(
    ui: &mut Ui,
    p: &Palette,
    state: &mut FilterBar,
    columns: &[FilterColumn],
    action: &mut Option<BarAction>,
) -> bool {
    let mut changed = false;
    let mut remove = None;
    let focus = state.focus_row.take();
    for (index, row) in state.rows.iter_mut().enumerate() {
        let mut edited = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            let picked = ComboBox::from_id_salt(("filter-column", index))
                .icon(widgets::dropdown_chevron(p.muted))
                .selected_text(RichText::new(&row.column).font(mono(12.0)))
                .width(116.0)
                .show_ui(ui, |ui| {
                    let mut picked = None;
                    for column in columns {
                        let text = RichText::new(&column.name).font(mono(12.0));
                        if ui.selectable_label(column.name == row.column, text).clicked() {
                            picked = Some(column.name.clone());
                        }
                    }
                    picked
                });
            ui.ctx().accesskit_node_builder(picked.response.id, |node| node.set_label("Column"));
            if let Some(name) = picked.inner.flatten()
                && name != row.column
            {
                row.column = name;
                row.suit_column(columns);
                edited = true;
            }
            let column = columns.iter().find(|c| c.name == row.column);
            let mut ops = column.map_or_else(Vec::new, FilterColumn::ops);
            // Read from the bar, it can be one that isn't offered, such as `id IS NULL`. It's
            // what was typed, so it stays until another's picked: it was turned into `=`, and
            // the bar with it (until 2026-12-25).
            if !ops.contains(&row.op) {
                ops.push(row.op);
            }
            let picked = ComboBox::from_id_salt(("filter-op", index))
                .icon(widgets::dropdown_chevron(p.muted))
                .selected_text(RichText::new(row.op.label()).font(sans(12.0)))
                .width(96.0)
                .show_ui(ui, |ui| {
                    let mut picked = None;
                    for op in &ops {
                        let text = RichText::new(op.label()).font(sans(12.0));
                        if ui.selectable_label(*op == row.op, text).clicked() {
                            picked = Some(*op);
                        }
                    }
                    picked
                });
            ui.ctx().accesskit_node_builder(picked.response.id, |node| node.set_label("Condition"));
            if let Some(op) = picked.inner.flatten()
                && op != row.op
            {
                row.op = op;
                edited = true;
            }
            let placeholder = column.map_or("value", FilterColumn::placeholder);
            let values = row.op.values();
            let right = 26.0;
            let room = ui.available_width() - right;
            let mut value = |ui: &mut Ui, text: &mut String, width: f32, label: &str, take_focus: bool| {
                let edit = TextEdit::singleline(text)
                    .id_salt((label.to_owned(), index))
                    .font(mono(12.5))
                    .desired_width(width)
                    .hint_text(RichText::new(placeholder).font(mono(12.0)).color(p.faint));
                let response = ui.add(edit);
                ui.ctx().accesskit_node_builder(response.id, |node| node.set_label(label));
                edited |= response.changed();
                if take_focus {
                    response.request_focus();
                }
                if response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    *action = Some(BarAction::Apply);
                }
            };
            match values {
                1 => value(ui, &mut row.value, room, "Value", focus == Some(index)),
                2 => {
                    let each = (room - 34.0) / 2.0;
                    value(ui, &mut row.value, each, "From", focus == Some(index));
                    ui.label(RichText::new("and").font(sans(11.5)).color(p.muted));
                    value(ui, &mut row.second, each, "Up to", false);
                }
                _ => {}
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if widgets::small_mark(ui, p, "×", "Remove this condition").clicked() {
                    remove = Some(index);
                }
            });
        });
        if edited {
            row.words = None;
            changed = true;
        }
    }
    if let Some(index) = remove {
        state.rows.remove(index);
        if state.rows.is_empty() {
            state.rows.push(Condition::blank(columns));
        }
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn columns() -> Vec<FilterColumn> {
        let column = |name: &str, kind, nullable| FilterColumn {
            name: name.into(),
            kind,
            single: false,
            casts: true,
            double: false,
            binary: false,
            json: None,
            as_written: false,
            cell: None,
            nullable,
        };
        vec![
            column("id", ColumnKind::Number, false),
            column("plan", ColumnKind::Text, false),
            column("country", ColumnKind::Text, true),
            column("signed_up", ColumnKind::Date, false),
            column("mrr", ColumnKind::Number, true),
            column("active", ColumnKind::Boolean, false),
            column("Odd Name", ColumnKind::Text, true),
            column("tags", ColumnKind::Other, true),
        ]
    }

    fn row(column: &str, op: Op, value: &str, second: &str) -> Condition {
        let (value, second) = (value.into(), second.into());
        Condition { column: column.into(), op, value, second, words: None }
    }

    /// The rows a filter reads as, to be written by what's in their boxes, as each is once it's
    /// changed, and not as the words it was read from.
    fn read_rows(filter: &str, d: Dialect, columns: &[FilterColumn]) -> Option<(Vec<Condition>, bool)> {
        let (mut rows, any) = super::read_rows(filter, d, columns)?;
        // Until then they're those very words.
        let words: Vec<String> = rows.iter().map(|row| row.sql(d, columns).unwrap()).collect();
        let joined = words.join(if any { " OR " } else { " AND " });
        assert_eq!(rows_sql(&rows, any, d, columns), joined);
        // But for how the AND between them was typed.
        let pieces = |sql: &str| format!("{:?}", clause::tokens(sql, d)).to_uppercase();
        assert_eq!(pieces(&joined), pieces(filter));
        rows.iter_mut().for_each(|row| row.words = None);
        Some((rows, any))
    }

    /// A column of JSON is compared as JSON, and what's in it is looked for in its text.
    #[test]
    fn a_json_column_s_rows_are_written_and_read_back() {
        let of = |d, type_name: &str| {
            [FilterColumn::new(d, Can::of(d), &Column::for_tests("data", type_name, false), None)]
        };
        let (pg, my, lite, duck) = (Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb);
        let object = r#"{"a": 1}"#;
        for (d, type_name, op, value, sql) in [
            (pg, "jsonb", Op::Equal, object, r#"data = '{"a": 1}'"#),
            (pg, "json", Op::Equal, object, r#"data::jsonb = '{"a": 1}'"#),
            (pg, "json", Op::NotEqual, object, r#"data::jsonb <> '{"a": 1}'"#),
            (pg, "json", Op::Contains, "it's", "data::text ILIKE '%it''s%'"),
            (pg, "jsonb", Op::Contains, "a", "data::text ILIKE '%a%'"),
            (my, "json", Op::Equal, object, r#"data = CAST('{"a": 1}' AS JSON)"#),
            (my, "json", Op::NotEqual, "5", "data <> CAST('5' AS JSON)"),
            (my, "json", Op::Contains, "a", "CAST(data AS CHAR) LIKE '%a%'"),
            // Not JSON, it's the text in it.
            (my, "json", Op::Equal, "new", "data = 'new'"),
            // A time in it may be one, or text.
            (
                my,
                "json",
                Op::Equal,
                r#"{"at": "2026-12-27"}"#,
                r#"CAST(CAST(data AS CHAR) AS JSON) = CAST('{"at": "2026-12-27"}' AS JSON)"#,
            ),
            (lite, "JSON", Op::Equal, object, r#"data = '{"a": 1}'"#),
            (lite, "JSON", Op::Contains, "a", "data LIKE '%a%'"),
            (duck, "JSON", Op::Equal, object, r#"data = '{"a": 1}'"#),
            (duck, "JSON", Op::Contains, "a", "data ILIKE '%a%'"),
        ] {
            let columns = of(d, type_name);
            let written = row("data", op, value, "");
            assert_eq!(written.sql(d, &columns).as_deref(), Some(sql), "{d:?}");
            assert_eq!(read_rows(sql, d, &columns), Some((vec![written], false)), "{d:?}: {sql}");
            assert!(columns[0].ops().contains(&op), "{d:?}: {op:?}");
        }
        let menu = |d, type_name: &str, value| value_conditions(d, &of(d, type_name)[0], value);
        assert_eq!(
            menu(my, "json", Some("[1, 2]")),
            ["data = CAST('[1, 2]' AS JSON)", "data <> CAST('[1, 2]' AS JSON)"]
        );
        assert_eq!(menu(pg, "json", Some("null")), ["data::jsonb = 'null'", "data::jsonb <> 'null'"]);
        assert_eq!(menu(pg, "json", None), ["data IS NULL", "data IS NOT NULL"]);

        // What's typed another way isn't what a row would say, and is left as it is.
        for (d, type_name, sql) in [
            // Text beside MySQL's JSON is no object or number.
            (my, "json", r#"data = '{"a": 1}'"#),
            (my, "json", "data = '5'"),
            (my, "json", r#"data = CAST('{"at": "2026-12-27"}' AS JSON)"#),
            (my, "json", "CAST(data AS CHAR) = 'a'"),
            (my, "json", "CAST(data AS CHAR) IS NULL"),
            (my, "json", "CAST(CAST(data AS CHAR) AS JSON) LIKE '%a%'"),
            (pg, "json", "data = '5'"),
            (pg, "json", "data::jsonb IS NULL"),
            (pg, "json", "data::text = '5'"),
            (pg, "jsonb", "data::jsonb = '5'"),
            // Nor is another column's of another kind.
            (pg, "text", "data::text ILIKE '%a%'"),
            (my, "text", "CAST(data AS CHAR) LIKE '%a%'"),
            (my, "text", "data = CAST('{}' AS JSON)"),
        ] {
            assert_eq!(super::read_rows(sql, d, &of(d, type_name)), None, "{d:?}: {sql}");
        }
    }

    #[test]
    fn a_single_precision_column_takes_its_numbers_in_quotes() {
        let of = |d, type_name: &str| {
            [FilterColumn::new(d, Can::of(d), &Column::for_tests("r", type_name, true), None)]
        };
        let sql = |d, type_name: &str, r: Condition| r.sql(d, &of(d, type_name)).unwrap();
        let equal = || row("r", Op::Equal, "0.1", "");
        assert_eq!(sql(Dialect::Postgres, "real", equal()), "r = '0.1'");
        assert_eq!(sql(Dialect::Duckdb, "FLOAT", equal()), "r = '0.1'");
        let between = row("r", Op::Between, "0.1", "0.3");
        assert_eq!(sql(Dialect::Postgres, "real", between), "r BETWEEN '0.1' AND '0.3'");
        // Those that hold the number as it's written stay bare.
        for (d, type_name) in [
            (Dialect::Postgres, "double precision"),
            (Dialect::Postgres, "numeric(10,2)"),
            (Dialect::Duckdb, "DOUBLE"),
            (Dialect::Mysql, "double"),
            (Dialect::Mysql, "decimal(10,2)"),
            (Dialect::Sqlite, "REAL"),
            (Dialect::Sqlite, "FLOAT"),
        ] {
            assert_eq!(sql(d, type_name, equal()), "r = 0.1", "{type_name}");
        }
    }

    /// ClickHouse's: 26.3 reads one in quotes a step off, beside a single or a double, and gets a
    /// decimal's right. The row reads each back, and writes the same again.
    #[test]
    fn clickhouse_s_numbers_are_written_as_it_reads_them_exactly() {
        let d = Dialect::Clickhouse;
        let long = "12345678901234568000";
        for (type_name, number, written) in [
            ("Float32", "1.18", "CAST(1.18 AS FLOAT)"),
            ("Nullable(Float32)", "-1e-7", "CAST(-1e-7 AS FLOAT)"),
            ("Float32", "12.5", "12.5"),
            // The largest, as it's shown, and one there isn't.
            ("Float32", "3.4028235e38", "CAST(3.4028235e38 AS FLOAT)"),
            ("Float32", "1e39", "1e39"),
            ("Float64", "1.14", "1.14"),
            ("LowCardinality(Nullable(Float64))", "-1.5e300", "-1.5e300"),
            ("Float64", "20", "20"),
            ("Float64", long, "12345678901234568000.0"),
            ("Float64", "nan", "'nan'"),
            ("Float64", "-inf", "'-inf'"),
            ("Float32", "inf", "'inf'"),
            ("Decimal(9, 2)", "1.14", "'1.14'"),
            ("UInt64", "20", "20"),
            ("UInt64", "18446744073709551615", "'18446744073709551615'"),
        ] {
            let columns = [FilterColumn::new(d, Can::of(d), &Column::for_tests("r", type_name, true), None)];
            let sql = row("r", Op::Equal, number, "").sql(d, &columns).unwrap();
            assert_eq!(sql, format!("r = {written}"), "{type_name}");
            let (mut read, any) = read_rows(&sql, d, &columns).unwrap();
            read.iter_mut().for_each(|row| row.words = None);
            assert_eq!(rows_sql(&read, any, d, &columns), sql, "{type_name}");
        }
    }

    /// A `FLOAT` of MySQL's, on a server that can make a number one, or can't.
    fn float(type_name: &str, casts: bool) -> Vec<FilterColumn> {
        let d = Dialect::Mysql;
        let can = Can { float_casts: casts, ..Can::of(d) };
        let of = |name: &str, type_name: &str| {
            FilterColumn::new(d, can, &Column::for_tests(name, type_name, true), None)
        };
        vec![of("f", type_name), of("id", "int"), of("d", "double")]
    }

    #[test]
    fn mysql_s_float_takes_a_number_it_can_be_the_same_as() {
        let d = Dialect::Mysql;
        // The number, with a cast, and to its last digit where there's none.
        for (number, cast, digits) in [
            ("19.99", "CAST(19.99 AS FLOAT)", "19.989999771118164"),
            ("-0.1", "CAST(-0.1 AS FLOAT)", "-0.10000000149011612"),
            ("1234567.8", "CAST(1234567.8 AS FLOAT)", "1234567.75"),
            ("16777217", "CAST(16777217 AS FLOAT)", "16777216.0"),
            ("1.2345678e-5", "CAST(1.2345678e-5 AS FLOAT)", "1.2345678442216013e-5"),
            ("1.4013e-45", "CAST(1.4013e-45 AS FLOAT)", "1.401298464324817e-45"),
            // One it has just as it's written.
            ("12.5", "12.5", "12.5"),
            ("20", "20", "20"),
            ("0", "0", "0"),
            ("1234568", "1234568", "1234568"),
            ("0000000012.5", "0000000012.5", "0000000012.5"),
            ("19.989999771118164", "19.989999771118164", "19.989999771118164"),
            ("3.4028234663852886e38", "3.4028234663852886e38", "3.4028234663852886e38"),
            // Past the most a FLOAT can be, which the cast refuses.
            ("3.4028235e38", "3.4028235e38", "3.4028235e38"),
            ("1e40", "1e40", "1e40"),
            // The cast has the one next to it.
            ("7.038531e-26", "7.038530691851209e-26", "7.038530691851209e-26"),
            // No number.
            ("cheap", "'cheap'", "'cheap'"),
        ] {
            for (casts, sql) in [(true, cast), (false, digits)] {
                for type_name in ["float", "FLOAT unsigned", "float(10,2)", "float(10,2) unsigned zerofill"] {
                    let cols = float(type_name, casts);
                    let wanted = ["=", "<>", ">", "<"].map(|op| format!("f {op} {sql}"));
                    assert_eq!(value_conditions(d, &cols[0], Some(number)), wanted, "{type_name}");
                    let between = row("f", Op::Between, number, "20").sql(d, &cols).unwrap();
                    assert_eq!(between, format!("f BETWEEN {sql} AND 20"));
                    // Not in the columns beside it.
                    let other = row("d", Op::Equal, number, "").sql(d, &cols).unwrap();
                    assert!(!other.contains("CAST"), "{other}");
                }
            }
        }
    }

    #[test]
    fn mysql_s_float_comes_back_to_its_box_as_it_was_typed() {
        let d = Dialect::Mysql;
        let cols = float("float", true);
        for (sql, boxes) in [
            ("f = CAST(19.99 AS FLOAT)", vec![row("f", Op::Equal, "19.99", "")]),
            ("f <> CAST(-1.2345678e-5 AS FLOAT)", vec![row("f", Op::NotEqual, "-1.2345678e-5", "")]),
            (
                "f >= CAST(0.1 AS FLOAT) AND id = 5",
                vec![row("f", Op::GreaterOrEqual, "0.1", ""), row("id", Op::Equal, "5", "")],
            ),
            ("f BETWEEN CAST(0.1 AS FLOAT) AND 12.5", vec![row("f", Op::Between, "0.1", "12.5")]),
        ] {
            assert_eq!(read_rows(sql, d, &cols), Some((boxes.clone(), false)), "{sql}");
            assert_eq!(rows_sql(&boxes, false, d, &cols), sql);
        }
        // Written another way, it's the same number once it's written again.
        let typed = read_rows("f = cast( 19.99 as float )", d, &cols).unwrap().0;
        assert_eq!(rows_sql(&typed, false, d, &cols), "f = CAST(19.99 AS FLOAT)");
        // To the last digit, where that's how it's written.
        let old = float("float", false);
        let sql = "f = 19.989999771118164 AND id = 5";
        let (rows, any) = read_rows(sql, d, &old).unwrap();
        assert_eq!(rows[0].value, "19.989999771118164");
        assert_eq!(rows_sql(&rows, any, d, &old), sql);
        // A box of another column's can't say it.
        for sql in ["id = CAST(19.99 AS FLOAT)", "d = CAST(19.99 AS FLOAT)", "f = CAST(19.99 AS DOUBLE)"] {
            assert_eq!(read_rows(sql, d, &cols), None, "{sql}");
        }
    }

    #[test]
    fn a_number_with_an_exponent_comes_back_to_its_box() {
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse] {
            let cols =
                [FilterColumn::new(d, Can::of(d), &Column::for_tests("n", "double precision", true), None)];
            for (sql, quoted) in [
                ("n = 1.2345678901234568e16", "n = '1.2345678901234568e16'"),
                ("n > -1.0e+300", "n > '-1.0e+300'"),
                ("n BETWEEN 1e-7 AND 1E5", "n BETWEEN '1e-7' AND '1E5'"),
            ] {
                // ClickHouse takes a number bare only where it's read exactly.
                let sql = match d {
                    Dialect::Clickhouse => quoted,
                    Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => sql,
                };
                let (rows, any) = read_rows(sql, d, &cols).unwrap();
                assert_eq!(rows_sql(&rows, any, d, &cols), sql);
            }
        }
    }

    #[test]
    fn bytes_go_as_bytes_and_come_back() {
        let d = Dialect::Mysql;
        let of = |name: &str, type_name: &str| {
            FilterColumn::new(d, Can::of(d), &Column::for_tests(name, type_name, false).in_bytes(), None)
        };
        let cols = [
            of("b", "bit(8)"),
            of("raw", "blob"),
            FilterColumn::new(d, Can::of(d), &Column::for_tests("n", "int", true), None),
        ];
        for (column, shown, sql) in [
            ("b", "0x5", "b = 0x05"),
            ("b", "0x31", "b = 0x31"),
            ("b", "5", "b = '5'"),
            ("raw", "0xDEADBEEF", "raw = 0xDEADBEEF"),
            ("raw", "0x", "raw = ''"),
            // Not hex, so the letters themselves.
            ("raw", "abc", "raw = 'abc'"),
            ("raw", "0xyz", "raw = '0xyz'"),
        ] {
            let of = cols.iter().find(|c| c.name == column).unwrap();
            assert_eq!(value_conditions(d, of, Some(shown))[0], sql);
            assert_eq!(row(column, Op::Equal, shown, "").sql(d, &cols).unwrap(), sql);
        }
        // Read back into rows, and written again as it was.
        for sql in ["b = 0x05", "raw <> 0xDEADBEEF AND b = 0x00", "raw = ''", "raw = 'abc' OR b = '5'"] {
            let (rows, any) = read_rows(sql, d, &cols).unwrap();
            assert_eq!(rows_sql(&rows, any, d, &cols), sql);
        }
        // A box can't say these: the letters 0x05, and bytes for a number.
        for sql in ["raw = '0x05'", "n = 0x05", "b = X'05'"] {
            assert_eq!(read_rows(sql, d, &cols), None, "{sql}");
        }
    }

    /// SQLite's are bytes by the value, whatever the column's type: a cell says which it has,
    /// and in the panel's rows it's what the column was declared for.
    #[test]
    fn sqlite_s_bytes_go_as_bytes_and_come_back() {
        let d = Dialect::Sqlite;
        let of = |name: &str, type_name: &str| {
            FilterColumn::new(d, Can::of(d), &Column::for_tests(name, type_name, false), None)
        };
        let cols = [of("raw", "BLOB"), of("words", "TEXT")];
        for column in &cols {
            let name = &column.name;
            for (form, sql) in
                [(Form::Bytes, "X'AB'"), (Form::Text, "'X''AB'''"), (Form::Garbled, "CAST(X'AB' AS TEXT)")]
            {
                let cell = column.clone().holding(form);
                let wanted = [format!("{name} = {sql}"), format!("{name} <> {sql}")];
                assert_eq!(value_conditions(d, &cell, Some("X'AB'")), wanted);
            }
        }
        for (column, value, sql) in [
            ("raw", "X'AB'", "raw = X'AB'"),
            ("raw", "0xAB", "raw = X'AB'"),
            ("raw", "X''", "raw = X''"),
            ("raw", "abc", "raw = 'abc'"),
            ("raw", "0xABC", "raw = '0xABC'"),
            ("words", "X'AB'", "words = 'X''AB'''"),
            ("words", "0xAB", "words = '0xAB'"),
        ] {
            assert_eq!(row(column, Op::Equal, value, "").sql(d, &cols).unwrap(), sql);
        }
        for (sql, boxed) in [
            ("raw = X'AB'", "X'AB'"),
            ("raw <> X'' AND words = 'X''AB'''", "X''"),
            ("raw = 'abc' OR words = '0xAB'", "abc"),
            // Letters that read as bytes there, unless they're in quotes.
            ("raw = 'X''AB'''", "'X''AB'''"),
            ("raw = '0xAB'", "'0xAB'"),
        ] {
            let (rows, any) = read_rows(sql, d, &cols).unwrap();
            assert_eq!(rows[0].value, boxed);
            assert_eq!(rows_sql(&rows, any, d, &cols), sql);
        }
        // A box can't say it: bytes in a column for text.
        assert_eq!(read_rows("words = X'AB'", d, &cols), None);
    }

    /// SQLite's columns that hold anything, and one of each kind that doesn't.
    fn of_anything() -> Vec<FilterColumn> {
        let d = Dialect::Sqlite;
        let of = |name: &str, type_name: &str| {
            let numeric = browse::is_numeric(type_name);
            FilterColumn::new(d, Can::of(d), &Column::for_tests(name, type_name, numeric), None)
        };
        vec![of("total", ""), of("raw", "BLOB"), of("a", "ANY"), of("words", "TEXT"), of("price", "REAL")]
    }

    /// In a column with no type 5 and '5' are two values, and each cell says which it has.
    #[test]
    fn a_cell_s_value_is_written_as_what_it_is() {
        let d = Dialect::Sqlite;
        let cols = of_anything();
        let offers = |name: &str, form, shown: &str| {
            let column = cols.iter().find(|c| c.name == name).unwrap().clone().holding(form);
            value_conditions(d, &column, Some(shown))
        };
        for name in ["total", "raw", "a"] {
            for (shown, sql) in [
                ("5", "5"),
                ("10.0", "10.0"),
                ("-0.30000000000000004", "-0.30000000000000004"),
                ("1.0e+300", "1.0e+300"),
                ("Inf", "9e999"),
                ("-Inf", "-9e999"),
            ] {
                let wanted = ["=", "<>", ">", "<"].map(|op| format!("{name} {op} {sql}"));
                assert_eq!(offers(name, Form::Number, shown), wanted);
            }
            for (shown, sql) in
                [("5", "'5'"), ("007", "'007'"), ("Inf", "'Inf'"), ("it's", "'it''s'"), ("'5'", "'''5'''")]
            {
                let wanted = ["=", "<>"].map(|op| format!("{name} {op} {sql}"));
                assert_eq!(offers(name, Form::Text, shown), wanted);
            }
            assert_eq!(offers(name, Form::Bytes, "X'35'")[0], format!("{name} = X'35'"));
            assert_eq!(offers(name, Form::Garbled, "X'FF'")[0], format!("{name} = CAST(X'FF' AS TEXT)"));
        }
        // Where the type makes one of the other, as they were, but for infinity.
        assert_eq!(offers("words", Form::Text, "5"), ["words = '5'", "words <> '5'"]);
        assert_eq!(offers("price", Form::Number, "19.99")[0], "price = 19.99");
        assert_eq!(offers("price", Form::Number, "Inf")[0], "price = 9e999");
    }

    #[test]
    fn a_number_typed_for_a_column_of_anything_is_one_unless_it_s_in_quotes() {
        let d = Dialect::Sqlite;
        let cols = of_anything();
        for name in ["total", "raw", "a"] {
            let sql = |op, typed: &str| row(name, op, typed, "").sql(d, &cols).unwrap();
            for (typed, wanted) in [
                ("5", "5"),
                (" 5 ", "5"),
                ("-4.50", "-4.50"),
                ("0", "0"),
                ("0.5", "0.5"),
                (".5", ".5"),
                ("1e3", "1e3"),
                ("'5'", "'5'"),
                ("' 5'", "' 5'"),
                ("''", "''"),
                ("'it''s'", "'it''s'"),
                ("'''5'''", "'''5'''"),
                // Words, with or without them.
                ("abc", "'abc'"),
                ("'abc'", "'abc'"),
                ("it's", "'it''s'"),
                // Quotes that aren't around it all are its own.
                ("'tis", "'''tis'"),
                ("'a' or 'b'", "'''a'' or ''b'''"),
                ("\"5\"", "'\"5\"'"),
                // No number shows as these, so they're text.
                ("007", "'007'"),
                ("-007", "'-007'"),
                ("02134", "'02134'"),
                ("+14155550100", "'+14155550100'"),
                ("Inf", "'Inf'"),
                ("nan", "'nan'"),
                ("1,200", "'1,200'"),
                ("2026-01-31", "'2026-01-31'"),
                ("true", "'true'"),
            ] {
                assert_eq!(sql(Op::Equal, typed), format!("{name} = {wanted}"), "{typed}");
            }
            assert_eq!(sql(Op::Greater, "10"), format!("{name} > 10"));
            let between = row(name, Op::Between, "1", "'9'").sql(d, &cols).unwrap();
            assert_eq!(between, format!("{name} BETWEEN 1 AND '9'"));
            // A pattern's text either way.
            assert_eq!(sql(Op::Contains, "5"), format!("{name} LIKE '%5%'"));
            assert_eq!(sql(Op::StartsWith, "'5'"), format!("{name} LIKE '5%'"));
            assert_eq!(sql(Op::EndsWith, "'''5'''"), format!("{name} LIKE '%''5'''"));
        }
        // Elsewhere quotes are part of what's typed, as they were.
        let words = |op| row("words", op, "'5'", "").sql(d, &cols).unwrap();
        assert_eq!(words(Op::Equal), "words = '''5'''");
        assert_eq!(words(Op::Contains), "words LIKE '%''5''%'");
        assert_eq!(row("words", Op::Equal, "5", "").sql(d, &cols).unwrap(), "words = '5'");
        assert_eq!(row("price", Op::Equal, "007", "").sql(d, &cols).unwrap(), "price = 007");
    }

    #[test]
    fn a_column_of_anything_comes_back_to_its_box_as_the_same_value() {
        let d = Dialect::Sqlite;
        let cols = of_anything();
        for (value, boxed) in [
            ("5", "5"),
            ("-10.0", "-10.0"),
            ("9e999", "9e999"),
            ("'5'", "'5'"),
            ("'-1e5'", "'-1e5'"),
            ("' 5'", "' 5'"),
            ("' abc '", "' abc '"),
            ("''", "''"),
            ("'''5'''", "'''5'''"),
            ("'abc'", "abc"),
            ("'it''s'", "it's"),
            ("'''tis'", "'tis"),
            ("'007'", "007"),
            ("'+1'", "+1"),
            ("'true'", "true"),
        ] {
            for name in ["total", "raw", "a"] {
                for op in ["=", "<>", ">", ">=", "<", "<="] {
                    let sql = format!("{name} {op} {value}");
                    let (rows, any) = read_rows(&sql, d, &cols).unwrap_or_else(|| panic!("{sql}"));
                    assert_eq!(rows[0].value, boxed, "{sql}");
                    assert_eq!(rows_sql(&rows, any, d, &cols), sql);
                    // The panel turns a condition it doesn't offer into another.
                    let column = cols.iter().find(|c| c.name == name).unwrap();
                    assert!(column.ops().contains(&rows[0].op), "{sql}");
                }
                let sql = format!("{name} BETWEEN {value} AND {value}");
                let (rows, any) = read_rows(&sql, d, &cols).unwrap();
                assert_eq!((rows[0].value.as_str(), rows[0].second.as_str()), (boxed, boxed));
                assert_eq!(rows_sql(&rows, any, d, &cols), sql);
            }
        }
        for sql in ["total LIKE '%5%'", "raw LIKE '''5''%'", "a LIKE '%''5'''", "words LIKE '%''5''%'"] {
            let (rows, any) = read_rows(sql, d, &cols).unwrap();
            assert_eq!(rows_sql(&rows, any, d, &cols), sql);
        }
        // What a box would make another value of isn't in one.
        for sql in ["total = 007", "total = true", "total = X'35'", "a > 00", "total = other"] {
            assert_eq!(read_rows(sql, d, &cols), None, "{sql}");
        }
    }

    #[test]
    fn rows_write_sql_for_their_database() {
        let (cols, pg, my) = (columns(), Dialect::Postgres, Dialect::Mysql);
        let sql = |r: Condition, d| r.sql(d, &cols);
        assert_eq!(sql(row("plan", Op::Equal, "scale", ""), pg).unwrap(), "plan = 'scale'");
        assert_eq!(sql(row("mrr", Op::Greater, "300", ""), pg).unwrap(), "mrr > 300");
        assert_eq!(sql(row("mrr", Op::Greater, "lots", ""), pg).unwrap(), "mrr > 'lots'");
        assert_eq!(sql(row("active", Op::Equal, "true", ""), pg).unwrap(), "active = true");
        assert_eq!(sql(row("plan", Op::Contains, "ale", ""), pg).unwrap(), "plan ILIKE '%ale%'");
        assert_eq!(sql(row("plan", Op::Contains, "ale", ""), my).unwrap(), "plan LIKE '%ale%'");
        assert_eq!(sql(row("plan", Op::StartsWith, "s", ""), pg).unwrap(), "plan ILIKE 's%'");
        assert_eq!(sql(row("plan", Op::EndsWith, "e", ""), pg).unwrap(), "plan ILIKE '%e'");
        assert_eq!(sql(row("country", Op::IsNull, "ignored", ""), pg).unwrap(), "country IS NULL");
        assert_eq!(sql(row("Odd Name", Op::NotEqual, "x", ""), my).unwrap(), "`Odd Name` <> 'x'");
        assert_eq!(
            sql(row("signed_up", Op::Between, "2026-01-01", "2026-12-31"), pg).unwrap(),
            "signed_up BETWEEN '2026-01-01' AND '2026-12-31'"
        );
        assert_eq!(sql(row("plan", Op::Equal, "it's", ""), pg).unwrap(), "plan = 'it''s'");
        // Not finished yet.
        assert_eq!(sql(row("plan", Op::Equal, "  ", ""), pg), None);
        assert_eq!(sql(row("mrr", Op::Between, "1", ""), pg), None);
    }

    #[test]
    fn rows_leave_out_those_not_finished() {
        let (cols, d) = (columns(), Dialect::Postgres);
        let rows = [
            row("plan", Op::Equal, "scale", ""),
            row("mrr", Op::Greater, "", ""),
            row("id", Op::Less, "9", ""),
        ];
        assert_eq!(rows_sql(&rows, false, d, &cols), "plan = 'scale' AND id < 9");
        assert_eq!(rows_sql(&rows, true, d, &cols), "plan = 'scale' OR id < 9");
    }

    #[test]
    fn what_rows_write_they_read_back() {
        let cols = columns();
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite] {
            for (rows, any) in [
                (vec![row("plan", Op::Equal, "scale", "")], false),
                (vec![row("plan", Op::Equal, "scale", ""), row("mrr", Op::Greater, "300", "")], false),
                (vec![row("plan", Op::NotEqual, "a", ""), row("id", Op::LessOrEqual, "-4.5", "")], true),
                (
                    vec![
                        row("signed_up", Op::Between, "2026-01-01", "2026-12-31"),
                        row("id", Op::Greater, "1", ""),
                    ],
                    false,
                ),
                (vec![row("country", Op::IsNull, "", ""), row("mrr", Op::IsNotNull, "", "")], true),
                (
                    vec![
                        row("plan", Op::Contains, "ale", ""),
                        row("plan", Op::StartsWith, "s", ""),
                        row("plan", Op::EndsWith, "e", ""),
                    ],
                    false,
                ),
                (vec![row("plan", Op::Equal, "A and B or it's", "")], false),
                (vec![row("Odd Name", Op::Equal, "x", ""), row("active", Op::Equal, "false", "")], false),
            ] {
                let sql = rows_sql(&rows, any, d, &cols);
                assert_eq!(read_rows(&sql, d, &cols), Some((rows.clone(), any)), "{sql}");
            }
        }
    }

    #[test]
    fn rows_say_when_a_filter_is_too_much_for_them() {
        let (cols, d) = (columns(), Dialect::Postgres);
        for sql in [
            "(plan = 'scale' OR id = 1) AND mrr > 1",
            "plan = 'a' AND id = 1 OR mrr > 1",
            "lower(plan) = 'a'",
            "mrr + 1 > 2",
            "nope = 1",
            "plan IN ('a', 'b')",
            "plan LIKE 'exact'",
            "plan NOT LIKE '%a%'",
            "plan = other_column",
            "plan = 'a' AND",
            "plan",
        ] {
            assert_eq!(read_rows(sql, d, &cols), None, "{sql}");
        }
        assert_eq!(
            read_rows("PLAN = 'a' and ID != 2", d, &cols).unwrap().0,
            [row("plan", Op::Equal, "a", ""), row("id", Op::NotEqual, "2", "")]
        );
    }

    #[test]
    fn a_column_offers_what_suits_it() {
        let cols = columns();
        let ops = |name: &str| cols.iter().find(|c| c.name == name).unwrap().ops();
        assert!(ops("plan").contains(&Op::Contains));
        // Text has an order too: names from A to F.
        assert!([Op::Greater, Op::LessOrEqual, Op::Between].iter().all(|op| ops("plan").contains(op)));
        assert!(!ops("plan").contains(&Op::IsNull), "it can't be NULL");
        assert!(ops("country").contains(&Op::IsNull));
        assert!(ops("mrr").contains(&Op::Between));
        assert!(!ops("mrr").contains(&Op::Contains));
        assert!(ops("signed_up").contains(&Op::Greater));
        assert_eq!(ops("tags"), [Op::Equal, Op::NotEqual, Op::IsNull, Op::IsNotNull]);
    }

    /// Changing one row wrote the others again from their boxes, and some came out as another
    /// condition, or as none (until 2026-12-25).
    #[test]
    fn a_row_is_written_as_it_was_typed_until_it_s_changed() {
        let cols = columns();
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse] {
            for typed in [
                "plan = ''",
                "plan <> ''",
                "plan != 'a'",
                "plan = ' x '",
                "plan LIKE '%x%'",
                "plan like '% x%'",
                "plan ILIKE 'x%'",
                "plan LIKE '%%'",
                "plan LIKE 'a_b%'",
                "plan BETWEEN '' AND 'b'",
                "plan = 5",
                "active = 1",
                "active = 'true'",
                "mrr = '5'",
                "mrr=5",
                "tags = 5",
                "id LIKE '%5'",
                "id  is  null",
                "\"Odd Name\" = 'OR'",
                "PLAN = 'it''s'",
            ] {
                for (joiner, any) in [(" AND ", false), (" OR ", true)] {
                    let filter = [typed, "id = 7", typed].join(joiner);
                    let (mut rows, read_any) = super::read_rows(&filter, d, &cols).unwrap();
                    assert_eq!((rows.len(), read_any), (3, any), "{filter}");
                    assert_eq!(rows_sql(&rows, any, d, &cols), filter);
                    // The one between them changed, and then another added and not finished.
                    rows[1] = row("id", Op::Greater, "8", "");
                    rows.push(Condition::blank(&cols));
                    let wanted = [typed, "id > 8", typed].join(joiner);
                    assert_eq!(rows_sql(&rows, any, d, &cols), wanted);
                    // Joined the other way, and with the first gone.
                    rows.remove(0);
                    let other = if any { " AND " } else { " OR " };
                    assert_eq!(rows_sql(&rows, !any, d, &cols), ["id > 8", typed].join(other));
                }
            }
        }
    }

    #[test]
    fn a_row_keeps_its_condition_for_a_column_that_offers_it() {
        let cols = columns();
        for (op, column, then) in [
            (Op::Greater, "plan", Op::Greater),
            (Op::Between, "mrr", Op::Between),
            (Op::Contains, "country", Op::Contains),
            (Op::IsNull, "country", Op::IsNull),
            (Op::Contains, "mrr", Op::Equal),
            (Op::Greater, "active", Op::Equal),
            (Op::IsNull, "id", Op::Equal),
            (Op::Between, "gone", Op::Equal),
        ] {
            let mut row = row(column, op, "1", "2");
            row.suit_column(&cols);
            assert_eq!(row, Condition { op: then, ..row.clone() }, "{op:?} on {column}");
        }
    }

    #[test]
    fn another_condition_keeps_the_filter_s_meaning() {
        let d = Dialect::Postgres;
        assert_eq!(with_condition("", d, "a = 1"), "a = 1");
        assert_eq!(with_condition("b = 2", d, "a = 1"), "b = 2 AND a = 1");
        assert_eq!(with_condition("b = 2 OR c = 3", d, "a = 1"), "(b = 2 OR c = 3) AND a = 1");
        assert_eq!(with_condition("name = 'x or y'", d, "a = 1"), "name = 'x or y' AND a = 1");
        // Read as its own database does: a cast isn't more than rows can show, nor is the OR
        // in this text one that joins.
        let my = Dialect::Mysql;
        let float = "f = CAST(19.99 AS FLOAT)";
        assert_eq!(with_condition(float, my, "a = 1"), format!("{float} AND a = 1"));
        assert_eq!(with_condition("a = 'it\\' or'", my, float), format!("a = 'it\\' or' AND {float}"));
        assert_eq!(
            with_condition("f > CAST(0.1 AS FLOAT) OR a = 2", my, float),
            format!("(f > CAST(0.1 AS FLOAT) OR a = 2) AND {float}")
        );
    }

    #[test]
    fn an_answer_is_read_only_if_it_can_go_in_the_bar() {
        let written = |filter: &str, order: &str| Written { filter: filter.into(), order: order.into() };
        assert_eq!(
            read_written(r#"{"where": "plan = 'scale'", "order_by": "mrr DESC"}"#, Dialect::Postgres),
            Ok(written("plan = 'scale'", "mrr DESC"))
        );
        // However it's wrapped, and with the words it was told to leave out.
        assert_eq!(
            read_written(
                "Here you go:\n```json\n{\"where\": \"WHERE a = 1;\", \"order_by\": \"order by b\"}\n```",
                Dialect::Postgres
            ),
            Ok(written("a = 1", "b"))
        );
        assert_eq!(
            read_written(r#"{"where": "", "order_by": "mrr"}"#, Dialect::Postgres),
            Ok(written("", "mrr"))
        );
        assert_eq!(read_written(r#"{"where": "a = 1"}"#, Dialect::Postgres), Ok(written("a = 1", "")));

        assert_eq!(
            read_written(r#"{"error": "There's no country column."}"#, Dialect::Postgres).unwrap_err(),
            "There's no country column."
        );
        for bad in
            ["no JSON here", "} backwards {", r#"{"where": "#, r#"{"where": "", "order_by": ""}"#, "{}"]
        {
            assert!(read_written(bad, Dialect::Postgres).is_err(), "{bad}");
        }
        for unsafe_clause in [
            r#"{"where": "1 = 1; DROP TABLE t"}"#,
            r#"{"where": "1 = 1 -- rest"}"#,
            r#"{"order_by": "a /* rest"}"#,
            r#"{"where": "a = (1"}"#,
        ] {
            let error = read_written(unsafe_clause, Dialect::Postgres).unwrap_err();
            assert!(error.starts_with("What the AI wrote can't go in the bar."), "{error}");
        }
    }

    #[test]
    fn a_header_goes_ascending_descending_then_off() {
        let d = Dialect::Postgres;
        assert_eq!(next_order("", d, "mrr"), "mrr ASC");
        assert_eq!(next_order("mrr ASC", d, "mrr"), "mrr DESC");
        assert_eq!(next_order("mrr", d, "mrr"), "mrr DESC");
        assert_eq!(next_order("mrr DESC", d, "mrr"), "");
        assert_eq!(next_order("plan DESC", d, "mrr"), "mrr ASC");
        // Several terms give way to the one clicked.
        assert_eq!(next_order("mrr DESC, plan", d, "mrr"), "mrr ASC");
        assert_eq!(next_order("lower(name)", d, "mrr"), "mrr ASC");
    }

    #[test]
    fn a_value_offers_conditions_to_suit_it() {
        let (cols, d) = (columns(), Dialect::Postgres);
        let of = |name: &str| cols.iter().find(|c| c.name == name).unwrap();
        assert_eq!(value_conditions(d, of("plan"), Some("scale")), ["plan = 'scale'", "plan <> 'scale'"]);
        assert_eq!(
            value_conditions(d, of("mrr"), Some("9.5")),
            ["mrr = 9.5", "mrr <> 9.5", "mrr > 9.5", "mrr < 9.5"]
        );
        assert_eq!(value_conditions(d, of("country"), None), ["country IS NULL", "country IS NOT NULL"]);
    }
}
