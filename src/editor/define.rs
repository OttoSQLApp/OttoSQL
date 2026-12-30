//! What CREATE and ALTER want at a place in them: a new name, a column's type, or one of the few
//! keywords that go there. Read word by word ([`Walk`]), so that colouring a long script asks it
//! of every word.

use super::scope::{innermost_open, is, is_any, text_of};
use super::sql::{Dialect, Kind, Token};

/// What a statement makes, changes or drops, from its first words: `create temp table t (`.
#[derive(Clone, Debug)]
pub struct Head {
    /// The word that says what it is, by index: TABLE.
    pub object: Option<usize>,
    /// Where its name is, after `IF NOT EXISTS`.
    pub name: usize,
    /// What comes after its name. After the first word, in any other statement; past the end while
    /// the name isn't there yet.
    pub body: usize,
}

const OBJECTS: [&str; 25] = [
    "AGGREGATE",
    "COLLATION",
    "DATABASE",
    "DOMAIN",
    "EVENT",
    "EXTENSION",
    "FUNCTION",
    "INDEX",
    "MACRO",
    "OPERATOR",
    "POLICY",
    "PROCEDURE",
    "PUBLICATION",
    "ROLE",
    "RULE",
    "SCHEMA",
    "SECRET",
    "SEQUENCE",
    "SERVER",
    "SUBSCRIPTION",
    "TABLE",
    "TRIGGER",
    "TYPE",
    "USER",
    "VIEW",
];

/// What can be between CREATE and what it makes.
const MODIFIERS: [&str; 16] = [
    "CONSTRAINT",
    "EXTERNAL",
    "FOREIGN",
    "FULLTEXT",
    "GLOBAL",
    "LOCAL",
    "MATERIALIZED",
    "OR",
    "RECURSIVE",
    "REPLACE",
    "SPATIAL",
    "TEMP",
    "TEMPORARY",
    "UNIQUE",
    "UNLOGGED",
    "VIRTUAL",
];

impl Head {
    pub fn of(text: &str, words: &[&Token]) -> Self {
        // MySQL's `create definer = me@localhost sql security definer view v`.
        const FAR_ENOUGH: usize = 16;
        if !is_any(text, words.first(), &["CREATE", "ALTER", "DROP"]) {
            return Self { object: None, name: 1, body: 1 };
        }
        let object = (1..words.len().min(FAR_ENOUGH))
            .take_while(|i| !is(text, words.get(*i), "("))
            .find(|i| words[*i].kind != Kind::Quoted && is_any(text, words.get(*i), &OBJECTS));
        let Some(object) = object else {
            return Self { object: None, name: usize::MAX, body: usize::MAX };
        };
        let mut name = object + 1;
        while is_any(text, words.get(name), &["CONCURRENTLY", "IF", "NOT", "EXISTS", "ONLY"]) {
            name += 1;
        }
        // An index can go without one.
        if is(text, words.get(name), "ON") && is(text, words.get(object), "INDEX") {
            return Self { object: Some(object), name, body: name };
        }
        if words.get(name).is_none_or(|t| t.kind == Kind::Punct) {
            return Self { object: Some(object), name, body: usize::MAX };
        }
        let mut body = name + 1;
        while is(text, words.get(body), ".") {
            body += 2;
        }
        // ClickHouse's `create table t on cluster c (`; nobody else has it there.
        if is(text, words.get(body), "ON") && is(text, words.get(body + 1), "CLUSTER") {
            body += 3;
        }
        Self { object: Some(object), name, body }
    }

    /// The word that says what it is.
    pub fn object<'t>(&self, words: &'t [&'t Token]) -> Option<&'t &'t Token> {
        self.object.and_then(|i| words.get(i))
    }
}

/// What can come at a place in CREATE or ALTER.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wants {
    /// What to make or change: TABLE, VIEW.
    Object,
    /// A name nothing has yet.
    NewName,
    /// A new column's name, or a constraint in place of one.
    Definition,
    Type,
    /// After a column's type: NOT NULL, DEFAULT.
    Constraint,
    /// The table that REFERENCES points at.
    Table,
    /// After CREATE TABLE's name, or its brackets.
    Options,
    /// What ALTER TABLE does: ADD, DROP.
    Action,
    /// One of the columns of the table altered, or COLUMN before it.
    Column,
    /// What's changed of it: TYPE, SET.
    Change,
}

impl Wants {
    /// The keywords that can stand there, besides those that are so only in places
    /// ([`super::placed`]).
    pub fn keywords(self) -> &'static [&'static str] {
        match self {
            Self::Object => &["TABLE", "VIEW", "INDEX", "UNIQUE", "SCHEMA", "DATABASE", "OR", "REPLACE"],
            Self::NewName | Self::Type | Self::Table => &[],
            Self::Definition => &["PRIMARY", "FOREIGN", "UNIQUE", "CHECK", "CONSTRAINT"],
            Self::Constraint => &[
                "NOT",
                "NULL",
                "PRIMARY",
                "KEY",
                "DEFAULT",
                "REFERENCES",
                "UNIQUE",
                "CHECK",
                "CONSTRAINT",
                "ON",
                "DELETE",
                "UPDATE",
                "CASCADE",
                "SET",
                "AS",
                "BY",
                "FIRST",
                "USING",
                "TRUE",
                "FALSE",
            ],
            Self::Options => &[
                "AS",
                "LIKE",
                "PARTITION",
                "BY",
                "USING",
                "WITH",
                "ON",
                "COMMIT",
                "DELETE",
                "DROP",
                "DEFAULT",
            ],
            Self::Action => &["ADD", "ALTER", "DROP", "RENAME", "SET"],
            Self::Column => &["COLUMN", "CONSTRAINT", "PRIMARY", "FOREIGN", "INDEX", "KEY", "IF", "TO"],
            Self::Change => &["SET", "DROP", "DEFAULT", "NOT", "NULL"],
        }
    }
}

/// Whether `first`, where a column's name would be, starts something else instead.
pub fn starts_a_constraint(text: &str, first: &Token, dialect: Dialect) -> bool {
    let more: &[&str] = match dialect {
        Dialect::Postgres => &["EXCLUDE", "LIKE"],
        Dialect::Mysql => &["FULLTEXT", "INDEX", "KEY", "LIKE", "SPATIAL"],
        Dialect::Clickhouse => &["INDEX", "PROJECTION"],
        Dialect::Sqlite | Dialect::Duckdb => &[],
    };
    first.kind != Kind::Quoted
        && (is_any(text, Some(&first), &["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"])
            || is_any(text, Some(&first), more))
}

/// The type a column's definition gives, after its name: `varchar(20) not null` has `varchar(20)`.
pub fn type_in<'a>(text: &'a str, after_name: &[&Token]) -> &'a str {
    const ENDS: [&str; 10] = [
        "AUTOINCREMENT",
        "AUTO_INCREMENT",
        "CHARACTER",
        "COLLATE",
        "COMMENT",
        "COMPRESSION",
        "GENERATED",
        "INVISIBLE",
        "STORAGE",
        "VISIBLE",
    ];
    // Not SET first, MySQL's `set('a', 'b')`, nor `timestamp with time zone`.
    let ends = |i: usize, t: &&Token| match t.kind {
        Kind::Keyword => !is(text, Some(t), if i == 0 { "SET" } else { "WITH" }),
        _ => i > 0 && is_any(text, Some(t), &ENDS),
    };
    let mut depth = 0;
    let end = after_name.iter().enumerate().position(|(i, t)| {
        match text_of(text, Some(t)) {
            "(" => depth += 1,
            ")" => depth -= 1,
            _ => return depth == 0 && ends(i, t),
        }
        false
    });
    match &after_name[..end.unwrap_or(after_name.len())] {
        [] => "",
        [first, .., last] => &text[first.range.start..last.range.end],
        [one] => &text[one.range.clone()],
    }
}

/// Goes through a statement word by word, knowing at each what its place wants.
pub struct Walk<'a> {
    pub text: &'a str,
    pub words: &'a [&'a Token],
    pub dialect: Dialect,
    pub head: Head,
    /// The word it's before.
    pub at: usize,
    pub depth: usize,
    /// The statement is a CREATE TABLE.
    creates_table: bool,
    /// Inside CREATE TABLE's brackets.
    defining: bool,
    /// CREATE TABLE's query has begun.
    query: bool,
    /// Where the definition, or ALTER TABLE's action, that it's in began.
    item: usize,
}

impl<'a> Walk<'a> {
    pub fn new(text: &'a str, words: &'a [&'a Token], dialect: Dialect) -> Self {
        let head = Head::of(text, words);
        let creates_table = is(text, words.first(), "CREATE") && is(text, head.object(words), "TABLE");
        let item = head.body;
        Self {
            text,
            words,
            dialect,
            head,
            at: 0,
            depth: 0,
            creates_table,
            defining: false,
            query: false,
            item,
        }
    }

    /// At the end of `words`.
    pub fn through(text: &'a str, words: &'a [&'a Token], dialect: Dialect) -> Self {
        let mut walk = Self::new(text, words, dialect);
        while walk.at < words.len() {
            walk.step();
        }
        walk
    }

    /// Whether the word `back` before this place is one of `words`: 1 is the last.
    pub fn is_before(&self, back: usize, words: &[&str]) -> bool {
        is_any(self.text, self.before(back), words)
    }

    pub fn before(&self, back: usize) -> Option<&'a &'a Token> {
        self.at.checked_sub(back).and_then(|i| self.words.get(i))
    }

    pub fn first_is(&self, words: &[&str]) -> bool {
        self.at > 0 && is_any(self.text, self.words.first(), words)
    }

    pub fn object_is(&self, words: &[&str]) -> bool {
        is_any(self.text, self.head.object(self.words), words)
    }

    /// Goes past the next word.
    pub fn step(&mut self) {
        let word = self.words.get(self.at);
        match text_of(self.text, word) {
            "(" => {
                if self.depth == 0 && self.at == self.head.body && self.creates_table {
                    self.defining = true;
                    self.item = self.at + 1;
                }
                self.depth += 1;
            }
            ")" => {
                self.depth = self.depth.saturating_sub(1);
                self.defining &= self.depth > 0;
            }
            "," if self.depth == usize::from(self.defining) => self.item = self.at + 1,
            _ if self.creates_table && self.depth == 0 && self.at >= self.head.body => {
                self.query |= is_any(self.text, word, &["AS", "SELECT", "VALUES"]);
            }
            _ => {}
        }
        self.at += 1;
    }

    /// What its place wants, in CREATE and ALTER. `None` where that's what any statement wants.
    pub fn wants(&self) -> Option<Wants> {
        let (creates, alters) = (self.first_is(&["CREATE"]), self.first_is(&["ALTER"]));
        if !creates && !alters && !self.first_is(&["DROP"]) {
            return None;
        }
        match self.head.object {
            Some(object) if self.at > object => {}
            Some(_) => return Some(Wants::Object),
            None => {
                let so_far = &self.words[1..self.at];
                let modifies = so_far.iter().all(|t| is_any(self.text, Some(t), &MODIFIERS));
                return modifies.then_some(Wants::Object);
            }
        }
        if self.at < self.head.body {
            // One that's replaced may be meant.
            let made = &self.words[..self.head.object.unwrap_or(0)];
            let replaces = made.iter().any(|t| is(self.text, Some(t), "REPLACE"));
            return (creates && !replaces).then_some(Wants::NewName);
        }
        if creates && self.is_before(1, &["RETURNS", "SETOF"]) && self.object_is(&["FUNCTION"]) {
            return Some(Wants::Type);
        }
        if !self.object_is(&["TABLE"]) {
            return None;
        }
        let item = self.words.get(self.item..self.at).unwrap_or_default();
        match () {
            () if alters && self.depth == 0 => self.action(item),
            () if creates && self.defining && self.depth == 1 => self.definition(item),
            () if creates && self.depth == 0 && !self.query => Some(Wants::Options),
            () => None,
        }
    }

    /// In a column's definition, or a constraint's, after `item`.
    fn definition(&self, item: &[&Token]) -> Option<Wants> {
        let Some(first) = item.first() else { return Some(Wants::Definition) };
        if starts_a_constraint(self.text, first, self.dialect) {
            return match item.len() {
                1 if is_any(self.text, item.first(), &["CONSTRAINT", "INDEX", "KEY"]) => Some(Wants::NewName),
                1 if is(self.text, item.first(), "LIKE") => Some(Wants::Table),
                2 if is(self.text, item.first(), "CONSTRAINT") => Some(Wants::Definition),
                _ => self.constraint(),
            };
        }
        if item.len() == 1 { Some(Wants::Type) } else { self.constraint() }
    }

    /// After a column's type. `None` where a value goes.
    fn constraint(&self) -> Option<Wants> {
        if self.is_before(1, &["REFERENCES"]) {
            return Some(Wants::Table);
        }
        let last = self.before(1);
        let value = self.is_before(1, &["DEFAULT", "USING"])
            || last.is_some_and(|t| t.kind == Kind::Punct) && !self.is_before(1, &[")", "]"]);
        (!value).then_some(Wants::Constraint)
    }

    /// In one of ALTER TABLE's actions, after `item`.
    fn action(&self, item: &[&Token]) -> Option<Wants> {
        let (mysql, modifies) = match self.dialect {
            Dialect::Mysql => (true, true),
            Dialect::Clickhouse => (false, true),
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb => (false, false),
        };
        let Some(first) = item.first() else { return Some(Wants::Action) };
        let mut rest = &item[1..];
        let column = is(self.text, rest.first(), "COLUMN");
        rest = &rest[usize::from(column)..];
        while is_any(self.text, rest.first(), &["IF", "NOT", "EXISTS"]) {
            rest = &rest[1..];
        }
        let n = rest.len();
        let ends_with = |words: &[&str]| is_any(self.text, rest.last(), words);
        match text_of(self.text, Some(first)).to_ascii_uppercase().as_str() {
            "ADD" if n == 0 => Some(if column { Wants::NewName } else { Wants::Definition }),
            "ADD" if column && n == 1 => Some(Wants::Type),
            "ADD" => self.definition(rest),
            "ALTER" | "DROP" if n == 0 => Some(Wants::Column),
            "ALTER" if ends_with(&["TYPE"]) && n > 1 => Some(Wants::Type),
            "ALTER" if n == 1 || ends_with(&["SET", "DATA", "DROP", "NOT"]) => Some(Wants::Change),
            "ALTER" => self.constraint(),
            "DROP" => Some(Wants::Constraint),
            "MODIFY" if modifies && n == 0 => Some(Wants::Column),
            "MODIFY" if modifies => self.definition(rest),
            "CHANGE" if mysql && n == 0 => Some(Wants::Column),
            "CHANGE" if mysql && n == 1 => Some(Wants::NewName),
            "CHANGE" if mysql => self.definition(&rest[1..]),
            "RENAME" if ends_with(&["TO"]) => Some(Wants::NewName),
            "RENAME" => Some(Wants::Column),
            _ => None,
        }
    }
}

/// The types offered where a column is defined, the usual ones first. Those with `()` want a
/// length or a list in it.
pub fn types(dialect: Dialect) -> &'static [&'static str] {
    match dialect {
        Dialect::Postgres => &[
            "text",
            "integer",
            "bigint",
            "boolean",
            "numeric",
            "timestamptz",
            "timestamp",
            "date",
            "varchar",
            "uuid",
            "jsonb",
            "json",
            "serial",
            "bigserial",
            "smallint",
            "smallserial",
            "double precision",
            "real",
            "decimal",
            "time",
            "timetz",
            "interval",
            "bytea",
            "char",
            "inet",
            "cidr",
            "macaddr",
            "money",
            "xml",
            "tsvector",
            "tsquery",
            "point",
            "line",
            "lseg",
            "box",
            "path",
            "polygon",
            "circle",
            "bit",
            "varbit",
            "int",
            "int2",
            "int4",
            "int8",
            "float4",
            "float8",
            "bool",
            "int4range",
            "int8range",
            "numrange",
            "tsrange",
            "tstzrange",
            "daterange",
            "oid",
            "regclass",
        ],
        Dialect::Mysql => &[
            "int",
            "varchar()",
            "bigint",
            "text",
            "decimal()",
            "datetime",
            "timestamp",
            "date",
            "boolean",
            "char()",
            "json",
            "tinyint",
            "smallint",
            "mediumint",
            "integer",
            "double",
            "float",
            "enum()",
            "set()",
            "time",
            "year",
            "longtext",
            "mediumtext",
            "tinytext",
            "blob",
            "longblob",
            "mediumblob",
            "tinyblob",
            "binary()",
            "varbinary()",
            "bit()",
            "numeric()",
            "serial",
            "point",
            "polygon",
            "geometry",
        ],
        Dialect::Sqlite => &[
            "integer", "text", "real", "blob", "numeric", "boolean", "date", "datetime", "varchar", "json",
            "int", "any",
        ],
        Dialect::Duckdb => &[
            "varchar",
            "integer",
            "bigint",
            "double",
            "boolean",
            "decimal",
            "date",
            "timestamp",
            "timestamptz",
            "time",
            "interval",
            "uuid",
            "json",
            "blob",
            "text",
            "smallint",
            "tinyint",
            "hugeint",
            "float",
            "real",
            "int",
            "uinteger",
            "ubigint",
            "usmallint",
            "utinyint",
            "uhugeint",
            "timestamp_s",
            "timestamp_ms",
            "timestamp_ns",
            "bit",
            "enum()",
            "struct()",
            "map()",
        ],
        // Written as they are: most of them are known by no other capitals.
        Dialect::Clickhouse => &[
            "String",
            "UInt64",
            "Int64",
            "UInt32",
            "Int32",
            "DateTime",
            "DateTime64()",
            "Date",
            "Bool",
            "Float64",
            "Decimal()",
            "LowCardinality()",
            "Nullable()",
            "Array()",
            "Map()",
            "UUID",
            "JSON",
            "Enum8()",
            "UInt8",
            "UInt16",
            "Int8",
            "Int16",
            "Float32",
            "Date32",
            "IPv4",
            "IPv6",
            "FixedString()",
            "Tuple()",
            "Nested()",
            "UInt128",
            "UInt256",
            "Int128",
            "Int256",
            "BFloat16",
            "Time",
            "Time64()",
            "Enum16()",
            "Variant()",
            "Dynamic",
            "AggregateFunction()",
            "SimpleAggregateFunction()",
            "Point",
            "Polygon",
        ],
    }
}

/// The types CAST takes, which on MySQL aren't a column's.
pub fn cast_types(dialect: Dialect) -> Vec<&'static str> {
    match dialect {
        Dialect::Mysql => vec![
            "char",
            "signed",
            "unsigned",
            "decimal()",
            "date",
            "datetime",
            "time",
            "json",
            "double",
            "float",
            "binary",
        ],
        // A serial is a column that numbers itself, and no type.
        Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => {
            types(dialect).iter().copied().filter(|name| !name.ends_with("serial")).collect()
        }
    }
}

/// Whether the place after `before` is a cast's type: `cast(x as |`, `x::|`.
pub fn casts(text: &str, before: &[&Token], dialect: Dialect) -> bool {
    let last = |back: usize| before.len().checked_sub(back).and_then(|i| before.get(i));
    if is(text, last(1), ":") && is(text, last(2), ":") {
        return match dialect {
            Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => true,
            Dialect::Mysql | Dialect::Sqlite => false,
        };
    }
    is(text, last(1), "AS")
        && innermost_open(text, before)
            .and_then(|open| open.checked_sub(1))
            .is_some_and(|i| is_any(text, before.get(i), &["CAST", "TRY_CAST"]))
}
