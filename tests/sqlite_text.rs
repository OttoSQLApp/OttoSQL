//! SQLite keeps text that isn't UTF-8, and text with zero characters in it; and a column of any
//! type, one of the primary key too, can have a number, text or bytes. A table with any of it
//! opens (until 2026-12-25 one such value stopped all of it), shows what's there, and reads and
//! changes the row it's asked to and no other.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use common::*;
use ottosql::db::browse::{self, CELL_CHARS, KeyPart, Row, RowKey, Shape, TableInfo, TableRef};
use ottosql::db::bytes::{Form, Holds, Value};
use ottosql::db::clause::RowsView;
use ottosql::db::dialect::Dialect;
use ottosql::db::{self, Session, check, write};
use ottosql::model::Driver;
use ottosql::workspace::ChangeSet;

const D: Dialect = Dialect::Sqlite;

async fn run(path: &Path, sql: String) {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || sqlite_run(&path, &sql)).await.unwrap();
}

async fn column(path: &Path, sql: &str) -> Vec<String> {
    let (path, sql) = (path.to_owned(), sql.to_owned());
    let all = tokio::task::spawn_blocking(move || sqlite_column(&path, &sql)).await.unwrap();
    all.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect()
}

async fn file(sql: String) -> (tempfile::TempDir, PathBuf, Session) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("text.sqlite3");
    std::fs::File::create(&path).unwrap();
    run(&path, sql).await;
    let (session, _) = db::open(&file_connection(Driver::Sqlite, "text", &path), None).await.unwrap();
    (dir, path, session)
}

struct Table {
    info: TableInfo,
    shape: Shape,
    rows: Vec<Row>,
}

impl Table {
    async fn read(session: &Session, name: &str) -> Table {
        let table = TableRef { schema: None, name: name.into(), is_view: name.starts_with("view") };
        let info = TableInfo {
            table,
            label: name.into(),
            estimated_rows: None,
            materialized: false,
            dictionary: false,
            partition_of: None,
        };
        let shape = browse::shape(session, &info.table, None).await.unwrap();
        let rows = browse::page(session, &info.table, &shape, 0, 1000, None).await;
        let rows = rows.unwrap_or_else(|f| panic!("{name} doesn't open: {f:?}"));
        Table { info, shape, rows }
    }

    fn at(&self, column: &str) -> usize {
        self.shape.columns.iter().position(|c| c.name == column).unwrap()
    }

    fn shown(&self, row: usize, column: &str) -> Option<&str> {
        self.rows[row][self.at(column)].as_deref()
    }

    fn form(&self, row: usize, column: &str) -> Form {
        self.shape.form(D, &self.rows[row], self.at(column))
    }

    fn value(&self, row: usize, column: &str) -> Option<Value> {
        self.shown(row, column).map(|text| Value { text: text.into(), form: self.form(row, column) })
    }

    fn key(&self, row: usize) -> RowKey {
        self.shape.row_key(D, &self.rows[row]).unwrap()
    }

    async fn whole(&self, session: &Session, row: usize, column: &str, limit: usize) -> (u64, Option<Value>) {
        let (key, at) = (self.key(row), self.at(column));
        browse::full_value(session, &self.info.table, &self.shape, &key, at, limit)
            .await
            .unwrap_or_else(|f| panic!("{key:?}: {f:?}"))
    }

    fn change(&self, changes: &mut ChangeSet, row: usize, column: &str, value: Option<Value>) {
        let (at, before) = (self.at(column), self.value(row, column));
        changes.stage(&self.info, &self.shape, self.key(row), at, before, value);
    }
}

async fn commit(session: &Session, changes: &ChangeSet) {
    let statements: Vec<_> = changes.statements(D).into_iter().flat_map(|t| t.statements).collect();
    write::apply(session, &statements).await.unwrap_or_else(|f| panic!("{f:?}"));
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// Texts by their bytes, around every length at which one is cut.
fn texts() -> Vec<Vec<u8>> {
    let mut all: Vec<Vec<u8>> = [
        &b""[..],
        b"a",
        "José".as_bytes(),
        b"Jos\xE9",
        b"\xE9",
        b"\xFF\x80",
        b"a\0b",
        b"a\0",
        b"\0",
        b"\0\0b",
        b"a\0\xFF",
        // What UTF-8 doesn't allow, if it looks like it: half of a pair, and a long way to
        // write zero.
        b"\xED\xA0\x80",
        b"\xC0\x80",
        // A character without its end.
        b"ab\xF0\x9F\x98",
        "\u{FEFF}bom".as_bytes(),
        "it's \\ \"quoted\"\r\n\t".as_bytes(),
        b"X'AB'",
        b"0xAB",
    ]
    .map(<[u8]>::to_vec)
    .into();
    // Characters of one byte to four, as many as a cell shows, one more and one fewer.
    for c in ["a", "é", "日", "😀"] {
        for n in [CELL_CHARS - 1, CELL_CHARS, CELL_CHARS + 1, CELL_CHARS + 2, 3 * CELL_CHARS] {
            all.push(c.repeat(n).into_bytes());
            all.push(format!("a{}", c.repeat(n)).into_bytes());
        }
    }
    // One that's zero, or no character at all, at the start, among what shows and after it.
    for c in ["a", "é", "😀"] {
        for at in [0, 10, 499, 500, 999, 1000, 1001, 1002, 3000, 5999] {
            for odd in [0, 0xFF] {
                let mut text = c.repeat(at).into_bytes();
                text.push(odd);
                text.extend(c.repeat(6000 - at).as_bytes());
                all.push(text);
            }
        }
    }
    all.push(vec![0x80; 9000]);
    all
}

/// What a cell shows of text, `n` characters at most: as text, as far as it is that; or as
/// the bytes it is.
fn expected(bytes: &[u8], n: usize) -> (String, Form) {
    let good = match std::str::from_utf8(bytes) {
        Ok(all) => return (all.chars().take(n).collect(), Form::Text),
        Err(e) => std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap(),
    };
    if good.chars().count() >= n {
        return (good.chars().take(n).collect(), Form::Text);
    }
    (format!("X'{}'", hex(bytes)).chars().take(n).collect(), Form::Garbled)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_table_with_any_text_opens_and_each_reads_whole() {
    let texts = texts();
    let rows: String = texts
        .iter()
        .enumerate()
        .map(|(i, t)| format!("INSERT INTO a VALUES ({i}, CAST(X'{}' AS TEXT));", hex(t)))
        .collect();
    let (_dir, _path, session) = file(format!(
        "CREATE TABLE a (id INTEGER PRIMARY KEY, t TEXT);
         CREATE VIEW view_of_a AS SELECT id, t FROM a;
         BEGIN; {rows} COMMIT;"
    ))
    .await;
    let table = Table::read(&session, "a").await;
    assert_eq!(table.rows.len(), texts.len());
    let reader = session.read_only();
    let view = RowsView { filter: "id >= 0".into(), order: "id".into() };
    let filtered = browse::filtered_page(&reader, &table.info.table, &table.shape, &view, 0, 1000, None);
    assert_eq!(filtered.await.unwrap(), table.rows, "narrowed, the same");
    reader.close().await;
    let seen = Table::read(&session, "view_of_a").await;

    for (i, text) in texts.iter().enumerate() {
        let said = format!("{}… ({} bytes)", hex(&text[..text.len().min(20)]), text.len());
        let (shown, form) = expected(text, CELL_CHARS + 1);
        assert_eq!((table.shown(i, "t"), table.form(i, "t")), (Some(shown.as_str()), form), "{said}");
        assert_eq!((seen.shown(i, "t"), seen.form(i, "t")), (Some(shown.as_str()), form), "a view: {said}");
        for limit in [7, 1001, 5000, 1_000_000] {
            let (length, value) = table.whole(&session, i, "t", limit).await;
            let (text_is, form) = expected(text, limit);
            assert_eq!(value, Some(Value { text: text_is, form }), "{limit}: {said}");
            let long = match std::str::from_utf8(text) {
                Ok(text) => text.chars().count(),
                Err(_) if form == Form::Garbled => 3 + 2 * text.len(),
                // Text as far as it was read, and there's more.
                Err(_) => {
                    assert!(length > limit as u64, "{limit}: {said}: {length}");
                    continue;
                }
            };
            // A zero character ends SQLite's own count, so past what's read there's only that
            // there is more.
            if text.contains(&0) && long > limit {
                assert!(length > limit as u64, "{limit}: {said}: {length}");
            } else {
                assert_eq!(length, long as u64, "{limit}: {said}");
            }
        }
    }
}

/// A file can keep its text as UTF-16, which is read as text and never as its bytes.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_in_utf_16_reads_the_same() {
    let texts: Vec<Vec<u8>> = texts().into_iter().filter(|t| std::str::from_utf8(t).is_ok()).collect();
    for encoding in ["UTF-16le", "UTF-16be"] {
        // Put together from code points, as bytes would be read as UTF-16.
        let rows: String = texts
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let points: Vec<String> = String::from_utf8(t.clone())
                    .unwrap()
                    .chars()
                    .collect::<Vec<_>>()
                    .chunks(100)
                    .map(|some| {
                        let some: Vec<String> = some.iter().map(|c| u32::from(*c).to_string()).collect();
                        format!("char({})", some.join(","))
                    })
                    .collect();
                let text = if points.is_empty() { "''".into() } else { points.join(" || ") };
                format!("INSERT INTO a VALUES ({i}, {text}); INSERT OR IGNORE INTO k VALUES ({text}, {i});")
            })
            .collect();
        let (_dir, path, session) = file(format!(
            "PRAGMA encoding = '{encoding}';
             CREATE TABLE a (id INTEGER PRIMARY KEY, t TEXT);
             CREATE TABLE k (t TEXT PRIMARY KEY, n INTEGER) WITHOUT ROWID;
             BEGIN; {rows} COMMIT;"
        ))
        .await;
        assert_eq!(column(&path, "PRAGMA encoding").await, [encoding]);
        let table = Table::read(&session, "a").await;
        for (i, text) in texts.iter().enumerate() {
            let text = std::str::from_utf8(text).unwrap();
            let said =
                format!("{encoding}: {:?} ({} bytes)", text.chars().take(9).collect::<String>(), text.len());
            let shown: String = text.chars().take(CELL_CHARS + 1).collect();
            assert_eq!(
                (table.shown(i, "t"), table.form(i, "t")),
                (Some(shown.as_str()), Form::Text),
                "{said}"
            );
            let (length, value) = table.whole(&session, i, "t", 1_000_000).await;
            assert_eq!(value.as_deref(), Some(text), "{said}");
            assert_eq!(length, text.chars().count() as u64, "{said}");
        }
        let keyed = Table::read(&session, "k").await;
        assert!(keyed.rows.len() > texts.len() / 2);
        for row in 0..keyed.rows.len() {
            let (_, value) = keyed.whole(&session, row, "n", 100).await;
            assert_eq!(value.as_deref(), keyed.shown(row, "n"), "{encoding}: {:?}", keyed.key(row));
        }
    }
}

/// Keys that read alike and aren't, and ones that aren't text at all.
const KEYS: [&str; 52] = [
    "1",
    "'1'",
    "x'31'",
    "1.5",
    "'1.5'",
    "0.1 + 0.2",
    "0.3",
    "'0.3'",
    "0.30000000000000010",
    "-5",
    "'-5'",
    "0",
    "'0'",
    "''",
    "x''",
    "x'00'",
    "char(0)",
    "'a'",
    "'a' || char(0)",
    "'a' || char(0) || 'b'",
    "x'610062'",
    "'ab'",
    "x'6162'",
    "'X''6162'''",
    "'0x6162'",
    "'AB'",
    "' ab'",
    "'ab '",
    "'it''s'",
    "x'69742773'",
    "CAST(x'E9' AS TEXT)",
    "x'E9'",
    "CAST(x'E9E9' AS TEXT)",
    "CAST(x'61FF' AS TEXT)",
    "x'61FF'",
    "'CAST(X''E9'' AS TEXT)'",
    "x'00112233445566778899AABBCCDDEEFF'",
    "9223372036854775807",
    "9223372036854775806",
    "'9223372036854775807'",
    "-9223372036854775807 - 1",
    "9007199254740993",
    "9007199254740992.0",
    "12345678901234567.0",
    "1e30",
    "9e999",
    "-9e999",
    "'Inf'",
    "'José'",
    "x'4A6F73C3A9'",
    "'NULL'",
    "'x'' OR 1=1 --'",
];

const TYPES: [&str; 8] = ["", "BLOB", "TEXT", "REAL", "NUMERIC", "INT", "VARCHAR(3)", "DATETIME"];

/// A table per type of key, with a rowid and without.
fn keyed() -> (String, Vec<String>) {
    let mut sql = String::from("BEGIN;");
    let mut names = Vec::new();
    for (i, type_name) in TYPES.iter().enumerate() {
        for options in ["", " WITHOUT ROWID"] {
            let name = format!("k{i}{}", if options.is_empty() { "" } else { "w" });
            sql.push_str(&format!("CREATE TABLE {name} (id {type_name} PRIMARY KEY, t TEXT){options};"));
            for (n, key) in KEYS.iter().enumerate() {
                // Some are the same in a column of that type.
                sql.push_str(&format!("INSERT OR IGNORE INTO {name} VALUES ({key}, 'row {n}');"));
            }
            names.push(name);
        }
    }
    (sql + "COMMIT;", names)
}

/// Each row's key in SQLite's own words, and what's beside it.
async fn told(path: &Path, table: &str) -> BTreeSet<String> {
    let sql = format!(
        "SELECT typeof(id) || ' ' || CASE typeof(id) WHEN 'real' THEN printf('%!.17g', id) ELSE hex(id) END \
         || ' ' || t FROM {table}"
    );
    column(path, &sql).await.into_iter().collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_is_found_by_its_key_and_no_other_is() {
    let (sql, names) = keyed();
    let (_dir, path, session) = file(sql).await;
    for name in &names {
        let table = Table::read(&session, name).await;
        assert!(table.shape.read_only.is_none(), "{name}: {:?}", table.shape.read_only);
        let count = table.rows.len();
        assert!(count > 30, "{name}: {count}");
        let keys: BTreeSet<RowKey> = (0..count).map(|row| table.key(row)).collect();
        assert_eq!(keys.len(), count, "{name}: each its own");

        // Read by it.
        for row in 0..count {
            let (_, value) = table.whole(&session, row, "t", 100).await;
            assert_eq!(value.as_deref(), table.shown(row, "t"), "{name}: {:?}", table.key(row));
        }

        // Changed by it: all of them, each to what says which it was.
        let before = told(&path, name).await;
        let mut changes = ChangeSet::default();
        for row in 0..count {
            let to = format!("{} changed", table.shown(row, "t").unwrap());
            table.change(&mut changes, row, "t", Some(to.into()));
        }
        commit(&session, &changes).await;
        let wanted: BTreeSet<String> = before.iter().map(|row| format!("{row} changed")).collect();
        assert_eq!(told(&path, name).await, wanted, "{name}");

        // And deleted by it, one at a time.
        let table = Table::read(&session, name).await;
        let mut left = wanted;
        for row in 0..count {
            let mut changes = ChangeSet::default();
            changes.delete_row(&table.info, &table.shape, table.key(row), Vec::new());
            commit(&session, &changes).await;
            let gone = format!(" {}", table.shown(row, "t").unwrap());
            left.retain(|row| !row.ends_with(&gone));
            assert_eq!(told(&path, name).await, left, "{name}: {:?}", table.key(row));
        }
        assert!(left.is_empty());
    }
}

/// A key itself can be changed, from anything to anything, and one of several columns finds
/// its row by all of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_is_changed_and_one_over_several_columns_finds_its_row() {
    let (_dir, path, session) = file(
        "CREATE TABLE files (id BLOB PRIMARY KEY, t TEXT);
         INSERT INTO files VALUES (x'FF00', 'one'), ('FF00', 'two'), (CAST(x'E9' AS TEXT), 'three');
         CREATE TABLE parts (file BLOB, part, t TEXT, PRIMARY KEY (part, file)) WITHOUT ROWID;
         INSERT INTO parts VALUES (x'FF', 1, 'a'), (x'FF', '1', 'b'), ('FF', 1, 'c'), (x'4646', 1.5, 'd'),
             (CAST(x'FF' AS TEXT), x'31', 'e');"
            .into(),
    )
    .await;
    let files = Table::read(&session, "files").await;
    let mut changes = ChangeSet::default();
    for row in 0..3 {
        let at = files.at("id");
        let holds = Holds::from(files.value(row, "id").as_ref());
        let to = match files.shown(row, "t").unwrap() {
            "one" => "0x00FF",
            "two" => "deux",
            _ => "trois",
        };
        let to = D.typed(&files.shape.columns[at], holds, to).unwrap();
        files.change(&mut changes, row, "id", Some(to));
    }
    commit(&session, &changes).await;
    let all = column(&path, "SELECT t || ' ' || typeof(id) || ' ' || hex(id) FROM files ORDER BY t").await;
    assert_eq!(all, ["one blob 00FF", "three text 74726F6973", "two text 64657578"]);

    let parts = Table::read(&session, "parts").await;
    assert_eq!(parts.rows.len(), 5);
    let mut changes = ChangeSet::default();
    for row in 0..5 {
        let (_, value) = parts.whole(&session, row, "t", 100).await;
        assert_eq!(value.as_deref(), parts.shown(row, "t"));
        let to = format!("{} {}", value.as_deref().unwrap(), parts.key(row)[1].shown());
        parts.change(&mut changes, row, "t", Some(to.into()));
    }
    commit(&session, &changes).await;
    let all = column(&path, "SELECT t || ' ' || typeof(file) FROM parts ORDER BY t").await;
    assert_eq!(all, ["a X'FF' blob", "b X'FF' blob", "c FF text", "d X'4646' blob", "e X'FF' text"]);
}

/// SQLite lets a key be NULL, in any number of rows: none can be told from another, so none
/// is read or changed for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_s_null_finds_nothing() {
    let (_dir, path, session) = file(
        "CREATE TABLE a (id TEXT PRIMARY KEY, t TEXT); INSERT INTO a VALUES (NULL, 'x'), ('', 'z');".into(),
    )
    .await;
    let table = Table::read(&session, "a").await;
    let null = (0..2).find(|row| table.shown(*row, "id").is_none()).unwrap();
    assert_eq!(table.key(null), [KeyPart::Null]);
    let gone = browse::full_value(&session, &table.info.table, &table.shape, &table.key(null), 1, 100).await;
    assert_eq!(gone.unwrap_err().message, "The row is gone; reload the table.");
    let mut changes = ChangeSet::default();
    table.change(&mut changes, null, "t", Some("changed".into()));
    let statements: Vec<_> = changes.statements(D).into_iter().flat_map(|t| t.statements).collect();
    let failed = write::apply(&session, &statements).await.unwrap_err();
    assert!(failed.message.ends_with("matched 0 rows, not 1"), "{failed:?}");
    assert_eq!(column(&path, "SELECT t FROM a ORDER BY t").await, ["x", "z"]);
}

/// Text that isn't UTF-8 is put right as text or as its bytes, and stays text; or is copied
/// as it is. What the preview says is what's done.
#[tokio::test(flavor = "multi_thread")]
async fn text_that_isn_t_utf_8_is_saved_as_text() {
    let (_dir, path, session) = file(
        "CREATE TABLE a (id INTEGER PRIMARY KEY, t TEXT, b BLOB, n);
         WITH RECURSIVE i(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM i WHERE n < 6)
         INSERT INTO a SELECT n, CAST(x'4A6F73E9' AS TEXT), CAST(x'4A6F73E9' AS TEXT), CAST(x'4A6F73E9' AS TEXT) FROM i;"
            .into(),
    )
    .await;
    let table = Table::read(&session, "a").await;
    let mut changes = ChangeSet::default();
    let typed = ["José", "0x4A6F73C3A9", "0xE9", "X'4A6F73E9'", "", "hello"];
    for column in ["t", "b", "n"] {
        for (row, typed) in typed.iter().enumerate() {
            let before = table.value(row, column);
            assert_eq!(before, Some(Value { text: "X'4A6F73E9'".into(), form: Form::Garbled }));
            let of = &table.shape.columns[table.at(column)];
            let to = D.typed(of, Holds::from(before.as_ref()), typed).unwrap();
            table.change(&mut changes, row, column, Some(to));
        }
    }
    let statements: Vec<_> = changes.statements(D).into_iter().flat_map(|t| t.statements).collect();
    assert_eq!(statements.len(), 5, "what it was already is no change");
    assert_eq!(
        statements[2].preview,
        r#"UPDATE "a" SET "t" = CAST(X'E9' AS TEXT), "b" = CAST(X'E9' AS TEXT), "n" = CAST(X'E9' AS TEXT) WHERE "id" = 3;"#
    );
    commit(&session, &changes).await;
    for name in ["t", "b", "n"] {
        assert_eq!(
            column(&path, &format!("SELECT typeof({name}) || ' ' || hex({name}) FROM a ORDER BY id")).await,
            ["text 4A6F73C3A9", "text 4A6F73C3A9", "text E9", "text 4A6F73E9", "text ", "text 68656C6C6F"],
            "{name}"
        );
    }
    // A change to one of the others leaves it as it is.
    let table = Table::read(&session, "a").await;
    let mut changes = ChangeSet::default();
    table.change(&mut changes, 3, "n", Some("beside it".into()));
    commit(&session, &changes).await;
    assert_eq!(column(&path, "SELECT hex(t) FROM a WHERE n = 'beside it'").await, ["4A6F73E9"]);
}

/// Rows pointing at one about to be deleted are counted by its key as it is.
#[tokio::test(flavor = "multi_thread")]
async fn what_points_at_a_row_is_counted_by_its_key_as_it_is() {
    let keys = [
        "x'FF00'",
        "x'6162'",
        "'ab'",
        "1",
        "'1'",
        "CAST(x'E9' AS TEXT)",
        "0.1 + 0.2",
        "0.3",
        "'a' || char(0)",
    ];
    let rows: String = keys
        .iter()
        .enumerate()
        .map(|(i, key)| {
            let child = format!("INSERT INTO child VALUES ({key}, {key});").repeat(i + 1);
            format!("INSERT INTO parent VALUES ({key}, {key}, {}); {child}", i + 1)
        })
        .collect();
    let (_dir, _path, session) = file(format!(
        "CREATE TABLE parent (id PRIMARY KEY, other UNIQUE, n INTEGER) WITHOUT ROWID;
         CREATE TABLE child (parent REFERENCES parent(id), other REFERENCES parent(other));
         {rows}"
    ))
    .await;
    let parent = Table::read(&session, "parent").await;
    let child = TableRef { schema: None, name: "child".into(), is_view: false };
    for row in 0..keys.len() {
        let n: u64 = parent.shown(row, "n").unwrap().parse().unwrap();
        let of = |column: &str| parent.shape.points_with(D, &parent.rows[row], parent.at(column));
        let id = of("id").unwrap();
        let counted = check::referencing(&session, &child, &["parent".into()], &[id]).await.unwrap();
        assert_eq!(counted, n, "{}", keys[n as usize - 1]);
        // A column that isn't the key's is as the page shows it, so a number of 15 digits.
        if keys[n as usize - 1] != "0.1 + 0.2" && keys[n as usize - 1] != "0.3" {
            let other = of("other").unwrap();
            let counted = check::referencing(&session, &child, &["other".into()], &[other]).await.unwrap();
            assert_eq!(counted, n, "{}", keys[n as usize - 1]);
        }
    }
}
