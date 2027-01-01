//! What autocomplete offers at the cursor, read from the statement around it:
//! tables after FROM / JOIN / UPDATE / INTO, and after JOIN the tables a
//! foreign key links with first, each also with its ON clause written out, as
//! that alone is after a JOIN's ON; a table's columns after `alias.`, and a
//! schema's tables after `schema.`; a table's columns inside INSERT's column
//! list; a column's type where one is defined; the values a column can only have
//! where it's compared with one; and otherwise the columns of the tables in sight
//! there (WITH's and subqueries' included), then functions, tables and keywords.
//! A word that's whole as typed goes on top, and where a name is being given (after AS, a
//! new table's) nothing is offered. Right after a table it may be its alias or what comes
//! next (`from orders wh`), so there the words are offered with none of them chosen.
//!
//! Names are found by their start, and after those by what else is typed of them
//! ([`super::matching`]). Which tables a name can mean is [`super::scope`]'s, what
//! CREATE and ALTER want at a place [`super::define`]'s, the keywords that are only
//! so in places [`super::placed`]'s, a column's values [`super::values`]' and the
//! functions a database has [`super::functions`]'.

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

use super::define::{self, Walk, Wants};
use super::functions::{self, Function};
use super::here::{Choices, Here};
use super::matching::{How, Typed};
use super::placed;
use super::scope::{self, Named, Scope, Tab, Tables, is, is_any, is_name, unquote, written};
use super::selected;
use super::sql::{self, Dialect, Kind, Token};
use super::values;

/// The names autocomplete knows: every table, the columns and foreign keys
/// of the ones fetched so far, and which schema each table is in.
#[derive(Default)]
pub struct SchemaIndex {
    tables: Vec<String>,
    /// Whether the list of them is read yet: until it is, no name typed is known for what it is.
    tables_read: bool,
    /// Every table by its schema and name: for `schema.`, and to know
    /// `public.users` for the table called `users` here.
    qualified: Vec<(String, String)>,
    /// By lowercase table name: (column, type).
    columns: HashMap<String, Vec<(String, String)>>,
    /// Of those, the ones that came with every table's at once ([`Self::suppose_columns`]).
    supposed: BTreeSet<String>,
    /// Every table's have come that way.
    all_supposed: bool,
    /// By lowercase table name, once its definition is read: each column that can only have
    /// certain values, lowercase, and those.
    values: HashMap<String, HashMap<String, Vec<String>>>,
    /// By lowercase table name, the columns that `*` leaves out.
    not_in_star: HashMap<String, Vec<String>>,
    links: Vec<Link>,
    routines: Vec<Routine>,
    /// Whether those are read yet: none may be there to know of.
    routines_read: bool,
    /// The SQL that made each temporary table the query connection holds, which no list has.
    temporary: Vec<String>,
    /// Bumped as tables, columns, links or functions arrive, so an offer waiting on them looks again.
    version: u64,
}

/// A foreign key, between two tables named as [`SchemaIndex`] names them:
/// `from`'s columns point at `to`'s, pair by pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub from: String,
    pub from_columns: Vec<String>,
    pub to: String,
    pub to_columns: Vec<String>,
}

/// A function or procedure of the database's own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Routine {
    /// As a query names it: `billing.price_with_tax` where it isn't looked for in that schema.
    pub label: String,
    pub schema: String,
    pub name: String,
    /// Called on its own, by CALL.
    pub procedure: bool,
}

impl SchemaIndex {
    pub fn new(tables: Vec<String>) -> Self {
        Self { tables, tables_read: true, ..Default::default() }
    }

    /// With each table's schema and name, so `schema.` offers its tables.
    pub fn with_schemas(mut self, qualified: Vec<(String, String)>) -> Self {
        self.qualified = qualified;
        self
    }

    /// The tables as they are now. Their columns and links are fetched afresh.
    pub fn replace_tables(&mut self, tables: Vec<String>, qualified: Vec<(String, String)>) {
        // The version goes on, so an offer made from the ones before looks again.
        let (temporary, routines) = (std::mem::take(&mut self.temporary), std::mem::take(&mut self.routines));
        let (version, routines_read) = (self.version + 1, self.routines_read);
        let tables_read = true;
        *self = Self {
            tables,
            tables_read,
            qualified,
            temporary,
            routines,
            routines_read,
            version,
            ..Default::default()
        };
    }

    /// There's no list of the tables: it's still being read, or couldn't be.
    pub fn forget_tables(&mut self) {
        self.replace_tables(Vec::new(), Vec::new());
        self.tables_read = false;
    }

    /// The database's own functions and procedures.
    pub fn set_routines(&mut self, mut routines: Vec<Routine>) {
        // Two of one name, told apart by what they take, are written the same way.
        let mut seen = BTreeSet::new();
        routines.retain(|r| seen.insert((r.label.clone(), r.procedure)));
        if routines != self.routines || !self.routines_read {
            (self.routines, self.routines_read) = (routines, true);
            self.version += 1;
        }
    }

    /// The database's own functions and procedures, once they're read.
    pub fn routines(&self) -> Option<&[Routine]> {
        self.routines_read.then_some(&self.routines)
    }

    /// The temporary tables that query tabs have now, by the statements that made them.
    pub fn set_temporary(&mut self, made: Vec<String>) {
        if made != self.temporary {
            self.temporary = made;
            self.version += 1;
        }
    }

    pub fn set_columns(&mut self, table: &str, columns: Vec<(String, String)>) {
        self.supposed.remove(&table.to_lowercase());
        self.columns.insert(table.to_lowercase(), columns);
        self.version += 1;
    }

    /// Which of a table's columns `SELECT *` doesn't give.
    pub fn set_not_in_star(&mut self, table: &str, columns: Vec<String>) {
        self.not_in_star.insert(table.to_lowercase(), columns);
        self.version += 1;
    }

    /// The columns of every table, for a SELECT that hasn't come to its FROM. A table's own are
    /// still read once a query names it, as those come with all that's known of it.
    pub fn suppose_columns(&mut self, all: Vec<(String, Vec<(String, String)>)>) {
        for (table, columns) in all {
            let table = table.to_lowercase();
            if !self.columns.contains_key(&table) {
                self.supposed.insert(table.clone());
                self.columns.insert(table, columns);
            }
        }
        self.all_supposed = true;
        self.version += 1;
    }

    /// What a table's definition says of the values its columns can have: those of each column
    /// that has a list of them.
    pub fn set_values(&mut self, table: &str, columns: Vec<(String, Vec<String>)>) {
        let columns = columns.into_iter().map(|(column, values)| (column.to_lowercase(), values));
        self.values.insert(table.to_lowercase(), columns.collect());
        self.version += 1;
    }

    /// Foreign keys a fetched table has, either way; ones already known are kept once.
    pub fn add_links(&mut self, links: Vec<Link>) {
        for link in links {
            if !self.links.contains(&link) {
                self.links.push(link);
            }
        }
        self.version += 1;
    }

    pub fn has_columns(&self, table: &str) -> bool {
        self.columns.contains_key(&table.to_lowercase())
    }

    /// Whether a table's own columns have been read, not only supposed.
    pub(super) fn has_read(&self, table: &str) -> bool {
        self.has_columns(table) && !self.supposed.contains(&table.to_lowercase())
    }

    pub(super) fn is_not_in_star(&self, table: &str, column: &str) -> bool {
        self.not_in_star.get(&table.to_lowercase()).is_some_and(|apart| apart.iter().any(|c| c == column))
    }

    /// Changes whenever columns, links or functions arrive, or the tables are replaced.
    pub fn version(&self) -> u64 {
        self.version
    }

    pub(super) fn columns_of(&self, table: &str) -> Option<&[(String, String)]> {
        self.columns.get(&table.to_lowercase()).map(Vec::as_slice)
    }

    pub(super) fn all_columns(&self) -> impl Iterator<Item = (&str, &[(String, String)])> {
        self.tables.iter().filter_map(|table| Some((table.as_str(), self.columns_of(table)?)))
    }

    /// By column, the values that a table's definition says it can only have. `None` until
    /// that's read.
    pub(super) fn values_of(&self, table: &str) -> Option<&HashMap<String, Vec<String>>> {
        self.values.get(&table.to_lowercase())
    }

    pub(super) fn knows_table(&self, name: &str) -> bool {
        self.tables.iter().any(|t| t.eq_ignore_ascii_case(name))
    }

    /// What the table `name` in `schema` is called here: by its name alone where queries look
    /// first, else with its schema in front. `None` for one that isn't listed.
    pub(super) fn label_of(&self, schema: &str, name: &str) -> Option<String> {
        let (s, n) = self
            .qualified
            .iter()
            .find(|(s, n)| s.eq_ignore_ascii_case(schema) && n.eq_ignore_ascii_case(name))?;
        let full = format!("{s}.{n}");
        Some(if self.knows_table(&full) { full } else { n.clone() })
    }

    pub(super) fn is_schema(&self, name: &str) -> bool {
        self.qualified.iter().any(|(s, _)| s.eq_ignore_ascii_case(name))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionKind {
    Table,
    Column,
    Keyword,
    Function,
    /// A table after JOIN with its ON clause, from a foreign key, or that clause's condition.
    Join,
    /// One a column can have, in its quotes.
    Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub text: String,
    pub kind: SuggestionKind,
    /// A column's type, which table it's from, or what a function takes.
    pub detail: String,
    /// Where the cursor goes in `text` once it's in, as a byte offset: inside a
    /// function's brackets. `None` is after it.
    pub caret: Option<usize>,
    /// What the list says for it, where that's not `text` as it is: this has no line breaks.
    pub shown: Option<String>,
}

impl Suggestion {
    pub(super) fn new(text: String, kind: SuggestionKind, detail: impl Into<String>) -> Self {
        Self { text, kind, detail: detail.into(), caret: None, shown: None }
    }

    pub(super) fn shown(&self) -> &str {
        self.shown.as_deref().unwrap_or(&self.text)
    }

    /// A call to the function `named`: with the cursor inside its brackets, unless they're
    /// there already or it has none.
    fn call(named: String, brackets: bool, detail: &str) -> Self {
        if !brackets {
            return Self::new(named, SuggestionKind::Function, detail);
        }
        let caret = Some(named.len() + 1);
        Self { caret, ..Self::new(format!("{named}()"), SuggestionKind::Function, detail) }
    }
}

/// One that's offered, and how it has what's typed.
pub(super) struct Found {
    pub how: How,
    pub item: Suggestion,
}

impl Found {
    fn start(item: Suggestion) -> Self {
        Self { how: How::Start, item }
    }
}

/// What has to be asked of the database before all that could be offered can be.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Needs {
    /// Tables the statement names, whose columns or values aren't known yet.
    pub tables: Vec<String>,
    /// Every table's columns: nothing says yet which the query is about.
    pub all: bool,
    /// The list of tables, which comes by itself after connecting. Any name could be one's until
    /// then, or a schema's.
    pub list: bool,
    /// The database's own functions, which come by themselves after connecting.
    pub functions: bool,
}

impl Needs {
    pub fn any(&self) -> bool {
        self.all || self.list || self.functions || !self.tables.is_empty()
    }

    fn also(&mut self, table: &str) {
        if !self.tables.iter().any(|t| t.eq_ignore_ascii_case(table)) {
            self.tables.push(table.to_owned());
        }
    }
}

/// What to offer, and the text (the word the cursor is in) a choice replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub replace: Range<usize>,
    pub items: Vec<Suggestion>,
    /// The first item is the word as it stands: a name or a keyword typed in full.
    pub whole: bool,
    /// None of them is chosen until it's moved to, and Enter is still a new line: nothing's typed
    /// or asked for yet, and they're offered as so few things can come here; or what's typed may
    /// be a name being given, a table's alias.
    pub unchosen: bool,
}

const MAX_ITEMS: usize = 50;
const TABLE_KEYWORDS: [&str; 6] = ["FROM", "JOIN", "UPDATE", "INTO", "TABLE", "DESCRIBE"];
/// Keywords a value or a column's name comes after.
const BEFORE_A_VALUE: [&str; 19] = [
    "AND",
    "BETWEEN",
    "BY",
    "COLUMN",
    "DISTINCT",
    "ELSE",
    "HAVING",
    "ILIKE",
    "LIKE",
    "LIMIT",
    "NOT",
    "OFFSET",
    "ON",
    "OR",
    "RETURNING",
    "SELECT",
    "SET",
    "WHEN",
    "WHERE",
];
/// Keywords that can stand where a value does.
const VALUE_KEYWORDS: [&str; 12] = [
    "ALL", "CASE", "CAST", "DEFAULT", "DISTINCT", "EXISTS", "FALSE", "NOT", "NULL", "SELECT", "TRUE", "WITH",
];

/// Keywords that begin a statement, or stand in place of a value.
const NEVER_AFTER_A_VALUE: [&str; 15] = [
    "ALTER", "ANALYZE", "BEGIN", "CREATE", "DEFAULT", "DELETE", "DESCRIBE", "DROP", "EXPLAIN", "GRANT",
    "INSERT", "REVOKE", "SHOW", "TRUNCATE", "UPDATE",
];

/// Keywords that a table is joined to another with.
const JOINS: [&str; 7] = ["JOIN", "LEFT", "INNER", "RIGHT", "FULL", "CROSS", "NATURAL"];
/// Keywords that can come after INSERT INTO's table, or its columns.
const AFTER_INTO: &[&str] =
    &["VALUES", "SELECT", "DEFAULT", "AS", "ON", "USING", "RETURNING", "SET", "WITH", "TABLE", "FROM"];

/// What to suggest at byte offset `cursor`, plus what's to be asked of the database for it,
/// which the caller does. `forced` is Ctrl+Space: offer even before anything is typed.
pub fn suggest(
    text: &str,
    cursor: usize,
    schema: &SchemaIndex,
    forced: bool,
    dialect: Dialect,
) -> (Option<Offer>, Needs) {
    let cursor = cursor.min(text.len());
    let script = sql::script_tokens(text, dialect);
    let statements = scope::statements(text, &script);
    let here = statements.iter().position(|(at, _)| cursor <= at.end).unwrap_or(statements.len() - 1);
    // None on a `DELIMITER` line.
    let (statement, Some(_)) = &statements[here] else { return (None, Needs::default()) };
    let tokens: Vec<Token> = sql::tokens(&text[statement.clone()], dialect)
        .into_iter()
        .map(|t| Token {
            kind: t.kind,
            range: t.range.start + statement.start..t.range.end + statement.start,
        })
        .collect();
    let words = words_of(&tokens);
    let tab = tables_of_tab(text, &script, &statements, here, schema, dialect);
    let tables = Tables::new(text, &words, schema, &tab, dialect);
    let scope = Scope::of(text, &words, &tables);
    let wants = scope.wants.iter().cloned().collect();
    let mut needs = Needs { tables: wants, list: !schema.tables_read, ..Needs::default() };
    let place_after = |n: usize| Here {
        text,
        words: &words,
        before: &words[..n],
        block: scope.blocks.at(n),
        scope: &scope,
        tables: &tables,
        dialect,
    };

    // Nothing inside strings, comments or quoted names. Only a value that's one of a few is
    // offered in its quotes.
    if let Some(inside) = enclosing(text, &tokens, cursor) {
        if inside.kind != Kind::Str {
            return (None, needs);
        }
        let place = place_after(words.partition_point(|t| t.range.end <= inside.range.start));
        let (choices, unread) = place.choices();
        unread.iter().for_each(|table| needs.also(table));
        return (choices.and_then(|choices| offer_in_string(text, inside, cursor, &choices, dialect)), needs);
    }

    // Asked for right after a `*`: the columns it stands for.
    if let Some(star) = selected::star_at(text, &words, cursor, &scope.blocks).filter(|_| forced) {
        let all = place_after(star).all_columns(star);
        let offer = |(replace, item)| Offer { replace, items: vec![item], whole: false, unchosen: false };
        return (all.map(offer), needs);
    }

    let Range { start, end } = word_at(text, cursor);
    let prefix = &text[start..cursor];
    let word = &text[start..end];
    let qualifier =
        text[..start].strip_suffix('.').map(|before| before[word_at(before, before.len())].to_owned());
    // The words before the one being typed, and which of the statement's queries that's in.
    let place_here = place_after(words.partition_point(|t| t.range.end <= start));
    let (before, block) = (place_here.before, place_here.block);
    let unasked = prefix.is_empty() && qualifier.is_none() && !forced;
    if unasked {
        // The few things that can come where a value, a JOIN's condition or a table is due, unless
        // it's there already.
        let ends = words.get(before.len()).is_none_or(|next| {
            next.kind == Kind::Keyword || matches!(&text[next.range.clone()], ")" | "," | ";")
        });
        if !ends {
            return (None, needs);
        }
    }
    if unasked && !place_here.table_is_due() {
        let (choices, values_unread) = place_here.choices();
        let (conditions, keys_unread) = place_here.conditions();
        values_unread.iter().chain(&keys_unread).for_each(|table| needs.also(table));
        let nothing = Typed::new("", false);
        let values = choices.iter().flat_map(|choices| values_offered(choices, &nothing, dialect));
        let mut items: Vec<Suggestion> = values.map(|found| found.item).chain(conditions).collect();
        items.truncate(MAX_ITEMS);
        let offer = Offer { replace: cursor..cursor, items, whole: false, unchosen: true };
        return (Some(offer).filter(|offer| !offer.items.is_empty()), needs);
    }
    let walk = Walk::through(text, before, dialect);
    let place = walk.wants();
    let columns_listed = scope::column_list(text, before, &tables);
    // Where a name is due any that has what's typed will do. Elsewhere it's likelier a word that's
    // not known here (`interval 1 day`, an alias), which Enter would turn into another.
    let names_due = names_come_after(text, before, start);
    let anywhere =
        names_due || qualifier.is_some() || place == Some(Wants::Column) || columns_listed.is_some();
    let typed = Typed::new(prefix, anywhere);
    let matches = |name: &str| typed.starts(name);
    let column = |name: &str, detail: &str| {
        let item = || Suggestion::new(dialect.identifier(name), SuggestionKind::Column, detail);
        typed.how(name).map(|how| Found { how, item: item() })
    };

    let mut items: Vec<Found> = Vec::new();
    // The word is a keyword typed in full, where one can stand.
    let mut keyword_typed = false;
    // It may be the alias a table's given.
    let mut may_be_a_name = false;
    if let Some(qualifier) = qualifier {
        // An upsert's `excluded`, unless a table goes by it.
        let upserts = qualifier.eq_ignore_ascii_case(EXCLUDED) && in_upsert(text, before, dialect);
        let new_row = scope.inserted_into().filter(|_| upserts);
        let named = scope.find(&qualifier, block, schema).or(new_row);
        if let Some(table) = named {
            // alias.column or table.column
            items.extend(table.columns(schema).iter().filter_map(|(n, t)| column(n, t)));
        } else if schema.is_schema(&qualifier) {
            // schema.table, and schema.function() where a value goes
            let introduced = before.len().checked_sub(3).and_then(|i| before.get(i));
            let called = is(text, introduced, "CALL");
            let tables =
                schema.qualified.iter().filter(|(s, _)| s.eq_ignore_ascii_case(&qualifier) && !called);
            items.extend(tables.filter_map(|(s, name)| {
                let item = Suggestion::new(dialect.identifier(name), SuggestionKind::Table, s.clone());
                Some(Found { how: typed.how(name)?, item })
            }));
            if !is_any(text, introduced, &TABLE_KEYWORDS) {
                needs.functions = !schema.routines_read;
                let own = schema.routines.iter().filter(|r| r.schema.eq_ignore_ascii_case(&qualifier));
                let own = own.filter(|r| r.procedure == called);
                items.extend(own.filter_map(|r| routine(&r.name, &typed, dialect, &text[end..])));
            }
        } else {
            // A table not named yet.
            let table = tables.named(None, qualifier);
            items.extend(table.columns(schema).iter().filter_map(|(n, t)| column(n, t)));
        }
    } else if is(text, before.last(), "CALL") {
        needs.functions = !schema.routines_read;
        let own = schema.routines.iter().filter(|r| r.procedure);
        items.extend(own.filter_map(|r| routine(&r.label, &typed, dialect, &text[end..])));
    } else if place == Some(Wants::Type) || define::casts(text, before, dialect) {
        let types = match place {
            Some(Wants::Type) => define::types(dialect).to_vec(),
            _ => define::cast_types(dialect),
        };
        for name in types.into_iter().filter(|name| matches(name)) {
            let text = called(prefix, name, dialect);
            // Inside the brackets a length goes in.
            let caret = text.ends_with("()").then(|| text.len() - 1);
            items.push(Found::start(Suggestion {
                caret,
                ..Suggestion::new(text, SuggestionKind::Keyword, TYPE)
            }));
        }
        items.extend(placed_words(&walk, &matches, prefix).filter(|(_, due)| *due).map(|(item, _)| item));
        keyword_typed = items.iter().any(|found| found.item.text.eq_ignore_ascii_case(word));
    } else if place == Some(Wants::NewName) {
        return (None, needs);
    } else if let Some(place) = place.filter(|place| *place != Wants::Table) {
        // One of the few things that can come there.
        if place == Wants::Column {
            let in_sight = scope.in_sight(block).into_iter().flat_map(|t| t.columns(schema));
            items.extend(in_sight.filter_map(|(name, type_name)| column(name, type_name)));
        }
        let usual = place.keywords().iter().filter(|word| matches(word));
        items.extend(usual.map(|word| keyword(prefix, word)));
        items.extend(placed_words(&walk, &matches, prefix).filter(|(_, due)| *due).map(|(item, _)| item));
        let typed = |found: &Found| {
            found.item.kind == SuggestionKind::Keyword && found.item.text.eq_ignore_ascii_case(word)
        };
        keyword_typed = items.iter().any(typed);
    } else if let Some((table, listed)) = columns_listed {
        // INSERT INTO t (… : t's columns, but those already listed.
        for (name, type_name) in table.columns(schema) {
            if !listed.iter().any(|l| l.eq_ignore_ascii_case(name)) {
                items.extend(column(name, type_name));
            }
        }
    } else {
        let keyword_at = scope.blocks.keyword_before(text, before, before.len());
        let previous_keyword = keyword_at.map(|i| text[before[i].range.clone()].to_uppercase());
        // What ALTER TABLE or CREATE TABLE is of is named already.
        let named_already = |i: usize| {
            is(text, before.get(i), "TABLE")
                && walk.first_is(&["ALTER", "CREATE"])
                && walk.at >= walk.head.body
        };
        let wants_table = place == Some(Wants::Table)
            || previous_keyword.as_deref().is_some_and(|k| TABLE_KEYWORDS.contains(&k))
                && keyword_at
                    .is_some_and(|i| scope.blocks.names_a_table(text, before, i) && !named_already(i));
        let after_join = previous_keyword.as_deref() == Some("JOIN");
        let is_table = |name: &str| {
            let named = scope.tables.iter().rfind(|t| t.goes_by(name));
            named.map_or_else(|| tables.knows(name), |table| table.is_known(schema))
        };
        // `from orders o` has what it names, so what's next is one of these keywords.
        let table_at = keyword_at.filter(|_| wants_table);
        let mut next = table_at.and_then(|i| after_a_table(text, before, i, dialect));
        if next.is_none() && gives_a_name(text, before, wants_table, dialect, is_table) {
            // `from orders` may have an alias next, or go on without one.
            let unnamed = table_at.filter(|&i| ends_a_table(text, before, i));
            next = unnamed.map(|i| goes_on(text, before, i, dialect)).filter(|words| !words.is_empty());
            if next.is_none() {
                return (None, needs);
            }
            may_be_a_name = true;
        }
        let table_named = next.is_some();
        let placed: Vec<(Found, bool)> = placed_words(&walk, &matches, prefix).collect();
        let is_placed = placed.iter().any(|(found, _)| found.item.text.eq_ignore_ascii_case(word));
        keyword_typed = is_placed && !(wants_table && !table_named)
            || match &next {
                Some(words) => words.iter().any(|next| next.eq_ignore_ascii_case(word)),
                None => sql::is_keyword(word) && keyword_fits(text, before, word, wants_table, dialect),
            };
        let (due, usual): (Vec<_>, Vec<_>) = placed.into_iter().partition(|(_, due)| *due);
        let offers_keywords = (!wants_table || table_named) && !prefix.is_empty();
        // Every table's columns, where it doesn't say yet which it's about.
        let mut supposed = None;
        if !wants_table {
            let (choices, values_unread) = place_here.choices();
            let (conditions, keys_unread) = place_here.conditions();
            values_unread.iter().chain(&keys_unread).for_each(|table| needs.also(table));
            items.extend(choices.iter().flat_map(|choices| values_offered(choices, &typed, dialect)));
            let condition = |item: Suggestion| {
                let how = typed.how(&item.text).filter(|how| *how <= How::Word)?;
                Some(Found { how, item })
            };
            items.extend(conditions.into_iter().filter_map(condition));
            // A name the SELECT gives is what's meant there, though a column has it too.
            let given = place_here.given(&typed, end);
            let own = |found: &Found| !given.iter().any(|g| g.item.text == found.item.text);
            let columns: Vec<Found> = place_here.columns(&typed).into_iter().filter(own).collect();
            items.extend(given.into_iter().chain(columns));
            if matches(EXCLUDED)
                && !prefix.is_empty()
                && in_upsert(text, before, dialect)
                && scope.inserted_into().is_some()
            {
                let text = in_case_of(prefix, EXCLUDED);
                items.push(Found::start(Suggestion::new(text, SuggestionKind::Table, "new row")));
            }
            if names_due && !prefix.is_empty() && !prefix.starts_with(char::is_numeric) {
                supposed = place_here.supposed(&typed);
                needs.all = supposed.is_some() && !schema.all_supposed;
            }
        }
        // After JOIN: the tables a foreign key links with the ones named, first,
        // each with its ON clause too.
        let mut related = Vec::new();
        if after_join && !table_named {
            let typing = words.get(before.len()).filter(|_| !word.is_empty()).map(|_| before.len());
            for join in joins(&scope, typing, schema, dialect) {
                if let Some(how) = typed.how(&join.table) {
                    related.push(join.table.to_lowercase());
                    items.push(Found {
                        how,
                        item: Suggestion::new(join.text, SuggestionKind::Join, join.detail),
                    });
                }
            }
        }
        if !wants_table && !prefix.is_empty() {
            needs.functions = !schema.routines_read && !prefix.starts_with(char::is_numeric);
            let own = schema.routines.iter().filter(|r| !r.procedure);
            items.extend(own.filter_map(|r| routine(&r.label, &typed, dialect, &text[end..])));
            items.extend(functions_offered(&typed, prefix, dialect, &text[end..]));
        }
        if !table_named {
            items.extend(tables_offered(&tables, &typed, word, &related, dialect));
        }
        if offers_keywords {
            let functions: BTreeSet<String> = items
                .iter()
                .filter(|found| found.item.kind == SuggestionKind::Function)
                .map(|found| found.item.text.to_lowercase())
                .collect();
            for word in next.as_deref().unwrap_or(sql::keywords()) {
                if matches(word) && !functions.contains(&format!("{}()", word.to_lowercase())) {
                    items.push(keyword(prefix, word));
                }
            }
            // After a table, only those that go on about it, not what goes on after a value.
            let of_a_table = |found: &Found| {
                scope::after_a_table(dialect).iter().any(|word| word.eq_ignore_ascii_case(&found.item.text))
            };
            let fits = |found: &Found| next.is_none() || of_a_table(found);
            items.extend(usual.into_iter().map(|(item, _)| item).filter(fits));
        }
        if let Some(supposed) = supposed {
            // Under what a SELECT most often begins with, and over the rest.
            let usual = |found: &Found| match found.item.kind {
                SuggestionKind::Function => functions::is_common(found.item.text.trim_end_matches("()")),
                SuggestionKind::Keyword => {
                    VALUE_KEYWORDS.iter().any(|word| word.eq_ignore_ascii_case(&found.item.text))
                }
                SuggestionKind::Column | SuggestionKind::Value | SuggestionKind::Join => true,
                SuggestionKind::Table => false,
            };
            let known: BTreeSet<String> = items
                .iter()
                .filter(|found| found.item.kind == SuggestionKind::Column)
                .map(|found| found.item.text.to_lowercase())
                .collect();
            let (first, rest): (Vec<_>, Vec<_>) = items.into_iter().partition(usual);
            let new = supposed.into_iter().filter(|found| !known.contains(&found.item.text.to_lowercase()));
            items = first.into_iter().chain(new).chain(rest).collect();
        }
        // After a value, or as a statement begins, it's a keyword that comes next.
        if !names_due {
            let after_a_value = before.last().is_some_and(|t| t.kind != Kind::Keyword);
            let cant = |found: &Found| {
                NEVER_AFTER_A_VALUE.iter().any(|word| word.eq_ignore_ascii_case(&found.item.text))
            };
            items.sort_by_key(|found| {
                found.item.kind != SuggestionKind::Keyword || after_a_value && cant(found)
            });
        }
        if offers_keywords {
            items.splice(0..0, due.into_iter().map(|(item, _)| item));
        }
    }
    // The best answers first, each kind as it was among those as good.
    items.sort_by_key(|found| found.how);
    let whole = !word.is_empty() && whole_word_first(&mut items, word, keyword_typed, dialect);
    // A name that's there in full isn't on its way to one that only has it somewhere.
    let elsewhere = |(i, t): (usize, &&Token)| {
        i != before.len()
            && matches!(t.kind, Kind::Word | Kind::Quoted)
            && unquote(&text[t.range.clone()]).eq_ignore_ascii_case(word)
    };
    if whole || words.iter().enumerate().any(elsewhere) {
        items.retain(|found| found.how == How::Start);
    }
    items.truncate(MAX_ITEMS);
    let items: Vec<Suggestion> = items.into_iter().map(|found| found.item).collect();
    // Nothing to add when the only offer is what's already there.
    if items.is_empty() || (items.len() == 1 && items[0].text == word) {
        return (None, needs);
    }
    (Some(Offer { replace: start..end, items, whole, unchosen: unasked || may_be_a_name }), needs)
}

/// The string, comment or quoted name that `cursor` is in: one still open there too, as a `--`
/// comment is, and a string that isn't closed yet.
pub(super) fn enclosing<'t>(text: &str, tokens: &'t [Token], cursor: usize) -> Option<&'t Token> {
    let still_open = |t: &Token| {
        let body = &text[t.range.clone()];
        match t.kind {
            Kind::Comment => body.starts_with("--"),
            Kind::Str | Kind::Quoted => body.len() < 2 || !body.ends_with(&body[..1]),
            _ => false,
        }
    };
    tokens.iter().find(|t| {
        matches!(t.kind, Kind::Str | Kind::Comment | Kind::Quoted)
            && t.range.start < cursor
            && (cursor < t.range.end || (cursor == t.range.end && still_open(t)))
    })
}

/// The word `cursor` is in, all of it: a choice made in the middle of one replaces the rest too.
pub(super) fn word_at(text: &str, cursor: usize) -> Range<usize> {
    let is_name_char = |c: &char| c.is_alphanumeric() || *c == '_';
    let length = |chars: &mut dyn Iterator<Item = char>| {
        chars.take_while(is_name_char).map(char::len_utf8).sum::<usize>()
    };
    cursor - length(&mut text[..cursor].chars().rev())..cursor + length(&mut text[cursor..].chars())
}

/// Keywords after which comes the name of something: a column, a function, a table.
const BEFORE_A_NAME: [&str; 15] = [
    "ALL", "CALL", "CASE", "DEFAULT", "DIV", "GLOB", "IN", "MOD", "REGEXP", "RETURN", "RLIKE", "THEN",
    "USING", "VALUES", "XOR",
];

/// Whether a name can come after `before`, and begin at `start`: not after a value, where what
/// comes is a keyword, or an alias.
fn names_come_after(text: &str, before: &[&Token], start: usize) -> bool {
    // `:name`, `@name`, `$name`: a value given from outside.
    if text[..start].ends_with([':', '@', '$', '?', '#', '{']) {
        return false;
    }
    let Some(last) = before.last() else { return false };
    let at = |back: usize| before.len().checked_sub(back).and_then(|i| before.get(i));
    match last.kind {
        Kind::Keyword | Kind::Word => [&BEFORE_A_VALUE[..], &BEFORE_A_NAME, &TABLE_KEYWORDS]
            .iter()
            .any(|list| is_any(text, at(1), list)),
        // `select *` is all there, and `price * ` isn't.
        Kind::Punct if is(text, at(1), "*") => {
            at(2).is_some() && !is_any(text, at(2), &["SELECT", "DISTINCT", "ALL", ",", "(", "."])
        }
        Kind::Punct => !is_any(text, at(1), &[")", "]", "}"]),
        _ => false,
    }
}

/// `choices` that have what's typed, as SQL.
fn values_offered<'a>(
    choices: &'a Choices,
    typed: &'a Typed,
    dialect: Dialect,
) -> impl Iterator<Item = Found> + 'a {
    choices.values.iter().filter_map(move |value| {
        let how = typed.how(value)?;
        let text = dialect.text_literal(value);
        Some(Found { how, item: Suggestion::new(text, SuggestionKind::Value, choices.column.clone()) })
    })
}

/// What's offered in the string `inside`, which is to be one of `choices`.
fn offer_in_string(
    text: &str,
    inside: &Token,
    cursor: usize,
    choices: &Choices,
    dialect: Dialect,
) -> Option<Offer> {
    let (replace, typed) = values::string_at(text, inside, cursor, &choices.values)?;
    let mut found: Vec<Found> = values_offered(choices, &Typed::new(&typed, true), dialect).collect();
    found.sort_by_key(|found| found.how);
    let is_there = |found: &Found| found.item.text == text[replace.clone()];
    if let Some(at) = found.iter().position(is_there) {
        // In full: over the longer ones that begin with it.
        found.retain(|found| found.how == How::Start);
        found[..=at].rotate_right(1);
    }
    let whole = found.first().is_some_and(is_there);
    let mut items: Vec<Suggestion> = found.into_iter().map(|found| found.item).collect();
    items.truncate(MAX_ITEMS);
    let nothing_new = items.is_empty() || items.len() == 1 && whole;
    (!nothing_new).then_some(Offer { replace, items, whole, unchosen: false })
}

/// What the row an upsert was to insert goes by in its DO UPDATE.
pub(super) const EXCLUDED: &str = "excluded";

/// Whether the place after `before` is in an upsert's `ON CONFLICT … DO UPDATE`. MySQL's has no
/// name for the new row but the one it's given.
pub(super) fn in_upsert(text: &str, before: &[&Token], dialect: Dialect) -> bool {
    match dialect {
        Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb => {}
        // ClickHouse has none at all.
        Dialect::Mysql | Dialect::Clickhouse => return false,
    }
    let updates = |i: usize| is(text, before.get(i), "DO") && is(text, before.get(i + 1), "UPDATE");
    let conflict = |i: usize| is(text, before.get(i), "ON") && is(text, before.get(i + 1), "CONFLICT");
    (0..before.len()).find(|i| conflict(*i)).is_some_and(|from| (from..before.len()).any(updates))
}

fn words_of(tokens: &[Token]) -> Vec<&Token> {
    tokens.iter().filter(|t| !matches!(t.kind, Kind::Space | Kind::Comment)).collect()
}

/// The tables that the tab's other statements make: those the connection has from a run, then
/// what's above the cursor, in order, and what's below of names still free.
fn tables_of_tab(
    text: &str,
    script: &[Token],
    statements: &[(Range<usize>, Option<Range<usize>>)],
    here: usize,
    schema: &SchemaIndex,
    dialect: Dialect,
) -> Tab {
    let mut tab = Tab::default();
    for made in &schema.temporary {
        tab.take_in(made, &words_of(&sql::tokens(made, dialect)), schema, dialect);
    }
    for (i, (_, tokens)) in statements.iter().enumerate() {
        let Some(tokens) = tokens.clone().filter(|_| i != here) else { continue };
        let words = words_of(&script[tokens]);
        let makes = is_any(text, words.first(), &["ALTER", "CREATE", "DROP"])
            || is_any(text, words.first(), &["SELECT", "WITH"])
                && words.iter().any(|t| is(text, Some(t), "INTO"));
        if !makes {
            continue;
        }
        if i < here {
            tab.take_in(text, &words, schema, dialect);
        } else {
            tab.take_in_later(text, &words, schema, dialect);
        }
    }
    tab
}

/// The keywords that are only so at the place `walk` is at, and whether each goes over the
/// usual ones.
fn placed_words<'a>(
    walk: &Walk,
    matches: &'a impl Fn(&str) -> bool,
    prefix: &'a str,
) -> impl Iterator<Item = (Found, bool)> + 'a {
    let placed = placed::keywords_at(walk).into_iter().filter(|(word, _)| matches(word));
    placed.map(|(word, due)| (keyword(prefix, word), due))
}

fn keyword(prefix: &str, word: &str) -> Found {
    Found::start(Suggestion::new(in_case_of(prefix, word), SuggestionKind::Keyword, "keyword"))
}

/// The tables a FROM can name: WITH's, the tab's own, then the database's, but those `related` by
/// a foreign key first.
fn tables_offered(
    tables: &Tables,
    typed: &Typed,
    word: &str,
    related: &[String],
    dialect: Dialect,
) -> Vec<Found> {
    let made = tables.tab.listed(tables.schema);
    let with = tables.with.values().map(|with| (with.name.as_str(), "with"));
    let own =
        made.iter().map(|made| (made.name.as_str(), if made.temporary { "temporary" } else { "table" }));
    let listed = tables.schema.tables.iter().map(|name| (name.as_str(), "table"));
    // A temporary one stands before one of the database's.
    let hidden = |name: &str| made.iter().any(|made| made.name.eq_ignore_ascii_case(name));
    let all = with.chain(own).chain(listed.filter(|(name, _)| !hidden(name)));
    let mut fitting: Vec<(How, usize, &str, &str)> = all
        .filter_map(|(name, detail)| {
            let how = typed.how(name)?;
            // The related ones first, as they appear among the joins.
            let place = related.iter().position(|r| r.eq_ignore_ascii_case(name)).unwrap_or(usize::MAX);
            Some((how, place, name, detail))
        })
        .collect();
    fitting.sort_by_key(|(how, place, ..)| (*how, *place));
    // No more are shown, but the one that's there in full has to be among them.
    let mut kept = 0;
    fitting.retain(|(_, _, name, _)| {
        kept += 1;
        kept <= MAX_ITEMS || name.eq_ignore_ascii_case(word)
    });
    let found = |(how, _, name, detail): (How, usize, &str, &str)| Found {
        how,
        item: Suggestion::new(written(name, dialect), SuggestionKind::Table, detail),
    };
    fitting.into_iter().map(found).collect()
}

/// What can come next, where the table after the keyword at `keyword` is all there: `from orders o`
/// has its alias, and `insert into orders` needs none. `None` where it may not be.
fn after_a_table(
    text: &str,
    before: &[&Token],
    keyword: usize,
    dialect: Dialect,
) -> Option<Vec<&'static str>> {
    let last = before.len() - 1;
    let named = |i: usize| i > keyword && is_name(before.get(i));
    let closed = |i: usize| i > keyword && is(text, before.get(i), ")");
    if is(text, before.get(keyword), "INTO") {
        let on_its_way = ["TEMP", "TEMPORARY", "UNLOGGED"];
        let done = closed(last) || named(last) && !is_any(text, before.get(last), &on_its_way);
        return done.then(|| AFTER_INTO.to_vec());
    }
    if !named(last) || is_any(text, before.get(last), scope::after_a_table(dialect)) {
        return None;
    }
    // The table, or the subquery's bracket, that it's the alias of.
    let of = if is(text, before.get(last - 1), "AS") { last.checked_sub(2)? } else { last - 1 };
    let table = named(of) && !is_any(text, before.get(of), &["IGNORE", "LOW_PRIORITY"]);
    (table || closed(of)).then(|| goes_on(text, before, keyword, dialect))
}

/// Whether `before` ends with a table after the keyword at `keyword`: its name, or a call to the
/// function that gives its rows. Not a subquery, which most databases want an alias for.
fn ends_a_table(text: &str, before: &[&Token], keyword: usize) -> bool {
    let called = || opening(text, before).and_then(|open| open.checked_sub(1)).filter(|&i| i > keyword);
    is_name(before.last()) || is(text, before.last(), ")") && called().is_some_and(|i| is_name(before.get(i)))
}

/// The keywords that can come after a table, or after its alias, where `keyword` is the one that
/// brings the table in; the usual ones first. None after `truncate table orders`.
fn goes_on(text: &str, before: &[&Token], keyword: usize, dialect: Dialect) -> Vec<&'static str> {
    use Dialect::{Clickhouse, Duckdb, Mysql, Postgres, Sqlite};
    let brought_in_by = |word: &str| is(text, before.get(keyword), word);
    let comes_after = |word: &str| keyword > 0 && is(text, before.get(keyword - 1), word);
    let has = |word: &str| before.iter().any(|t| is(text, Some(t), word));
    let joins = JOINS.into_iter().filter(|word| match dialect {
        Postgres | Sqlite | Duckdb => true,
        // `from orders full` is an alias to MySQL.
        Mysql => *word != "FULL",
        Clickhouse => *word != "NATURAL",
    });
    let returns = matches!(dialect, Postgres | Sqlite | Duckdb);
    if brought_in_by("UPDATE") {
        let mut words = vec!["SET"];
        words.extend(joins.filter(|_| dialect == Mysql));
        return words;
    }
    if brought_in_by("FROM") && comes_after("DELETE") {
        let mut words = vec!["WHERE"];
        words.extend(matches!(dialect, Postgres | Mysql | Duckdb).then_some("USING"));
        words.extend((dialect == Mysql).then_some(["ORDER", "LIMIT"]).into_iter().flatten());
        words.extend(returns.then_some("RETURNING"));
        return words;
    }
    if !brought_in_by("FROM") && !brought_in_by("JOIN") {
        return Vec::new();
    }
    let on_what = brought_in_by("JOIN") && !comes_after("CROSS") && !comes_after("NATURAL");
    let mut words = if on_what { vec!["ON", "USING"] } else { Vec::new() };
    words.push("WHERE");
    words.extend(joins);
    words.extend(["ORDER", "GROUP", "LIMIT", "UNION", "HAVING"]);
    // SQLite's and MySQL's comes after a LIMIT only.
    words.extend(matches!(dialect, Postgres | Duckdb | Clickhouse).then_some("OFFSET"));
    words.extend(["EXCEPT", "INTERSECT", "WINDOW"]);
    words.extend(matches!(dialect, Postgres | Mysql).then_some("FOR"));
    words.extend(matches!(dialect, Postgres).then_some("FETCH"));
    words.extend((dialect == Mysql).then_some("USE"));
    // INSERT INTO … SELECT … FROM orders ON CONFLICT, which SQLite wants a WHERE before.
    let conflicts = has("INSERT") && matches!(dialect, Postgres | Mysql | Duckdb);
    words.extend((conflicts && !on_what).then_some("ON"));
    let changes = ["INSERT", "UPDATE", "DELETE"].into_iter().any(has);
    words.extend((changes && returns).then_some("RETURNING"));
    // `from orders select id`.
    let begins = keyword == 0 || comes_after("(");
    words.extend((begins && matches!(dialect, Duckdb | Clickhouse)).then_some("SELECT"));
    words
}

/// Whether the word after `before` is a name being given: after AS, after a subquery in FROM, and
/// after a table (its alias), where it may be what comes next too.
fn gives_a_name(
    text: &str,
    before: &[&Token],
    wants_table: bool,
    dialect: Dialect,
    is_table: impl Fn(&str) -> bool,
) -> bool {
    let Some(last) = before.len().checked_sub(1) else { return false };
    if is(text, before.get(last), "AS") {
        // Not CREATE VIEW … AS or PREPARE … AS: a statement follows those.
        return ["SELECT", "FROM", "UPDATE", "INTO"]
            .iter()
            .any(|k| before.iter().any(|t| is(text, Some(t), k)));
    }
    if is(text, before.get(last), ")") {
        return wants_table || opening(text, before).is_some_and(|open| in_from(text, &before[..open]));
    }
    // STRAIGHT_JOIN reads as an alias, but a table follows it.
    wants_table
        && is_name(before.get(last))
        && !is_any(text, before.get(last), scope::after_a_table(dialect))
        && (last > 0 && is(text, before.get(last - 1), ".")
            || is_table(&unquote(&text[before[last].range.clone()])))
}

/// The `(` that the `)` at the end of `words` closes, by index.
fn opening(text: &str, words: &[&Token]) -> Option<usize> {
    let mut depth = 0;
    words.iter().rposition(|t| {
        match &text[t.range.clone()] {
            ")" => depth += 1,
            "(" => depth -= 1,
            _ => {}
        }
        depth == 0
    })
}

/// Whether what follows `before` is one of FROM's or JOIN's.
fn in_from(text: &str, before: &[&Token]) -> bool {
    let last = before.last();
    ["FROM", "JOIN", "LATERAL"].iter().any(|k| is(text, last, k))
        || is(text, last, ",") && {
            let keyword = scope::Blocks::of(text, before).keyword_before(text, before, before.len());
            is(text, keyword.and_then(|i| before.get(i)), "FROM")
        }
}

/// Whether `keyword` can stand after `before`. After a value any can (`id desc`, `total is`);
/// where a value or a name is due, only those that begin a value: `where order` is on its way
/// to `order_id`.
fn keyword_fits(text: &str, before: &[&Token], keyword: &str, wants_table: bool, dialect: Dialect) -> bool {
    let among = |list: &[&str], word: &str| list.iter().any(|k| k.eq_ignore_ascii_case(word));
    let Some(last) = before.last() else { return true };
    let last_text = &text[last.range.clone()];
    let after_a_value = match last.kind {
        Kind::Keyword if wants_table && among(&TABLE_KEYWORDS, last_text) => return false,
        Kind::Keyword => !among(&BEFORE_A_VALUE, last_text),
        Kind::Punct => matches!(last_text, ")" | "]" | "*"),
        _ => true,
    };
    if after_a_value {
        return true;
    }
    if wants_table {
        return false;
    }
    // NOT IN, NOT LIKE.
    let after_not =
        last_text.eq_ignore_ascii_case("NOT") && among(&["BETWEEN", "ILIKE", "IN", "LIKE"], keyword);
    // One that's a function too is the function: `left()`.
    after_not || among(&VALUE_KEYWORDS, keyword) && !among_functions(keyword, dialect)
}

fn among_functions(word: &str, dialect: Dialect) -> bool {
    functions::of(dialect).keys().any(|name| name.eq_ignore_ascii_case(word))
}

/// Puts what `word` already is on top, and says whether that's the word as it stands. Over it
/// only a JOIN's ON clause, which adds to it; under it the names it would be with quotes, behind
/// a table's (`o.id`) or, of a function that every database has, with brackets (`count()`), then
/// the longer ones as they were: `user` is likelier on its way to `user_id` than to `user()`.
fn whole_word_first(items: &mut Vec<Found>, word: &str, keyword_typed: bool, dialect: Dialect) -> bool {
    let same = |found: &Found| match found.item.kind {
        SuggestionKind::Column | SuggestionKind::Function => found.item.text.eq_ignore_ascii_case(word),
        // MySQL can tell `Orders` from `orders`.
        SuggestionKind::Table if dialect == Dialect::Mysql => found.item.text == word,
        SuggestionKind::Table => found.item.text.eq_ignore_ascii_case(word),
        SuggestionKind::Keyword | SuggestionKind::Join | SuggestionKind::Value => false,
    };
    let named = items.iter().position(same).map(|i| items.remove(i).item);
    // A column that several tables have: it's all there, whichever's it is.
    let shared = |found: &&Found| {
        let behind = found.item.text.rsplit_once('.').map(|(_, name)| name);
        found.item.kind == SuggestionKind::Column
            && behind.is_some_and(|name| name.eq_ignore_ascii_case(word))
    };
    let typed = if keyword_typed {
        let is_it = |found: &Found| {
            found.item.kind == SuggestionKind::Keyword && found.item.text.eq_ignore_ascii_case(word)
        };
        items.retain(|found| !is_it(found));
        Some(Suggestion::new(word.to_owned(), SuggestionKind::Keyword, "keyword"))
    } else if let Some(named) = named {
        // In the case it's typed in.
        Some(Suggestion { text: word.to_owned(), ..named })
    } else {
        let theirs: Vec<&str> = items.iter().filter(shared).map(|found| found.item.detail.as_str()).collect();
        let detail = theirs.join(", ");
        (!theirs.is_empty()).then(|| Suggestion::new(word.to_owned(), SuggestionKind::Column, detail))
    };
    items.sort_by_key(|found| {
        let bare = found.item.text.trim_end_matches("()");
        let own_function = found.item.kind == SuggestionKind::Function && !functions::is_common(bare);
        let is_it = !own_function && unquote(bare).eq_ignore_ascii_case(word) || shared(&found);
        match found.item.kind {
            _ if found.how != How::Start => (found.how, 0),
            SuggestionKind::Join => (How::Start, 0),
            SuggestionKind::Keyword => (How::Start, 2),
            _ if is_it => (How::Start, 1),
            _ => (How::Start, 2),
        }
    });
    let joins = items.iter().take_while(|found| found.item.kind == SuggestionKind::Join);
    let joins = joins.take_while(|found| found.how == How::Start).count();
    let whole = typed.is_some() && joins == 0;
    if let Some(typed) = typed {
        items.insert(joins, Found::start(typed));
    }
    whole
}

/// `name` in the case the user is typing in: capitals once they've typed one.
pub(super) fn in_case_of(prefix: &str, name: &str) -> String {
    if prefix.chars().any(char::is_uppercase) { name.to_uppercase() } else { name.to_lowercase() }
}

/// The same for a type or a function. ClickHouse knows most of its own by no capitals but
/// theirs (`toStartOfMonth`, `String`), so those are written as they are.
fn called(prefix: &str, name: &str, dialect: Dialect) -> String {
    let its_own = match dialect {
        Dialect::Clickhouse => !functions::is_common(name) || name.ends_with("trim"),
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => false,
    };
    if its_own { name.to_owned() } else { in_case_of(prefix, name) }
}

/// A table to join, with its ON clause from a foreign key.
struct Join {
    table: String,
    text: String,
    detail: String,
}

/// A foreign key between a table and `other`, whose `other_columns` pair with its `columns`.
pub(super) struct Key<'a> {
    pub other: &'a str,
    other_columns: &'a [String],
    columns: &'a [String],
    /// Those of the side it's defined on.
    own: &'a [String],
}

/// The foreign keys `table` has, and those that point at it: both ways, for one to itself.
pub(super) fn keys_of<'a>(schema: &'a SchemaIndex, table: &'a str) -> impl Iterator<Item = Key<'a>> {
    schema.links.iter().flat_map(move |link| {
        let (from, to) = (&link.from_columns, &link.to_columns);
        let out = Key { other: &link.to, other_columns: to, columns: from, own: from };
        let back = Key { other: &link.from, other_columns: from, columns: to, own: from };
        let out = link.from.eq_ignore_ascii_case(table).then_some(out);
        out.into_iter().chain(link.to.eq_ignore_ascii_case(table).then_some(back))
    })
}

/// What joins the two tables of `key`, called `other` and `here`: `c.id = o.customer_id`.
pub(super) fn condition(key: &Key, other: &str, here: &str, dialect: Dialect) -> String {
    let pairs = key.other_columns.iter().zip(key.columns);
    let equal =
        pairs.map(|(o, n)| format!("{other}.{} = {here}.{}", dialect.identifier(o), dialect.identifier(n)));
    equal.collect::<Vec<_>>().join(" AND ")
}

/// For each foreign key between a table the statement names and another (or
/// the same) table: that table, an alias not yet used, and the ON clause
/// joining them, as the keys pair their columns. The table at the word `typing` is
/// the one being chosen, so it's neither joined with nor has a name to keep free.
fn joins(scope: &Scope, typing: Option<usize>, schema: &SchemaIndex, dialect: Dialect) -> Vec<Join> {
    let named: Vec<&Named> = scope.settled(typing).collect();
    // Each is one choice: its alias only has to be free in the statement.
    let taken: BTreeSet<String> = named.iter().flat_map(|t| t.names()).map(|n| n.to_lowercase()).collect();
    let mut out: Vec<Join> = Vec::new();
    for table in named {
        let Some(here) = table.called() else { continue };
        for key in keys_of(schema, &table.table) {
            let alias = alias_for(key.other, &taken, dialect);
            let on = condition(&key, &alias, here, dialect);
            let text = format!("{} {alias} ON {on}", written(key.other, dialect));
            if !out.iter().any(|j| j.text == text) {
                let detail = format!("on {}", key.own.join(", "));
                out.push(Join { table: key.other.to_owned(), text, detail });
            }
        }
    }
    out
}

/// A short alias for `table`: its words' first letters (`order_items` is
/// `oi`), with a number after it when that's taken or a keyword.
fn alias_for(table: &str, taken: &BTreeSet<String>, d: Dialect) -> String {
    let bare = table.rsplit('.').next().unwrap_or(table);
    let mut base: String =
        bare.split('_').filter_map(|w| w.chars().next()).flat_map(char::to_lowercase).collect();
    if base.is_empty() || !base.chars().next().is_some_and(char::is_alphabetic) {
        base = "t".to_owned();
    }
    let free = |a: &str| !taken.contains(a) && !d.reserves(a);
    if free(&base) {
        return base;
    }
    (2..).map(|n| format!("{base}{n}")).find(|a| free(a)).unwrap()
}

/// The functions of the database's kind that have what's typed, those every database has first:
/// `name()` with the cursor inside, or the bare name before a `(` already there, and the few
/// written without brackets (CURRENT_DATE) as they are.
fn functions_offered(typed: &Typed, prefix: &str, dialect: Dialect, after: &str) -> Vec<Found> {
    let bracket_follows = after.starts_with('(');
    // There are too many of them to look inside their names for a letter or two.
    let least = if prefix.chars().count() < 3 { How::Start } else { How::Words };
    let (common, own): (Vec<&Function>, Vec<_>) =
        functions::of(dialect).values().partition(|function| functions::is_common(function.name));
    let offered = common.into_iter().chain(own).filter_map(|function| {
        let how = typed.how(function.name).filter(|how| *how <= least)?;
        let named = called(prefix, function.name, dialect);
        let brackets = function.takes.is_some() && !bracket_follows;
        Some(Found { how, item: Suggestion::call(named, brackets, function.says()) })
    });
    offered.collect()
}

/// What's said beside a function that isn't its kind of database's, but its own.
pub(super) const OF_THIS_DATABASE: &str = "this database";
/// What's said beside a type.
pub(super) const TYPE: &str = "type";

/// The database's own function or procedure `label`, if it has what's typed.
fn routine(label: &str, typed: &Typed, dialect: Dialect, after: &str) -> Option<Found> {
    let how = typed.how(label)?;
    let item = Suggestion::call(written(label, dialect), !after.starts_with('('), OF_THIS_DATABASE);
    Some(Found { how, item })
}

#[cfg(test)]
mod tests;
