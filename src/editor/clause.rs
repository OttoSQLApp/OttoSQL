//! What autocomplete offers in a condition or a sort that's typed on its own: the Where and Order
//! by bars above a table's rows (WS-4). The names and values are what a query tab offers in the
//! same place ([`complete::suggest`]), less what a bar can't take: other tables, and functions
//! that aren't of one row. The words that can come there (`and`, `is null`, `desc`) are found
//! here, as a bar has far fewer of them than a statement does.

use std::collections::{BTreeSet, HashMap};

use super::complete::{
    self, OF_THIS_DATABASE, Offer, Routine, SchemaIndex, Suggestion, SuggestionKind, TYPE, enclosing,
    in_case_of, word_at,
};
use super::functions;
use super::matching::{How, Typed};
use super::scope::{closing, innermost_open, is, is_any, text_of};
use super::sql::{self, Dialect, Kind, Token};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clause {
    Where,
    OrderBy,
}

impl Clause {
    fn words(self) -> &'static str {
        match self {
            Clause::Where => "where",
            Clause::OrderBy => "order by",
        }
    }
}

/// A column of the table whose rows are on show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownColumn {
    pub name: String,
    /// As the database says it, which has an enum's values.
    pub type_name: String,
    /// As it's shown beside the name.
    pub label: String,
}

/// What a table's bars have to offer.
pub struct Known {
    /// The table, as SQL.
    table: String,
    schema: SchemaIndex,
    /// By a column's name as SQL, in lower case, what's said beside it.
    labels: HashMap<String, String>,
    /// The columns, in lower case, whose values are only those its rows have shown.
    seen: BTreeSet<String>,
    /// What may still bring more to offer.
    coming: Coming,
}

/// What's still being read of a table or its database.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Coming {
    /// The table's definition, with the values its columns can have.
    pub definition: bool,
    /// The database's own functions.
    pub functions: bool,
}

impl Coming {
    pub fn any(self) -> bool {
        self.definition || self.functions
    }
}

/// What's said beside a value that the table's definition doesn't have.
const SEEN: &str = "in these rows";

/// Columns, and the values each can have.
pub type ColumnValues = Vec<(String, Vec<String>)>;

impl Known {
    /// Of the columns that aren't `defined` to have certain values, those `seen` in the rows are
    /// offered. No `routines`: the database's own functions are still being read.
    pub fn new(
        table: &str,
        columns: Vec<KnownColumn>,
        defined: ColumnValues,
        seen: ColumnValues,
        routines: Option<Vec<Routine>>,
        dialect: Dialect,
    ) -> Self {
        let mut schema = SchemaIndex::new(vec![table.to_owned()]);
        let label = |c: &KnownColumn| (dialect.identifier(&c.name).to_lowercase(), c.label.clone());
        let labels = columns.iter().map(label).collect();
        schema.set_columns(table, columns.into_iter().map(|c| (c.name, c.type_name)).collect());
        let is_defined = |name: &str| defined.iter().any(|(column, _)| column.eq_ignore_ascii_case(name));
        let only_seen: ColumnValues =
            seen.into_iter().filter(|(name, values)| !values.is_empty() && !is_defined(name)).collect();
        let seen = only_seen.iter().map(|(name, _)| name.to_lowercase()).collect();
        schema.set_values(table, defined.into_iter().chain(only_seen).collect());
        let coming = Coming { functions: routines.is_none(), ..Coming::default() };
        if let Some(routines) = routines {
            schema.set_routines(routines);
        }
        Self { table: dialect.identifier(table), schema, labels, seen, coming }
    }

    /// The same, while the table's definition is still being read: there may be more to offer.
    pub fn unsettled(self) -> Self {
        Self { coming: Coming { definition: true, ..self.coming }, ..self }
    }

    pub(super) fn coming(&self) -> Coming {
        self.coming
    }
}

/// What to offer at byte offset `cursor` of a bar's `text`. `forced` is Ctrl+Space or ↓: offer
/// even before anything is typed.
pub fn suggest(
    text: &str,
    cursor: usize,
    clause: Clause,
    known: &Known,
    forced: bool,
    dialect: Dialect,
) -> Option<Offer> {
    // The clause's own words may have been typed or pasted with it.
    let own = own_words(text, clause);
    let ours = if own == 0 { clause.words() } else { "" };
    let head = format!("select * from {} {ours} ", known.table);
    let all = [&head, text].concat();
    let (from, cursor) = (head.len() + own, head.len() + cursor.min(text.len()));
    if own > 0 && cursor <= from {
        return None;
    }
    let tokens = sql::tokens(&all, dialect);
    let is_word = |t: &&Token| t.range.start >= from && !matches!(t.kind, Kind::Space | Kind::Comment);
    let words: Vec<&Token> = tokens.iter().filter(is_word).collect();
    let word = word_at(&all, cursor);
    let in_string = match enclosing(&all, &tokens, cursor) {
        Some(token) if token.kind == Kind::Str => true,
        Some(_) => return None,
        None => false,
    };
    let start = if in_string { cursor } else { word.start };
    let before = &words[..words.partition_point(|t| t.range.end <= start)];
    let (typed, whole_word) = (&all[word.start..cursor], &all[word.clone()]);
    let due = if in_string { Due::default() } else { due(&all, before, clause, dialect)? };
    // `:name`, `@name`, `$1`: a value given from outside, but for the type after `::`.
    let given = all[..start].ends_with([':', '@', '$', '?', '#', '{']) && !all[..start].ends_with("::");
    if given {
        return None;
    }

    let (offer, _) = complete::suggest(&all, cursor, &known.schema, forced, dialect);
    let (mut items, mut replace, mut whole) = match offer {
        Some(offer) => (offer.items, offer.replace, offer.whole),
        None => (Vec::new(), word.clone(), false),
    };
    items.retain(|item| match item.kind {
        SuggestionKind::Value => (in_string || due.names) && !item.text.contains('\n'),
        SuggestionKind::Column => due.names,
        SuggestionKind::Function => {
            let name = item.text.trim_end_matches("()");
            due.names && (item.detail == OF_THIS_DATABASE || functions::is_of_a_row(name, dialect))
        }
        SuggestionKind::Keyword => due.names && item.detail == TYPE,
        SuggestionKind::Table | SuggestionKind::Join => false,
    });
    whole &= items.first().is_some_and(|item| item.text.eq_ignore_ascii_case(whole_word));
    for item in &mut items {
        known.say(item);
    }
    if !in_string && (forced || !typed.is_empty()) {
        replace = word;
        let bracket_follows = all[replace.end..].trim_start().starts_with('(');
        let fitting = due.words.iter().filter(|word| {
            let prefix = word.get(..typed.len());
            prefix.is_some_and(|prefix| prefix.eq_ignore_ascii_case(typed))
        });
        items.extend(fitting.map(|word| of_word(&in_case_of(typed, word), bracket_follows)));
        let is_word = |item: &Suggestion| {
            item.kind == SuggestionKind::Keyword && item.text.eq_ignore_ascii_case(whole_word)
        };
        if let Some(at) = items.iter().position(is_word) {
            // Typed in full: over all it could yet be.
            let word = Suggestion { text: whole_word.to_owned(), ..items.remove(at) };
            items.insert(0, word);
            whole = true;
        }
        likeliest_first(&mut items[usize::from(whole)..], typed, due.words_first);
        // A function that only has it somewhere is a guess, for when nothing's better.
        let how = Typed::new(typed, true);
        let is_function = |item: &Suggestion| item.kind == SuggestionKind::Function;
        let is_good =
            |item: &Suggestion| fits(item, &how) <= if is_function(item) { How::Start } else { How::Word };
        if items.iter().any(is_good) {
            items.retain(|item| !is_function(item) || is_good(item));
        }
    }
    if items.is_empty() || items.len() == 1 && items[0].text == all[replace.clone()] {
        return None;
    }
    let replace = replace.start - head.len()..replace.end - head.len();
    let unasked = !forced && replace.is_empty();
    Some(Offer { replace, items, whole, unchosen: unasked })
}

/// How `item` has what's typed: all of it if nothing is.
fn fits(item: &Suggestion, typed: &Typed) -> How {
    typed.how(item.text.trim_start_matches(['"', '`', '\''])).unwrap_or(How::Letters)
}

/// A bar is about its table, so its columns go over functions, though they've what's typed in a
/// later word (`country` in `home_country`, over `countEqual()`), and so do the few words there
/// are.
fn likeliest_first(items: &mut [Suggestion], typed: &str, words_first: bool) {
    let typed = Typed::new(typed, true);
    items.sort_by_key(|item| match (item.kind, fits(item, &typed)) {
        (SuggestionKind::Keyword, _) if item.detail != TYPE => i32::from(!words_first) * 2,
        (SuggestionKind::Function, How::Start) => 4,
        (SuggestionKind::Function, _) => 5,
        (_, How::Start) => 1,
        (_, How::Word) => 3,
        _ => 5,
    });
}

impl Known {
    /// Says beside a column what type it is, and beside a value where it's from: in a bar
    /// there's only one table they could be of.
    fn say(&self, item: &mut Suggestion) {
        match item.kind {
            SuggestionKind::Column => {
                let name = item.text.to_lowercase();
                if let Some(label) = self.labels.get(&name) {
                    item.detail.clone_from(label);
                }
            }
            SuggestionKind::Value if self.seen.contains(&item.detail.to_lowercase()) => {
                item.detail = SEEN.to_owned();
            }
            _ => {}
        }
    }
}

/// How far into `text` the clause's own words go: `where`, `order by`.
fn own_words(text: &str, clause: Clause) -> usize {
    let mut end = 0;
    for word in clause.words().split(' ') {
        let start = text.len() - text[end..].trim_start().len();
        end = start + word.len();
        let is_it = text.get(start..end).is_some_and(|own| own.eq_ignore_ascii_case(word));
        if !is_it || text[end..].starts_with(|c: char| c.is_alphanumeric() || c == '_') {
            return 0;
        }
    }
    end
}

/// A word to offer. IN's brackets come with it, unless they're there, with the cursor inside.
fn of_word(word: &str, bracket_follows: bool) -> Suggestion {
    let said = |text: &str| Suggestion::new(text.to_owned(), SuggestionKind::Keyword, "keyword");
    match word.strip_suffix(" ()") {
        Some(bare) if bracket_follows => said(bare),
        Some(_) => Suggestion { caret: Some(word.len() - 1), ..said(word) },
        None => said(word),
    }
}

/// What can come at a place.
#[derive(Debug, Default, PartialEq, Eq)]
struct Due {
    words: Vec<&'static str>,
    /// Columns, their values, functions, and types in a cast.
    names: bool,
    /// The words are likelier than any name.
    words_first: bool,
}

/// What's just before a place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum After {
    /// Nothing, so a condition or a value begins.
    Start,
    /// What wants a value: `total > `, `name like `.
    Operator,
    /// A column, or a call.
    Name,
    /// One that's written out: `'NL'`, `5`.
    Value,
    /// A whole condition: `is null`, `in ('NL')`.
    Condition,
    Is,
    IsNot,
    /// NOT with something in front of it: `name not `.
    Not,
    /// ASC or DESC.
    Direction,
    Nulls,
    /// `orders.`
    Dot,
    /// `cast(total as `, `total::`
    Type,
    /// What only a word that's not known here goes on from.
    Else,
}

/// The part of a CASE that's being typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    Start,
    When,
    Then,
    Else,
}

/// The bracket that a place is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum In {
    /// None.
    Clause,
    /// `(a or b)`
    Group,
    /// `in (`
    List,
    /// A cast's.
    Cast,
    /// `extract(year from `, `trim(both from `
    From,
    /// Another function's.
    Call,
}

/// Words that a bracket can follow which isn't a function's.
const BEFORE_A_GROUP: [&str; 20] = [
    "AND", "BETWEEN", "BY", "CASE", "DISTINCT", "ELSE", "ESCAPE", "FROM", "GLOB", "ILIKE", "IS", "LIKE",
    "NOT", "OR", "REGEXP", "RLIKE", "THEN", "TO", "WHEN", "XOR",
];

/// What can come after `before`, which are a clause's words. `None` for nothing that's known: in
/// a subquery, or after what a clause can't have.
fn due(text: &str, before: &[&Token], clause: Clause, dialect: Dialect) -> Option<Due> {
    let is_open = |i: &usize| is(text, before.get(*i), "(") && closing(text, before, *i).is_none();
    let has_query = |open: usize| {
        is_any(text, before.get(open + 1), &["SELECT", "WITH", "VALUES", "FROM"])
            || open > 0 && is(text, before.get(open - 1), "EXISTS")
    };
    if (0..before.len()).filter(is_open).any(has_query) {
        return None;
    }
    let open = innermost_open(text, before);
    let place = match open {
        None => In::Clause,
        Some(open) => match open.checked_sub(1).and_then(|i| before.get(i)) {
            Some(t) if is(text, Some(t), "IN") => In::List,
            Some(t) if is_any(text, Some(t), &["CAST", "TRY_CAST"]) => In::Cast,
            Some(t) if is_any(text, Some(t), &["EXTRACT", "TRIM", "SUBSTRING"]) => In::From,
            // They're given a condition.
            Some(t) if is_any(text, Some(t), &["IF", "IIF", "MULTIIF"]) => In::Group,
            Some(t) if is_any(text, Some(t), &BEFORE_A_GROUP) => In::Group,
            Some(t) if matches!(t.kind, Kind::Word | Kind::Keyword | Kind::Quoted) => In::Call,
            _ => In::Group,
        },
    };
    let before = &before[open.map_or(0, |open| open + 1)..];
    let read = Read::through(text, before)?;
    let some =
        |words: &[&'static str], names: bool| Some(Due { words: words.to_vec(), names, words_first: false });
    match read.after {
        After::Start => match (read.cases.last(), place) {
            (Some(Case::Start), _) => Some(Due { words: vec!["when"], names: true, words_first: true }),
            (Some(_), _) | (None, In::Group) => some(&["not", "case"], true),
            (None, In::Clause) => match clause {
                Clause::Where => some(&["not", "case"], true),
                Clause::OrderBy => some(&["case"], true),
            },
            (None, In::Call) => some(&["case", "null", "true", "false"], true),
            (None, In::List | In::Cast | In::From) => some(&[], true),
        },
        After::Operator => {
            let sign = text_of(text, before.last());
            if matches!(read.cases.last(), Some(Case::Then | Case::Else)) && !read.compared {
                some(&["null", "true", "false", "case"], true)
            } else if sign == "=" || sign == ">" && text_of(text, before.get(before.len() - 2)) == "<" {
                some(&["true", "false", "case"], true)
            } else {
                some(&["case"], true)
            }
        }
        After::Name | After::Value | After::Condition => {
            let words = read.next_after_a_value(place, clause, dialect);
            (!words.is_empty()).then_some(Due { words, ..Due::default() })
        }
        // 26.3, the oldest there's room for, takes `IS TRUE` for a mistake; 26.12 doesn't (30 Dec
        // 2026). `= true` works on both.
        After::Is if dialect == Dialect::Clickhouse => some(&["null", "not null"], false),
        After::IsNot if dialect == Dialect::Clickhouse => some(&["null"], false),
        After::Is => some(&["null", "not null", "true", "false", "not true", "not false"], false),
        After::IsNot => some(&["null", "true", "false"], false),
        After::Not => {
            let not = comparisons(dialect).iter().filter_map(|word| word.strip_prefix("not "));
            Some(Due { words: not.collect(), ..Due::default() })
        }
        After::Direction => some(nulls(dialect), false).filter(|due| !due.words.is_empty()),
        After::Nulls if nulls(dialect).is_empty() => None,
        After::Nulls => some(&["first", "last"], false),
        After::Dot | After::Type => some(&[], true),
        After::Else => None,
    }
}

/// Where a condition is, once what's before a place is read.
struct Read {
    after: After,
    /// The condition has its comparison: `total > `.
    compared: bool,
    /// It has a BETWEEN whose AND is still to come.
    between: bool,
    cases: Vec<Case>,
}

impl Read {
    /// Reads `words`, which are those of the innermost bracket that's open. `None` where they
    /// aren't a condition's.
    fn through(text: &str, words: &[&Token]) -> Option<Self> {
        let mut read = Self { after: After::Start, compared: false, between: false, cases: Vec::new() };
        let mut i = 0;
        while let Some(token) = words.get(i) {
            if is(text, Some(token), "(") {
                let condition = i > 0 && is_any(text, words.get(i - 1), &["IN", "EXISTS"]);
                read.after = if condition { After::Condition } else { After::Name };
                i = closing(text, words, i)? + 1;
                continue;
            }
            match token.kind {
                Kind::Str | Kind::Number => read.after = After::Value,
                Kind::Quoted => read.after = After::Name,
                Kind::Punct => read.sign(text, words, i)?,
                Kind::Word | Kind::Keyword => read.word(&text[token.range.clone()])?,
                Kind::Space | Kind::Comment | Kind::Command | Kind::Delimiter => {}
            }
            i += 1;
        }
        Some(read)
    }

    fn begins(&mut self) {
        (self.after, self.compared, self.between) = (After::Start, false, false);
    }

    fn sign(&mut self, text: &str, words: &[&Token], i: usize) -> Option<()> {
        let at = words[i].range.clone();
        match &text[at.clone()] {
            ";" => return None,
            "," => self.begins(),
            "." => self.after = After::Dot,
            ")" | "]" | "}" => self.after = After::Name,
            ":" => {
                let twice = text[..at.end].ends_with("::");
                self.after = if twice { After::Type } else { After::Else };
            }
            sign => {
                // `->`, `->>`, `#>` go into a value, and compare nothing.
                let run = text[..at.end].trim_end_matches(['>', '<']);
                let goes_in = run.ends_with(['-', '#']) && run.len() < at.end;
                self.compared |= matches!(sign, "=" | "<" | ">" | "!" | "~") && !goes_in;
                self.after = After::Operator;
            }
        }
        Some(())
    }

    fn word(&mut self, word: &str) -> Option<()> {
        // It has something in front of it that it can be about.
        let follows = matches!(self.after, After::Name | After::Value | After::Condition | After::Not);
        let compares = |read: &mut Self, after: After| (read.compared, read.after) = (true, after);
        match word.to_ascii_uppercase().as_str() {
            _ if matches!(self.after, After::Dot | After::Type) => self.after = After::Name,
            "SELECT" | "WITH" => return None,
            "AND" if self.between => (self.after, self.between) = (After::Operator, false),
            "AND" | "OR" | "XOR" => self.begins(),
            "NOT" if self.after == After::Is => self.after = After::IsNot,
            "NOT" if follows => self.after = After::Not,
            "NOT" => self.after = After::Start,
            "IS" if follows => compares(self, After::Is),
            "NULL" | "TRUE" | "FALSE" => {
                let is = matches!(self.after, After::Is | After::IsNot);
                self.after = if is { After::Condition } else { After::Value };
            }
            "DISTINCT" if matches!(self.after, After::Is | After::IsNot) => self.after = After::Else,
            "FROM" | "DISTINCT" => self.after = After::Operator,
            "ISNULL" | "NOTNULL" if follows => compares(self, After::Condition),
            "IN" => compares(self, After::Else),
            "LIKE" | "ILIKE" => compares(self, After::Operator),
            "REGEXP" | "RLIKE" | "GLOB" | "MATCH" | "ESCAPE" if follows => compares(self, After::Operator),
            "SIMILAR" if follows => compares(self, After::Else),
            "TO" if self.after == After::Else => self.after = After::Operator,
            "BETWEEN" => {
                compares(self, After::Operator);
                self.between = true;
            }
            "CASE" => {
                self.begins();
                self.cases.push(Case::Start);
            }
            part @ ("WHEN" | "THEN" | "ELSE") if !self.cases.is_empty() => {
                self.begins();
                let (case, after) = match part {
                    "WHEN" => (Case::When, After::Start),
                    "THEN" => (Case::Then, After::Operator),
                    _ => (Case::Else, After::Operator),
                };
                self.after = after;
                *self.cases.last_mut()? = case;
            }
            "END" if self.cases.pop().is_some() => {
                self.begins();
                self.after = After::Name;
            }
            "ASC" | "DESC" if follows => self.after = After::Direction,
            "NULLS" if follows || self.after == After::Direction => self.after = After::Nulls,
            "FIRST" | "LAST" if self.after == After::Nulls => self.after = After::Else,
            "AS" if follows => self.after = After::Type,
            "DIV" | "MOD" if follows => self.after = After::Operator,
            "COLLATE" | "AT" if follows => self.after = After::Else,
            "INTERVAL" => self.after = After::Else,
            _ => self.after = After::Name,
        }
        Some(())
    }

    fn next_after_a_value(&self, place: In, clause: Clause, dialect: Dialect) -> Vec<&'static str> {
        let mut words = Vec::new();
        match self.cases.last() {
            Some(Case::Start) => return vec!["when"],
            Some(Case::Then) if !self.compared => return vec!["when", "else", "end"],
            Some(Case::Else) if !self.compared => return vec!["end"],
            Some(Case::When) => words.push("then"),
            Some(Case::Then | Case::Else) => {}
            None => match place {
                In::List => return words,
                In::Cast if !self.compared => return vec!["as"],
                In::From if !self.compared => return vec!["from"],
                In::Call if !self.compared => return words,
                In::Clause if clause == Clause::OrderBy => {
                    words.extend(["asc", "desc"]);
                    words.extend(nulls(dialect));
                    return words;
                }
                In::Clause | In::Group | In::Call | In::Cast | In::From => {}
            },
        }
        if self.between {
            return vec!["and"];
        }
        if !self.compared && self.after == After::Name {
            words.extend(comparisons(dialect));
        }
        words.extend(["and", "or"]);
        words
    }
}

/// What a column can be asked by that isn't a sign, the usual ones first.
fn comparisons(dialect: Dialect) -> &'static [&'static str] {
    match dialect {
        Dialect::Postgres => &[
            "is null",
            "is not null",
            "in ()",
            "not in ()",
            "like",
            "not like",
            "ilike",
            "not ilike",
            "between",
            "not between",
            "similar to",
            "not similar to",
        ],
        Dialect::Duckdb => &[
            "is null",
            "is not null",
            "in ()",
            "not in ()",
            "like",
            "not like",
            "ilike",
            "not ilike",
            "between",
            "not between",
            "glob",
            "similar to",
            "not similar to",
        ],
        Dialect::Clickhouse => &[
            "is null",
            "is not null",
            "in ()",
            "not in ()",
            "like",
            "not like",
            "ilike",
            "not ilike",
            "between",
            "not between",
        ],
        Dialect::Mysql => &[
            "is null",
            "is not null",
            "in ()",
            "not in ()",
            "like",
            "not like",
            "between",
            "not between",
            "regexp",
            "not regexp",
        ],
        Dialect::Sqlite => &[
            "is null",
            "is not null",
            "in ()",
            "not in ()",
            "like",
            "not like",
            "between",
            "not between",
            "glob",
            "not glob",
        ],
    }
}

/// Where a sort can say its NULLs go.
fn nulls(dialect: Dialect) -> &'static [&'static str] {
    match dialect {
        Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => {
            &["nulls first", "nulls last"]
        }
        Dialect::Mysql => &[],
    }
}

#[cfg(test)]
mod tests;
