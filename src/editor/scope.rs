//! The tables a statement names and what each is called where: every query in it has its own, and
//! sees those around it (`select … from a x where id in (select … from b x)` has two called `x`).
//! The ones its SQL makes itself are among them: WITH's, subqueries', and those other statements
//! of the tab make (`CREATE TEMP TABLE`).

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

use super::complete::SchemaIndex;
use super::define::{self, Head};
use super::sql::{Dialect, Kind, Token};

/// Each column's name and type.
pub type Columns = Vec<(String, String)>;

pub fn text_of<'a>(text: &'a str, t: Option<&&Token>) -> &'a str {
    t.map_or("", |t| &text[t.range.clone()])
}

pub fn is(text: &str, t: Option<&&Token>, word: &str) -> bool {
    t.is_some_and(|t| text[t.range.clone()].eq_ignore_ascii_case(word))
}

pub fn is_any(text: &str, t: Option<&&Token>, words: &[&str]) -> bool {
    words.iter().any(|word| is(text, t, word))
}

pub fn is_name(t: Option<&&Token>) -> bool {
    t.is_some_and(|t| matches!(t.kind, Kind::Word | Kind::Quoted))
}

pub fn unquote(name: &str) -> String {
    name.trim_matches(|c| c == '"' || c == '`').to_owned()
}

/// The name that SQL gives something by the word `t`: PostgreSQL makes one that's not in quotes
/// all small letters.
fn given_name(text: &str, t: &Token, dialect: Dialect) -> String {
    let name = &text[t.range.clone()];
    if t.kind != Kind::Quoted && dialect.folds_bare_names() { name.to_lowercase() } else { unquote(name) }
}

/// Whether two names are one column's.
fn same_name(a: &str, b: &str, dialect: Dialect) -> bool {
    match dialect {
        Dialect::Postgres | Dialect::Clickhouse => a == b,
        Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => a.to_lowercase() == b.to_lowercase(),
    }
}

/// The `)` that closes the `(` at `open`, by index into `words`.
pub fn closing(text: &str, words: &[&Token], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, t) in words.iter().enumerate().skip(open) {
        match &text[t.range.clone()] {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// `words` split at the commas outside brackets.
pub fn items<'t>(text: &str, words: &[&'t Token]) -> Vec<Vec<&'t Token>> {
    let mut items = vec![Vec::new()];
    let mut depth = 0;
    for t in words {
        match &text[t.range.clone()] {
            "(" => depth += 1,
            ")" => depth -= 1,
            "," if depth == 0 => {
                items.push(Vec::new());
                continue;
            }
            _ => {}
        }
        items.last_mut().unwrap().push(*t);
    }
    items
}

/// The names in a list, in order: `(a, "B")`.
fn names_in(text: &str, words: &[&Token], dialect: Dialect) -> Columns {
    let names = words.iter().filter(|t| is_name(Some(t)));
    names.map(|t| (given_name(text, t, dialect), String::new())).collect()
}

/// A name of one part or several, `shop.orders`, from `at`: its last part, the one before that,
/// and where it ends. `None` when it isn't finished (`shop.`) or isn't one.
fn name_at(text: &str, words: &[&Token], at: usize) -> Option<(Option<String>, String, usize)> {
    let part = |i: usize| is_name(words.get(i)).then(|| unquote(text_of(text, words.get(i))));
    let (mut schema, mut name, mut next) = (None, part(at)?, at + 1);
    while is(text, words.get(next), ".") {
        schema = Some(std::mem::replace(&mut name, part(next + 1)?));
        next += 2;
    }
    Some((schema, name, next))
}

/// Keywords that leave what's being named as it was: `from orders as o, lateral (…) x, `.
const PASSED: [&str; 3] = ["AS", "LATERAL", "ONLY"];

/// The queries of a statement: what each bracket holds, and each SELECT of a UNION.
pub struct Blocks {
    /// Which one each word is in, and last, what comes after them all.
    of: Vec<usize>,
    /// The one around it, and the `(` that opened it.
    around: Vec<(Option<usize>, Option<usize>)>,
}

impl Blocks {
    pub fn of(text: &str, words: &[&Token]) -> Self {
        let mut around = vec![(None, None)];
        let mut now = 0;
        let mut of = Vec::with_capacity(words.len() + 1);
        for (i, t) in words.iter().enumerate() {
            of.push(now);
            if is(text, Some(t), "(") {
                around.push((Some(now), Some(i)));
                now = around.len() - 1;
            } else if is(text, Some(t), ")") {
                now = around[now].0.unwrap_or(now);
            } else if t.kind == Kind::Keyword && is_any(text, Some(t), &["UNION", "INTERSECT", "EXCEPT"]) {
                around.push((around[now].0, None));
                now = around.len() - 1;
            }
        }
        of.push(now);
        Self { of, around }
    }

    /// The one the word at `i` is in.
    pub fn at(&self, i: usize) -> usize {
        self.of[i.min(self.of.len() - 1)]
    }

    /// The query that `block` is a part of: itself, or where it's only a bracket (`count(`) the
    /// one around it. `None` where that has no SELECT.
    pub fn query_of(&self, text: &str, words: &[&Token], block: usize) -> Option<usize> {
        let selects = |block: usize| {
            let select = |i: &usize| words[*i].kind == Kind::Keyword && is(text, words.get(*i), "SELECT");
            (0..words.len()).filter(|i| self.of[*i] == block).any(|i| select(&i))
        };
        let mut around = Some(block);
        while let Some(block) = around {
            if selects(block) {
                return Some(block);
            }
            around = self.around[block].0;
        }
        None
    }

    /// The last keyword before the word at `i` in its own query, or the last at all where
    /// that has none yet: `count(|` goes on what was before its bracket. AS isn't one: after
    /// `from orders as o` it's still FROM's.
    pub fn keyword_before(&self, text: &str, words: &[&Token], i: usize) -> Option<usize> {
        let keyword = |j: &usize| words[*j].kind == Kind::Keyword && !is_any(text, words.get(*j), &PASSED);
        let own = self.at(i);
        let here = (0..i).rev().find(|j| self.of[*j] == own && keyword(j));
        here.or_else(|| (0..i).rev().find(keyword))
    }

    /// Whether the keyword at `i` is one that a table's name comes after. Not the FROM of
    /// `extract(year from x)` or `is distinct from x`, nor the UPDATE of `for update`,
    /// `on update cascade` or an upsert.
    pub fn names_a_table(&self, text: &str, words: &[&Token], i: usize) -> bool {
        const NOT_AN_UPDATE: [&str; 13] =
            ["AFTER", "BEFORE", "DO", "FOR", "GRANT", "KEY", "OF", "ON", "OR", "REVOKE", "THEN", ",", "WHEN"];
        let before = i.checked_sub(1).and_then(|i| words.get(i));
        if is(text, words.get(i), "UPDATE") {
            return !is_any(text, before, &NOT_AN_UPDATE);
        }
        if !is(text, words.get(i), "FROM") {
            return true;
        }
        if is(text, before, "DISTINCT") {
            return false;
        }
        let Some(open) = self.around[self.at(i)].1 else { return true };
        let begins = ["SELECT", "WITH", "FROM", "DELETE", "(", "VALUES", "TABLE", "EXPLAIN"];
        is_any(text, words.get(open + 1), &begins)
    }
}

/// A table a statement names.
#[derive(Clone)]
pub struct Named {
    /// As [`SchemaIndex`] calls it: `users` for `public.users`.
    pub table: String,
    /// What the statement calls it, as SQL: its alias, or its name.
    written: String,
    pub alias: Option<String>,
    /// The columns of one the SQL makes itself, which the index has no word of.
    pub own: Option<Columns>,
    /// Those are all it has, in order.
    whole: bool,
    /// Its name alone.
    name: String,
    in_schema: bool,
    /// The query it's in.
    block: usize,
    /// It's INSERT INTO's.
    into: bool,
    /// It's the row that INSERT was to put in, by a name of its own.
    new_row: bool,
    /// The word that brings it in (FROM, JOIN, UPDATE, INTO or a comma), the first of its own,
    /// and the one after it and its alias, by index. One that ALTER or CREATE is of has none.
    at: Option<At>,
}

#[derive(Clone, Copy, Debug)]
struct At {
    brought: usize,
    first: usize,
    after: usize,
}

impl Named {
    pub fn columns<'a>(&'a self, schema: &'a SchemaIndex) -> &'a [(String, String)] {
        match &self.own {
            Some(own) => own,
            None => schema.columns_of(&self.table).unwrap_or_default(),
        }
    }

    /// What its columns go after, `o` in `o.id`: its alias, or its name, as the statement has it.
    /// `None` for a subquery that has none.
    pub fn called(&self) -> Option<&str> {
        let nameless = self.own.is_some() && self.alias.is_none() && self.written == SUBQUERY;
        (!nameless).then_some(self.written.as_str())
    }

    /// The columns that `*` has of it, in order. `None` while they aren't all known, or where two
    /// go by one name.
    pub fn in_star(&self, schema: &SchemaIndex, dialect: Dialect) -> Option<Columns> {
        let columns: Columns = match &self.own {
            Some(own) => own.clone(),
            None => {
                let all = schema.columns_of(&self.table).unwrap_or_default().iter();
                all.filter(|(name, _)| !schema.is_not_in_star(&self.table, name)).cloned().collect()
            }
        };
        let known = if self.own.is_some() { self.whole } else { schema.has_read(&self.table) };
        let twice = |(i, (name, _)): (usize, &(String, String))| {
            columns[..i].iter().any(|(other, _)| same_name(name, other, dialect))
        };
        (known && !columns.is_empty() && !columns.iter().enumerate().any(twice)).then_some(columns)
    }

    /// Its name, and its alias.
    pub fn names(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.name).chain(&self.alias)
    }

    /// The row an INSERT was to put in it, which goes by `name`.
    pub fn new_row(&self, name: &str) -> Named {
        let (alias, written) = (Some(name.to_owned()), name.to_owned());
        Named { alias, written, into: false, new_row: true, ..self.clone() }
    }

    pub fn is_new_row(&self) -> bool {
        self.new_row
    }

    /// Whether it's INSERT INTO's own table.
    pub fn is_into(&self) -> bool {
        self.into
    }

    /// Whether it's one of the query at `block`.
    pub fn is_in(&self, block: usize) -> bool {
        self.block == block
    }

    /// Whether `name` is its name or its alias.
    pub fn goes_by(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
            || self.alias.as_ref().is_some_and(|alias| alias.eq_ignore_ascii_case(name))
    }

    /// Whether it's a table at all, as far as anyone knows.
    pub fn is_known(&self, schema: &SchemaIndex) -> bool {
        self.own.is_some() || schema.knows_table(&self.table) || schema.has_columns(&self.table)
    }
}

/// What a subquery is called until it has an alias.
const SUBQUERY: &str = "subquery";

/// A table's name as SQL, part by part: `shop.orders`.
pub fn written(name: &str, dialect: Dialect) -> String {
    name.split('.').map(|part| dialect.identifier(part)).collect::<Vec<_>>().join(".")
}

/// A table the SQL makes: a WITH's, or one that another statement of the tab makes.
#[derive(Clone)]
pub struct Made {
    /// As it's written.
    pub name: String,
    pub columns: Columns,
    /// It stands before the database's own of that name.
    pub temporary: bool,
    /// The database's tables its columns come from, while those aren't known.
    wants: Vec<String>,
    /// Its columns are all it has, in order.
    whole: bool,
}

/// The tables made by a tab's other statements, by lowercase name.
#[derive(Default)]
pub struct Tab(HashMap<String, Made>);

impl Tab {
    /// The table `name` here means, when the database's own isn't meant by it.
    fn get(&self, in_schema: Option<&str>, name: &str, schema: &SchemaIndex) -> Option<&Made> {
        match in_schema {
            None => {
                self.0.get(&name.to_lowercase()).filter(|made| made.temporary || !schema.knows_table(name))
            }
            Some(s) if TEMPORARY_SCHEMAS.iter().any(|t| t.eq_ignore_ascii_case(s)) => {
                self.0.get(&name.to_lowercase()).filter(|made| made.temporary)
            }
            Some(s) => self
                .0
                .get(&format!("{s}.{name}").to_lowercase())
                .filter(|_| schema.label_of(s, name).is_none()),
        }
    }

    /// Those a FROM can name that the database doesn't list, by name.
    pub fn listed(&self, schema: &SchemaIndex) -> Vec<&Made> {
        let mut made: Vec<&Made> =
            self.0.values().filter(|made| made.temporary || !schema.knows_table(&made.name)).collect();
        made.sort_by(|a, b| a.name.cmp(&b.name));
        made
    }

    /// Takes in what a statement makes or drops.
    pub fn take_in(&mut self, text: &str, words: &[&Token], schema: &SchemaIndex, dialect: Dialect) {
        for name in dropped(text, words) {
            self.0.remove(&name);
        }
        if let Some(made) = altered(text, words).and_then(|name| self.0.get_mut(&name)) {
            made.whole = false;
        }
        let made = made_by(text, words, &Tables::new(text, words, schema, self, dialect));
        if let Some(made) = made {
            self.0.insert(made.name.to_lowercase(), made);
        }
    }

    /// Takes in what a statement further down makes, unless one of that name is known.
    pub fn take_in_later(&mut self, text: &str, words: &[&Token], schema: &SchemaIndex, dialect: Dialect) {
        let made = made_by(text, words, &Tables::new(text, words, schema, self, dialect));
        if let Some(made) = made {
            self.0.entry(made.name.to_lowercase()).or_insert(made);
        }
    }
}

/// The schemas that PostgreSQL's, SQLite's and DuckDB's temporary tables are in.
const TEMPORARY_SCHEMAS: [&str; 2] = ["temp", "pg_temp"];

/// The tables that `DROP TABLE a, b` and `DROP VIEW a` drop, lowercase.
fn dropped(text: &str, words: &[&Token]) -> Vec<String> {
    let head = Head::of(text, words);
    if !is(text, words.first(), "DROP") || !is_any(text, head.object(words), &["TABLE", "VIEW"]) {
        return Vec::new();
    }
    let from = head.name.min(words.len());
    let names = items(text, &words[from..]).into_iter().filter_map(|item| name_at(text, &item, 0));
    names.map(|(schema, name, _)| key(schema, name).to_lowercase()).collect()
}

/// The table that `ALTER TABLE a` changes, lowercase.
fn altered(text: &str, words: &[&Token]) -> Option<String> {
    let head = Head::of(text, words);
    let alters = is(text, words.first(), "ALTER") && is(text, head.object(words), "TABLE");
    let (schema, name, _) = name_at(text, words, head.name).filter(|_| alters)?;
    Some(key(schema, name).to_lowercase())
}

/// A made table's name: with its schema in front, unless that's where temporary ones are.
fn key(schema: Option<String>, name: String) -> String {
    match schema {
        Some(s) if !TEMPORARY_SCHEMAS.iter().any(|t| t.eq_ignore_ascii_case(&s)) => format!("{s}.{name}"),
        _ => name,
    }
}

/// What a name can be: the database's tables, the tab's, and the statement's own WITH's.
pub struct Tables<'a> {
    pub schema: &'a SchemaIndex,
    pub tab: &'a Tab,
    /// By lowercase name.
    pub with: HashMap<String, Made>,
    dialect: Dialect,
    /// What each subquery gives, by where it is in the text: found once, however many are around it.
    subqueries: RefCell<HashMap<usize, Given>>,
}

impl<'a> Tables<'a> {
    pub fn new(
        text: &str,
        words: &[&Token],
        schema: &'a SchemaIndex,
        tab: &'a Tab,
        dialect: Dialect,
    ) -> Self {
        let mut tables = Self { schema, tab, with: HashMap::new(), dialect, subqueries: RefCell::default() };
        for i in 0..words.len() {
            if words[i].kind == Kind::Keyword && is(text, words.get(i), "WITH") {
                tables.read_with(text, words, i + 1);
            }
        }
        tables
    }

    /// WITH [RECURSIVE] name [(columns)] AS [[NOT] MATERIALIZED] (…), …
    fn read_with(&mut self, text: &str, words: &[&Token], mut at: usize) {
        if is(text, words.get(at), "RECURSIVE") {
            at += 1;
        }
        while is_name(words.get(at)) {
            let name = given_name(text, words[at], self.dialect);
            at += 1;
            let mut listed = Vec::new();
            if is(text, words.get(at), "(") {
                let Some(close) = closing(text, words, at) else { break };
                listed = names_in(text, &words[at + 1..close], self.dialect);
                at = close + 1;
            }
            if !is(text, words.get(at), "AS") {
                break;
            }
            at += 1;
            while words.get(at).is_some_and(|t| matches!(t.kind, Kind::Word | Kind::Keyword)) {
                at += 1;
            }
            let open = is(text, words.get(at), "(");
            let Some(close) = open.then(|| closing(text, words, at)).flatten() else { break };
            let Given { columns, wants, whole } =
                select_columns(text, &words[at + 1..close], self).called(listed);
            self.with.insert(name.to_lowercase(), Made { name, columns, temporary: false, wants, whole });
            at = close + 1;
            if !is(text, words.get(at), ",") {
                break;
            }
            at += 1;
        }
    }

    /// One the SQL makes, when the name means it.
    fn made(&self, in_schema: Option<&str>, name: &str) -> Option<&Made> {
        let with = in_schema.is_none().then(|| self.with.get(&name.to_lowercase())).flatten();
        with.or_else(|| self.tab.get(in_schema, name, self.schema))
    }

    /// Whether `name` alone is some table's.
    pub fn knows(&self, name: &str) -> bool {
        self.made(None, name).is_some() || self.schema.knows_table(name)
    }

    /// The table a name means, whoever's it is.
    pub fn named(&self, in_schema: Option<String>, name: String) -> Named {
        let made = self.made(in_schema.as_deref(), &name);
        let whole = made.is_some_and(|made| made.whole);
        let own = made.map(|made| made.columns.clone());
        let full = in_schema.as_ref().map_or_else(|| name.clone(), |s| format!("{s}.{name}"));
        let written = written(&full, self.dialect);
        let label = in_schema.as_ref().and_then(|s| self.schema.label_of(s, &name));
        let table = label.unwrap_or(full);
        let in_schema = in_schema.is_some();
        Named {
            table,
            written,
            alias: None,
            own,
            whole,
            name,
            in_schema,
            block: 0,
            into: false,
            new_row: false,
            at: None,
        }
    }

    /// The database's tables to ask about, for the columns of the one a name means.
    fn wants(&self, in_schema: Option<&str>, name: &str, table: &str) -> Vec<String> {
        match self.made(in_schema, name) {
            Some(made) => made.wants.clone(),
            None if self.schema.knows_table(table) && !self.schema.has_read(table) => {
                vec![table.to_owned()]
            }
            None => Vec::new(),
        }
    }

    /// The columns of the table called what's at `at`, and what to ask about for them.
    fn columns_at(&self, text: &str, words: &[&Token], at: usize) -> Given {
        let Some((in_schema, name, _)) = name_at(text, words, at) else { return Given::default() };
        let named = self.named(in_schema.clone(), name);
        let wants = self.wants(in_schema.as_deref(), &named.name, &named.table);
        Given { columns: named.columns(self.schema).to_vec(), wants, whole: false }
    }
}

/// What a query gives, or a definition says.
#[derive(Clone, Default)]
struct Given {
    columns: Columns,
    /// The database's tables to ask about while the columns aren't all known.
    wants: Vec<String>,
    /// They are, and in order.
    whole: bool,
}

impl Given {
    /// The same, called what's listed for them instead: `t (a, b) as (select …)`.
    fn called(self, listed: Columns) -> Self {
        let whole = self.whole && (listed.is_empty() || listed.len() == self.columns.len());
        Self { columns: called(listed, self.columns), wants: self.wants, whole }
    }
}

/// `columns`, called what's listed for them instead: `t (a, b) as (select …)`.
fn called(listed: Columns, columns: Columns) -> Columns {
    if listed.is_empty() {
        return columns;
    }
    let types = columns.into_iter().map(|(_, t)| t).chain(std::iter::repeat(String::new()));
    listed
        .into_iter()
        .zip(types)
        .map(|((name, own), t)| (name, if own.is_empty() { t } else { own }))
        .collect()
}

/// The tables a statement names, each in its query.
pub struct Scope {
    pub tables: Vec<Named>,
    /// The database's tables to ask about for the columns that aren't known.
    pub wants: BTreeSet<String>,
    pub blocks: Blocks,
    /// The queries that name something that's no table known of: a file, a function's brackets
    /// still open.
    unclear: BTreeSet<usize>,
}

impl Scope {
    pub fn of(text: &str, words: &[&Token], tables: &Tables) -> Self {
        Self::read(text, words, tables, false)
    }

    /// `top_only`: leaves out those of the queries inside it.
    fn read(text: &str, words: &[&Token], tables: &Tables, top_only: bool) -> Self {
        let blocks = Blocks::of(text, words);
        let mut scope =
            Scope { tables: Vec::new(), wants: BTreeSet::new(), blocks, unclear: BTreeSet::new() };
        // Each query's last keyword so far, by index.
        let mut last: HashMap<usize, usize> = HashMap::new();
        for i in 0..words.len() {
            let block = scope.blocks.at(i);
            let before = last.get(&block).copied();
            let is_keyword = words[i].kind == Kind::Keyword;
            if is_keyword && !is_any(text, words.get(i), &PASSED) {
                last.insert(block, i);
            }
            if top_only && block != 0 {
                continue;
            }
            let names = |i: usize| scope.blocks.names_a_table(text, words, i);
            let introduces = if is_keyword {
                is_any(text, words.get(i), &["FROM", "JOIN", "UPDATE", "INTO"]) && names(i)
            } else {
                // `from a, b`
                is(text, words.get(i), ",")
                    && before.is_some_and(|k| is(text, words.get(k), "FROM") && names(k))
            };
            if introduces {
                let named = scope.tables.len();
                scope.read_table(text, words, tables, i);
                if scope.tables.len() == named {
                    scope.unclear.insert(block);
                }
            }
        }
        scope.read_definition(text, words, tables);
        scope
    }

    /// The table named after the word at `i`.
    fn read_table(&mut self, text: &str, words: &[&Token], tables: &Tables, i: usize) {
        let into = is(text, words.get(i), "INTO");
        let block = self.blocks.at(i);
        let mut at = i + 1;
        while is_any(text, words.get(at), &["LATERAL", "ONLY"]) {
            at += 1;
        }
        // `update ignore t`, `select … into temp t`
        let between: &[&str] = match () {
            () if into => &["TEMP", "TEMPORARY", "UNLOGGED", "TABLE"],
            () if is(text, words.get(i), "UPDATE") => &["IGNORE", "LOW_PRIORITY"],
            () => &[],
        };
        while is_any(text, words.get(at), between) && is_name(words.get(at + 1)) {
            at += 1;
        }
        let first = at;
        let mut table = if is(text, words.get(at), "(") {
            let Some(close) = closing(text, words, at) else { return };
            let start = words[at].range.start;
            let known = tables.subqueries.borrow().get(&start).cloned();
            let given = known.unwrap_or_else(|| {
                let given = select_columns(text, &words[at + 1..close], tables);
                tables.subqueries.borrow_mut().insert(start, given.clone());
                given
            });
            self.wants.extend(given.wants);
            at = close + 1;
            let whole = given.whole;
            Named { own: Some(given.columns), whole, ..tables.named(None, SUBQUERY.to_owned()) }
        } else {
            let Some((in_schema, name, next)) = name_at(text, words, at) else { return };
            let written: String = words[at..next].iter().map(|t| &text[t.range.clone()]).collect();
            at = next;
            if !into && is(text, words.get(at), "(") {
                // A function that gives rows, whose columns only it knows.
                let Some(close) = closing(text, words, at) else { return };
                at = close + 1;
                Named { own: Some(Vec::new()), whole: false, written, ..tables.named(None, name) }
            } else {
                let table = tables.named(in_schema.clone(), name);
                self.wants.extend(tables.wants(in_schema.as_deref(), &table.name, &table.table));
                Named { written, ..table }
            }
        };
        let as_written = is(text, words.get(at), "AS");
        at += usize::from(as_written);
        if is_name(words.get(at))
            && (as_written || !is_any(text, words.get(at), after_a_table(tables.dialect)))
        {
            let alias = unquote(text_of(text, words.get(at)));
            table.written = text_of(text, words.get(at)).to_owned();
            at += 1;
            if is(text, words.get(at), "(")
                && !into
                && let Some(close) = closing(text, words, at)
            {
                let listed = names_in(text, &words[at + 1..close], tables.dialect);
                let all = table.in_star(tables.schema, tables.dialect);
                table.whole = all.is_some_and(|all| all.len() == listed.len());
                table.own = Some(called(listed, table.columns(tables.schema).to_vec()));
            }
            if table.own.is_some() && table.table == SUBQUERY {
                (table.table, table.name) = (alias.clone(), alias.clone());
            }
            table.alias = Some(alias);
        }
        table.block = block;
        table.into = into;
        table.at = Some(At { brought: i, first, after: at });
        // MySQL's name for the row that's inserted: `values (…) as new on duplicate key update`.
        let new = into.then(|| self.new_row(text, words, i, &table, tables)).flatten();
        self.tables.push(table);
        self.tables.extend(new);
    }

    /// `VALUES (…) AS new` or `SET … AS new` after the INTO at `into`.
    fn new_row(
        &self,
        text: &str,
        words: &[&Token],
        into: usize,
        table: &Named,
        tables: &Tables,
    ) -> Option<Named> {
        let mut given = false;
        for at in (into + 1..words.len()).filter(|at| self.blocks.at(*at) == table.block) {
            if is_any(text, words.get(at), &["SELECT", "ON"]) {
                return None;
            }
            given |= is_any(text, words.get(at), &["VALUES", "VALUE", "SET"]);
            if given && is(text, words.get(at), "AS") && is_name(words.get(at + 1)) {
                let name = unquote(text_of(text, words.get(at + 1)));
                let listed = is(text, words.get(at + 2), "(")
                    .then(|| closing(text, words, at + 2))
                    .flatten()
                    .map(|close| names_in(text, &words[at + 3..close], tables.dialect))
                    .unwrap_or_default();
                let columns = || table.columns(tables.schema).to_vec();
                let own = (!listed.is_empty()).then(|| called(listed, columns()));
                let written = text_of(text, words.get(at + 1)).to_owned();
                return Some(Named { own: own.or(table.own.clone()), written, ..table.new_row(&name) });
            }
        }
        None
    }

    /// The table that ALTER TABLE changes, or that CREATE TABLE defines, with what's written of it.
    fn read_definition(&mut self, text: &str, words: &[&Token], tables: &Tables) {
        let head = Head::of(text, words);
        if !is(text, head.object(words), "TABLE") {
            return;
        }
        let Some((in_schema, name, _)) = name_at(text, words, head.name) else { return };
        if is(text, words.first(), "ALTER") {
            let table = tables.named(in_schema.clone(), name);
            self.wants.extend(tables.wants(in_schema.as_deref(), &table.name, &table.table));
            self.tables.push(table);
        } else if is(text, words.first(), "CREATE") && is(text, words.get(head.body), "(") {
            let close = closing(text, words, head.body).unwrap_or(words.len());
            let given = defined_columns(text, &words[head.body + 1..close], tables);
            self.wants.extend(given.wants);
            self.tables.push(Named { own: Some(given.columns), ..tables.named(in_schema, name) });
        }
    }

    /// The table `name` means in the query at `block`: its own, or the nearest around it. An
    /// alias is the table's whatever that is; a name only of one that's known.
    pub fn find(&self, name: &str, block: usize, schema: &SchemaIndex) -> Option<&Named> {
        let called = |t: &&Named| t.alias.as_ref().is_some_and(|a| a.eq_ignore_ascii_case(name));
        let named = |t: &&Named| t.name.eq_ignore_ascii_case(name) && t.is_known(schema);
        let among = |tables: &[&Named]| -> Option<usize> {
            let last = |f: &dyn Fn(&&Named) -> bool| tables.iter().rposition(f);
            last(&called)
                .or_else(|| last(&|t| named(t) && !t.in_schema))
                .or_else(|| tables.iter().position(named))
        };
        let mut around = Some(block);
        while let Some(block) = around {
            let here: Vec<&Named> = self.tables.iter().filter(|t| t.block == block).collect();
            if let Some(i) = among(&here) {
                return Some(here[i]);
            }
            around = self.blocks.around[block].0;
        }
        // Not in sight, but it's what's written: a bracket may still be missing.
        let all: Vec<&Named> = self.tables.iter().collect();
        among(&all).map(|i| all[i])
    }

    /// The tables it names, but the one whose name begins with the word at `typing`: that's still
    /// being written.
    pub fn settled(&self, typing: Option<usize>) -> impl Iterator<Item = &Named> {
        self.tables.iter().filter(move |t| t.at.is_none_or(|at| Some(at.first) != typing))
    }

    /// The table joined by a JOIN that's come to its ON, which is the last word before `at`, and
    /// those named before it in its query.
    pub fn joined_on(&self, text: &str, words: &[&Token], at: usize) -> Option<(&Named, Vec<&Named>)> {
        let on = at.checked_sub(1).filter(|on| is(text, words.get(*on), "ON"))?;
        let ends = |t: &&Named| t.at.is_some_and(|a| a.after == on && is(text, words.get(a.brought), "JOIN"));
        let joined = self.tables.iter().find(ends)?;
        let earlier = |t: &&Named| t.block == joined.block && t.at.is_some_and(|a| a.after < on);
        Some((joined, self.tables.iter().filter(earlier).filter(|t| !std::ptr::eq(*t, joined)).collect()))
    }

    /// The table that the UPDATE around `block` changes.
    pub fn updated(&self, text: &str, words: &[&Token], block: usize) -> Option<&Named> {
        let brought = |t: &&Named| t.at.is_some_and(|a| is(text, words.get(a.brought), "UPDATE"));
        self.by_query(block).into_iter().flat_map(|(_, tables)| tables).find(brought)
    }

    /// The tables whose columns can be named in the query at `block`, the nearest first. All of
    /// them, where it names none yet.
    pub fn in_sight(&self, block: usize) -> Vec<&Named> {
        let seen: Vec<&Named> = self.by_query(block).into_iter().flat_map(|(_, tables)| tables).collect();
        if seen.is_empty() { self.tables.iter().collect() } else { seen }
    }

    /// The tables of the query at `block`, then those of each around it. None for one with none.
    pub fn by_query(&self, block: usize) -> Vec<(usize, Vec<&Named>)> {
        let mut queries = Vec::new();
        let mut around = Some(block);
        while let Some(block) = around {
            let here: Vec<&Named> = self.tables.iter().filter(|t| t.block == block).collect();
            if !here.is_empty() {
                queries.push((block, here));
            }
            around = self.blocks.around[block].0;
        }
        queries
    }

    /// The columns that the joins of the query at `block` match by name, `using (order_id)`: each
    /// is one column however many tables have it. `None` where it's all they share (NATURAL).
    pub fn merged(&self, text: &str, words: &[&Token], block: usize) -> Option<BTreeSet<String>> {
        let mut merged = BTreeSet::new();
        for i in (0..words.len()).filter(|i| self.blocks.at(*i) == block) {
            if words[i].kind == Kind::Keyword && is(text, words.get(i), "NATURAL") {
                return None;
            }
            if words[i].kind == Kind::Keyword && is(text, words.get(i), "USING") {
                merged.extend(used(text, words, i).map(|t| unquote(&text[t.range.clone()]).to_lowercase()));
            }
        }
        Some(merged)
    }

    /// The columns `*` stands for in the query at `block`, in the order the database gives them,
    /// each with the table it's of, or none where a join has made one of two. `None` while it's
    /// not known what they all are.
    fn in_star(
        &self,
        text: &str,
        words: &[&Token],
        block: usize,
        tables: &Tables,
    ) -> Option<Vec<(String, String, Option<&Named>)>> {
        type Column<'a> = (String, String, Option<&'a Named>);
        let (schema, dialect) = (tables.schema, tables.dialect);
        let own = |i: &usize| self.blocks.at(*i) == block;
        let same = |a: &Column, b: &Column| same_name(&a.0, &b.0, dialect);
        let read: Vec<(&Named, At)> = self
            .tables
            .iter()
            .filter(|t| t.is_in(block) && !t.into)
            .filter_map(|t| Some((t, t.at?)))
            .collect();
        let from = read.first()?.1.brought;
        if self.unclear.contains(&block) || !is(text, words.get(from), "FROM") {
            return None;
        }
        // Every comma of FROM's has to have brought one of them. `on a.x = b.x, c` isn't read so.
        let ends = |i: &usize| is_any(text, words.get(*i), &AFTER_FROM);
        let end = (from + 1..words.len()).filter(own).find(ends).unwrap_or(words.len());
        let brought = |i: usize| read.iter().any(|(_, at)| at.brought == i);
        let missed = |i: usize| is(text, words.get(i), ",") && !brought(i);
        let odd = |i: usize| is_any(text, words.get(i), &["STRAIGHT_JOIN", "PIVOT", "UNPIVOT"]);
        if (from..end).filter(own).any(|i| missed(i) || odd(i)) {
            return None;
        }
        let mut all: Vec<Column> = Vec::new();
        for (table, at) in &read {
            let after = at.after + usize::from(is(text, words.get(at.after), "FINAL"));
            let next = words.get(after).filter(|_| after < end && own(&after));
            let known = |t: &&Token| {
                is_any(text, Some(t), &JOINING) || is_any(text, Some(t), &["ON", "USING", ",", ")"])
            };
            if !next.is_none_or(known) {
                return None;
            }
            let columns = table.in_star(schema, dialect)?;
            let columns: Vec<Column> = columns.into_iter().map(|(n, t)| (n, t, Some(*table))).collect();
            if !is(text, words.get(at.brought), "JOIN") {
                all.extend(columns);
                continue;
            }
            let kind = words[..at.brought].iter().rev().take_while(|t| is_any(text, Some(t), &JOINING));
            let kind: Vec<String> = kind.map(|t| text[t.range.clone()].to_uppercase()).collect();
            let is_a = |word: &str| kind.iter().any(|k| k == word);
            if ["ANTI", "ARRAY", "ASOF", "PASTE", "POSITIONAL", "SEMI"].into_iter().any(is_a) {
                return None;
            }
            let mut shared: Vec<Column> = if is_a("NATURAL") {
                all.iter().filter(|left| columns.iter().any(|right| same(left, right))).cloned().collect()
            } else if is(text, words.get(at.after), "USING") {
                let named = used(text, words, at.after).map(|t| given_name(text, t, dialect));
                let of_left = |name: String| all.iter().find(|l| same_name(&l.0, &name, dialect)).cloned();
                named.map(of_left).collect::<Option<_>>()?
            } else {
                Vec::new()
            };
            shared.iter_mut().for_each(|column| column.2 = None);
            let is_shared = |column: &Column| shared.iter().any(|s| same(s, column));
            let is_whole = |side: &[Column]| side.iter().filter(|c| is_shared(c)).count() == shared.len();
            if !is_whole(&all) || !is_whole(&columns) {
                return None;
            }
            match dialect {
                // They stay where the first table has them.
                Dialect::Sqlite | Dialect::Duckdb => {
                    all.iter_mut().filter(|c| is_shared(c)).for_each(|c| c.2 = None);
                    all.extend(columns.into_iter().filter(|c| !is_shared(c)));
                }
                // They come first, as listed; on MySQL as the table has them that all of whose
                // rows are kept.
                Dialect::Postgres | Dialect::Clickhouse | Dialect::Mysql => {
                    let (one, other) = match dialect {
                        Dialect::Mysql if is_a("RIGHT") => (columns, all),
                        _ => (all, columns),
                    };
                    if dialect == Dialect::Mysql {
                        shared.sort_by_key(|s| one.iter().position(|c| same(c, s)));
                    }
                    let rest = one.into_iter().chain(other).filter(|c| !shared.iter().any(|s| same(s, c)));
                    let rest: Vec<Column> = rest.collect();
                    all = shared;
                    all.extend(rest);
                }
            }
        }
        // One made of two is meant by its name alone, which has to be nothing else's then.
        let unclear = |c: &Column| c.2.is_none() && all.iter().filter(|other| same(other, c)).count() > 1;
        (!all.iter().any(unclear)).then_some(all)
    }

    /// What `*` stands for in the query at `block`, as SQL: each column by its name where only one table
    /// is read, and otherwise behind its table's.
    pub fn starred(
        &self,
        text: &str,
        words: &[&Token],
        block: usize,
        tables: &Tables,
    ) -> Option<Vec<String>> {
        let all = self.in_star(text, words, block, tables)?;
        let one = self.tables.iter().filter(|t| t.is_in(block) && !t.into).count() == 1;
        let column = |(name, _, of): &(String, String, Option<&Named>)| {
            let name = tables.dialect.identifier(name);
            match of {
                Some(table) if !one => Some(format!("{}.{name}", table.called()?)),
                _ => Some(name),
            }
        };
        all.iter().map(column).collect()
    }

    /// The table of the last INSERT INTO.
    pub fn inserted_into(&self) -> Option<&Named> {
        self.tables.iter().rfind(|t| t.into)
    }
}

/// What a JOIN can have in front of it.
const JOINING: [&str; 17] = [
    "ALL",
    "ANTI",
    "ANY",
    "ARRAY",
    "ASOF",
    "CROSS",
    "FULL",
    "GLOBAL",
    "INNER",
    "JOIN",
    "LEFT",
    "NATURAL",
    "OUTER",
    "PASTE",
    "POSITIONAL",
    "RIGHT",
    "SEMI",
];
/// Keywords that end what a query reads from.
const AFTER_FROM: [&str; 18] = [
    "EXCEPT",
    "FETCH",
    "FOR",
    "FORMAT",
    "GROUP",
    "HAVING",
    "INTERSECT",
    "INTO",
    "LIMIT",
    "OFFSET",
    "ORDER",
    "PREWHERE",
    "QUALIFY",
    "SELECT",
    "SETTINGS",
    "UNION",
    "WHERE",
    "WINDOW",
];

/// The names after the USING at `i`. ClickHouse's needs no brackets.
fn used<'t>(text: &str, words: &[&'t Token], i: usize) -> impl Iterator<Item = &'t Token> {
    let mut at = i + 1 + usize::from(is(text, words.get(i + 1), "("));
    let mut names = Vec::new();
    while let Some(name) = words.get(at).filter(|t| is_name(Some(t))) {
        names.push(*name);
        at += 1 + usize::from(is(text, words.get(at + 1), ","));
    }
    names.into_iter()
}

/// Words that can come after a table and aren't its alias, though they aren't kept for that.
/// Those only ClickHouse has are aliases like any other elsewhere, and the other way round.
pub fn after_a_table(dialect: Dialect) -> &'static [&'static str] {
    match dialect {
        Dialect::Clickhouse => &[
            "ANTI", "ANY", "ARRAY", "ASOF", "FINAL", "FORMAT", "GLOBAL", "PASTE", "PREWHERE", "QUALIFY",
            "SAMPLE", "SEMI", "SETTINGS",
        ],
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => &[
            "ANTI",
            "ASOF",
            "PIVOT",
            "POSITIONAL",
            "QUALIFY",
            "SEMI",
            "STRAIGHT_JOIN",
            "TABLESAMPLE",
            "UNPIVOT",
        ],
    }
}

/// A SELECT's items, by the words of each, without its DISTINCT or ALL. `None` for what has no
/// SELECT.
pub fn select_items<'t>(text: &str, words: &[&'t Token]) -> Option<Vec<Vec<&'t Token>>> {
    let at_depth_0 = |from: usize, word: &str| {
        let is_it = |i: &usize| words[*i].kind == Kind::Keyword && is(text, words.get(*i), word);
        top_level(text, words, from).find(is_it)
    };
    let select = at_depth_0(0, "SELECT")?;
    let ends = ["FROM", "INTO", "UNION", "INTERSECT", "EXCEPT"];
    let end = ends.iter().filter_map(|w| at_depth_0(select + 1, w)).min().unwrap_or(words.len());
    let mut items = items(text, &words[select + 1..end]);
    for item in &mut items {
        let begins = item.iter().take_while(|t| is_any(text, Some(t), &["DISTINCT", "ALL"])).count();
        item.drain(..begins);
    }
    Some(items)
}

/// The word that one of a SELECT's items goes by in what it gives, and whether it's a name it was
/// given: x AS name, or x name (after a name, a bracket or END); else it's a column, bare or after
/// its table. `count(*)` has none, nor has `id::text`.
pub fn item_name<'t>(text: &str, item: &[&'t Token]) -> Option<(&'t Token, bool)> {
    let n = item.len();
    let before = item.get(n.wrapping_sub(2));
    // Behind these a keyword is a name like any other: `created as first`.
    let named = is_any(text, before, &["AS", "."]);
    let last = *item.last().filter(|t| is_name(Some(t)) || named && t.kind == Kind::Keyword)?;
    let given = n >= 2 && (is_any(text, before, &["AS", ")", "END"]) || is_name(before));
    let plain = n == 1 || n == 3 && is(text, item.get(1), ".");
    (given || plain).then_some((last, !plain))
}

/// The columns a query's SELECT gives, by name: what each item is called, `*` and `t.*` as the
/// tables they stand for. Items with no name of their own are left out.
fn select_columns(text: &str, words: &[&Token], tables: &Tables) -> Given {
    let Some(items) = select_items(text, words) else { return Given::default() };
    let inner = Scope::read(text, words, tables, true);
    let (schema, dialect) = (tables.schema, tables.dialect);
    // INSERT INTO's and SELECT INTO's isn't one that's read.
    let sources: Vec<&Named> = inner.tables.iter().filter(|t| t.block == 0 && !t.into).collect();
    let type_of = |name: &str| {
        let all = sources.iter().flat_map(|t| t.columns(schema));
        all.into_iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map_or_else(String::new, |(_, t)| t.clone())
    };
    let (mut columns, mut whole) = (Vec::new(), true);
    for item in items.iter().filter(|item| !item.is_empty()) {
        let n = item.len();
        let word = |i: usize| &text[item[i].range.clone()];
        if word(n - 1) == "*" {
            // * is every table's columns; t.* is t's.
            let (all, known) = if n >= 3 && word(n - 2) == "." {
                let table = inner.find(&unquote(word(n - 3)), 0, schema);
                let all = table.map(|t| t.columns(schema).to_vec());
                (all.unwrap_or_default(), table.and_then(|t| t.in_star(schema, dialect)))
            } else {
                // `distinct on (a) *`
                let alone = n == 1 || is(text, item.first(), "ON");
                let known = inner.in_star(text, words, 0, tables).filter(|_| alone);
                let known = known.map(|all| all.into_iter().map(|(name, t, _)| (name, t)).collect());
                (sources.iter().flat_map(|t| t.columns(schema)).cloned().collect(), known)
            };
            whole &= known.is_some();
            columns.extend(known.unwrap_or(all));
            continue;
        }
        // A column can be called as a keyword is: `select key`.
        let is_column = |t: &&Token| {
            let all = sources.iter().flat_map(|source| source.columns(schema));
            all.into_iter().any(|(column, _)| is(text, Some(t), column))
        };
        let alone = item.first().filter(|t| n == 1 && is_column(t)).map(|t| (*t, false));
        let Some((name, given)) = item_name(text, item).or(alone) else {
            whole = false;
            continue;
        };
        // `total amount`, `o.total as amount`: the column's type still.
        let named = if is(text, item.get(n.wrapping_sub(2)), "AS") { n - 2 } else { n - usize::from(given) };
        let column = item.get(named.wrapping_sub(1)).filter(|t| is_name(Some(t)));
        let type_name = match column {
            Some(_) if named == 1 || named == 3 && word(1) == "." => type_of(&unquote(word(named - 1))),
            _ => String::new(),
        };
        columns.push((given_name(text, name, dialect), type_name));
    }
    Given { columns, wants: inner.wants.into_iter().collect(), whole }
}

/// The columns that what's in CREATE TABLE's brackets defines, with their types as written.
fn defined_columns(text: &str, words: &[&Token], tables: &Tables) -> Given {
    let mut given = Given { whole: true, ..Given::default() };
    // `*` leaves these out.
    let apart = |t: &&Token| is_any(text, Some(t), &["ALIAS", "EPHEMERAL", "INVISIBLE", "MATERIALIZED"]);
    for item in items(text, words) {
        let Some(first) = item.first() else { continue };
        given.whole &= !item[1..].iter().any(apart);
        if is(text, Some(first), "LIKE") && first.kind == Kind::Keyword {
            let like = tables.columns_at(text, &item, 1);
            given.columns.extend(like.columns);
            given.wants.extend(like.wants);
            given.whole = false;
        } else if first.kind != Kind::Punct && !define::starts_a_constraint(text, first, tables.dialect) {
            let name = given_name(text, first, tables.dialect);
            given.columns.push((name, define::type_in(text, &item[1..]).to_owned()));
        }
    }
    given
}

/// The table or view that a statement makes: CREATE's, or PostgreSQL's `SELECT … INTO`.
fn made_by(text: &str, words: &[&Token], tables: &Tables) -> Option<Made> {
    if is_any(text, words.first(), &["SELECT", "WITH"]) {
        let into = match tables.dialect {
            Dialect::Postgres => top_level(text, words, 0).find(|i| is(text, words.get(*i), "INTO"))?,
            // Theirs is for variables and files, if they have it.
            Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => return None,
        };
        let mut at = into + 1;
        let mut temporary = false;
        while is_any(text, words.get(at), &["TEMP", "TEMPORARY", "UNLOGGED", "TABLE"])
            && is_name(words.get(at + 1))
        {
            temporary |= is_any(text, words.get(at), &["TEMP", "TEMPORARY"]);
            at += 1;
        }
        let (in_schema, name, _) = name_at(text, words, at)?;
        let Given { columns, wants, whole } = select_columns(text, words, tables);
        let name = made_name(text, words, at, key(in_schema, name), tables.dialect);
        return Some(Made { name, columns, temporary, wants, whole });
    }
    let head = Head::of(text, words);
    let object = head.object?;
    if !is(text, words.first(), "CREATE") || !is_any(text, words.get(object), &["TABLE", "VIEW"]) {
        return None;
    }
    let (in_schema, name, mut at) = name_at(text, words, head.name)?;
    let is_temporary = |s: &String| TEMPORARY_SCHEMAS.iter().any(|t| t.eq_ignore_ascii_case(s));
    let temporary = words[..object].iter().any(|t| is_any(text, Some(t), &["TEMP", "TEMPORARY"]))
        || in_schema.as_ref().is_some_and(is_temporary);
    let mut listed = Given::default();
    if is(text, words.get(at), "(") {
        let close = closing(text, words, at).unwrap_or(words.len());
        listed = defined_columns(text, &words[at + 1..close], tables);
        at = (close + 1).min(words.len());
    }
    let mut given = made_from(text, words, at, tables);
    given.wants.extend(listed.wants);
    let typed = listed.columns.iter().any(|(_, t)| !t.is_empty());
    if typed {
        // MySQL's, both: those listed, then the query's others.
        let is_listed = |name: &str| listed.columns.iter().any(|(l, _)| l.eq_ignore_ascii_case(name));
        let others = given.columns.into_iter().filter(|(n, _)| !is_listed(n));
        let after = ["AS", "CLONE", "INHERITS", "LIKE", "OF", "SELECT"];
        given.whole = listed.whole && !words[at..].iter().any(|t| is_any(text, Some(t), &after));
        given.columns = listed.columns.iter().cloned().chain(others).collect();
    } else {
        given = given.called(listed.columns);
    }
    let name = made_name(text, words, head.name, key(in_schema, name), tables.dialect);
    Some(Made { name, columns: given.columns, temporary, wants: given.wants, whole: given.whole })
}

/// What the table called `name` from `at` on is called once it's made.
fn made_name(text: &str, words: &[&Token], at: usize, name: String, dialect: Dialect) -> String {
    let parts = words[at..].iter().take_while(|t| is_name(Some(t)) || is(text, Some(t), "."));
    let quoted = parts.into_iter().any(|t| t.kind == Kind::Quoted);
    if dialect.folds_bare_names() && !quoted { name.to_lowercase() } else { name }
}

/// The columns of what a table is made from, looked for from `at`: `as select …`, `like other`,
/// `as table other`, `partition of other`.
fn made_from(text: &str, words: &[&Token], at: usize, tables: &Tables) -> Given {
    for i in top_level(text, words, at) {
        let next = words.get(i + 1);
        match text_of(text, words.get(i)).to_ascii_uppercase().as_str() {
            "AS" if is(text, next, "(") => {
                let close = closing(text, words, i + 1).unwrap_or(words.len());
                return select_columns(text, &words[i + 2..close], tables);
            }
            "AS" if is(text, next, "TABLE") => return tables.columns_at(text, words, i + 2),
            "AS" | "SELECT" => return select_columns(text, &words[i..], tables),
            "LIKE" | "OF" => return tables.columns_at(text, words, i + 1),
            _ => {}
        }
    }
    Given::default()
}

/// The words from `at` on that are in no brackets, by index.
fn top_level<'t>(text: &'t str, words: &'t [&'t Token], at: usize) -> impl Iterator<Item = usize> + 't {
    let mut depth = 0;
    (at.min(words.len())..words.len()).filter(move |i| {
        match text_of(text, words.get(*i)) {
            "(" => depth += 1,
            ")" => depth -= 1,
            _ => return depth == 0,
        }
        false
    })
}

/// Inside `INSERT INTO t (…` or `REFERENCES t (…`: t, and the columns listed before the cursor,
/// which is after `before`.
pub fn column_list(text: &str, before: &[&Token], tables: &Tables) -> Option<(Named, Vec<String>)> {
    let k = innermost_open(text, before)?;
    let at = |back: usize| k.checked_sub(back).and_then(|i| before.get(i));
    let name = |back: usize| unquote(text_of(text, at(back)));
    let opens = |back: usize| is_any(text, at(back), &["INTO", "REFERENCES"]);
    if !is_name(at(1)) {
        return None;
    }
    let table = if is(text, at(2), ".") && is_name(at(3)) && opens(4) {
        tables.named(Some(name(3)), name(1))
    } else if opens(2) {
        tables.named(None, name(1))
    } else {
        return None;
    };
    let listed = before[k + 1..].iter().filter(|t| is_name(Some(t)));
    Some((table, listed.map(|t| unquote(&text[t.range.clone()])).collect()))
}

/// The innermost bracket still open after `before`, by index.
pub fn innermost_open(text: &str, before: &[&Token]) -> Option<usize> {
    let mut open = Vec::new();
    for (i, t) in before.iter().enumerate() {
        match &text[t.range.clone()] {
            "(" => open.push(i),
            ")" => {
                open.pop();
            }
            _ => {}
        }
    }
    open.pop()
}

/// Statements as ranges into `tokens`, each with where it is in the text, split at `;` and at
/// what a `DELIMITER` line says; `None` in place of such a line.
pub fn statements(text: &str, tokens: &[Token]) -> Vec<(Range<usize>, Option<Range<usize>>)> {
    let mut out = Vec::new();
    let (mut first, mut start) = (0, 0);
    for (i, t) in tokens.iter().enumerate() {
        let ends = match t.kind {
            Kind::Command | Kind::Delimiter => true,
            Kind::Punct => &text[t.range.clone()] == ";",
            _ => false,
        };
        if ends {
            out.push((start..t.range.start, Some(first..i)));
            if t.kind == Kind::Command {
                out.push((t.range.clone(), None));
            }
            (first, start) = (i + 1, t.range.end);
        }
    }
    out.push((start..text.len(), Some(first..tokens.len())));
    out
}
