use std::collections::BTreeSet;

use super::*;
use crate::db::alter::{self, NewCheck, NewTable};
use crate::db::can::Can;
use crate::db::structure::{Dependent, IndexKind as Kept, Storage};

const COLUMNS: [(&str, &str, Option<&str>); 9] = [
    ("user_id", "UInt64", None),
    ("event_date", "Date", None),
    ("action", "LowCardinality(String)", None),
    ("country", "String", None),
    ("price", "Decimal(9, 2)", None),
    ("email", "Nullable(String)", None),
    ("status", "String", Some("'new'")),
    ("seen_at", "DateTime", None),
    ("note", "String", None),
];

fn table() -> TableRef {
    TableRef { schema: Some("web".into()), name: "events".into(), is_view: false }
}

/// A table sorted by who and when, and split by month, with an index and a check.
fn events() -> Structure {
    let columns = COLUMNS.map(|(name, type_name, default)| ColumnDef {
        name: name.into(),
        type_name: type_name.into(),
        nullable: nullable(type_name),
        primary_key: false,
        default: default.map(str::to_owned),
        automatic: None,
        comment: (name == "note").then(|| "free text".to_owned()),
    });
    let ddl = "CREATE TABLE web.events\n(\n    `user_id` UInt64,\n    `event_date` Date,\n    \
         `action` LowCardinality(String),\n    `country` String,\n    `price` Decimal(9, 2),\n    \
         `email` Nullable(String),\n    `status` String DEFAULT 'new',\n    `seen_at` DateTime,\n    \
         `note` String COMMENT 'free text' CODEC(ZSTD(3)),\n    INDEX by_action action TYPE set(100) GRANULARITY 1,\n    \
         CONSTRAINT priced CHECK price >= 0,\n    PROJECTION by_country\n    (\n        SELECT\n            count(),\n            \
         country\n        GROUP BY country\n    )\n)\nENGINE = MergeTree\nPARTITION BY toYYYYMM(event_date)\n\
         ORDER BY (user_id, event_date)\nSETTINGS index_granularity = 8192;";
    let mut lines: Vec<Vec<Item>> = vec![Vec::new(); ddl.split('\n').count()];
    for (i, line) in lines[2..11].iter_mut().enumerate() {
        line.push(Item::Column(i));
    }
    lines[11].push(Item::Index(0));
    lines[12].push(Item::Check(0));
    Structure {
        columns: columns.to_vec(),
        indexes: vec![Index {
            name: "by_action".into(),
            columns: "action".into(),
            covers: vec!["action".into()],
            unique: false,
            kind: Kept::Index,
            method: Some("set(100)".into()),
            definition: None,
            condition: None,
        }],
        checks: vec![Check {
            name: Some("priced".into()),
            expression: "price >= 0".into(),
            column: None,
            in_column: false,
        }],
        ddl: ddl.into(),
        lines,
        server: "ClickHouse",
        storage: Some(Storage {
            engine: "MergeTree".into(),
            held: vec![
                (0, Hold::Sorted),
                (1, Hold::Sorted),
                (1, Hold::Split),
                (3, Hold::Projection("by_country".into())),
            ],
            ..Storage::default()
        }),
        ..Structure::default()
    }
}

fn view(query: &str, materialized: bool) -> Dependent {
    let names: Vec<String> = COLUMNS.iter().map(|(c, ..)| (*c).to_owned()).collect();
    let (uses, _) = reads(query, "web", "events", &names);
    let name = if materialized { "per_hour" } else { "lately" };
    Dependent {
        name: name.into(),
        label: name.into(),
        uses,
        definition: query.into(),
        materialized,
        into: None,
    }
}

fn added(a: &mut Alter, name: &str, type_name: &str, default: Option<&str>) -> u64 {
    let id = a.next_id();
    a.added.push(NewColumn {
        id,
        name: name.into(),
        type_name: type_name.into(),
        nullable: nullable(type_name),
        default: default.map(str::to_owned),
        comment: None,
    });
    id
}

fn index(
    a: &mut Alter,
    name: &str,
    columns: Vec<ColumnRef>,
    method: Option<&str>,
    replaces: Option<&str>,
) -> u64 {
    let id = a.next_id();
    a.new_indexes.push(NewIndex {
        id,
        name: name.into(),
        columns,
        descending: BTreeSet::new(),
        unique: false,
        method: method.map(str::to_owned),
        condition: None,
        replaces: replaces.map(str::to_owned),
        key: false,
        drops_first: Vec::new(),
    });
    id
}

fn check(a: &mut Alter, name: &str, expression: &str) -> u64 {
    let id = a.next_id();
    a.new_checks.push(NewCheck { id, name: name.into(), expression: expression.into(), replaces: None });
    id
}

fn own(name: &str) -> ColumnRef {
    ColumnRef::Existing(name.into())
}

/// The statements, each a line, without the table's name.
fn run(a: &Alter, s: &Structure) -> Vec<String> {
    let plan = alter::plan(a, Dialect::Clickhouse, Can::of(Dialect::Clickhouse), &table(), s).unwrap();
    let mut out = Vec::new();
    for step in &plan.steps {
        // What's shown is what's run.
        assert_eq!(step.preview, format!("{};", step.run.concat()));
        let sql = step.run.concat();
        let sql = sql.strip_prefix("ALTER TABLE `web`.`events`").unwrap_or_else(|| panic!("{sql}"));
        out.push(sql.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    out
}

fn words(a: &Alter, s: &Structure) -> Vec<String> {
    let steps = plan(a, &table(), s).unwrap().steps;
    let makes = steps.into_iter().flat_map(|step| step.several.unwrap().makes);
    let text = |m: &Made| m.words.iter().map(|(w, _)| w.as_str()).collect::<String>();
    makes.map(|m| format!("{} {}", m.badge.label(), text(&m))).collect()
}

fn said_of(a: &Alter, s: &Structure) -> Vec<(bool, String)> {
    let can = Can::of(Dialect::Clickhouse);
    let mut all = alter::troubles(a, Dialect::Clickhouse, can, s, true);
    all.extend(troubles(a, &table(), "events", s));
    all.into_iter().map(|t| (t.block, t.text)).collect()
}

#[test]
fn null_is_part_of_a_type() {
    for (t, with) in [
        ("String", "Nullable(String)"),
        ("Decimal(9, 2)", "Nullable(Decimal(9, 2))"),
        ("LowCardinality(String)", "LowCardinality(Nullable(String))"),
        ("Enum8('a' = 1)", "Nullable(Enum8('a' = 1))"),
    ] {
        assert!(!nullable(t) && nullable(with));
        assert_eq!(with_null(t, true).as_deref(), Some(with));
        assert_eq!(with_null(with, false).as_deref(), Some(t));
        assert_eq!(with_null(with, true).as_deref(), Some(with));
        assert_eq!(with_null(t, false).as_deref(), Some(t));
    }
    // These always take one.
    assert_eq!(with_null("Dynamic", false), None);
    assert_eq!(with_null("Variant(String, UInt8)", false), None);
}

#[test]
fn a_statement_makes_all_of_a_tables_changes() {
    let (s, mut a) = (events(), Alter::default());
    added(&mut a, "device", "LowCardinality(String)", Some("'web'"));
    a.retyped.insert("status".into(), "LowCardinality(String)".into());
    a.comments.insert("user_id".into(), Some("it's from \\ there".into()));
    index(&mut a, "", vec![own("seen_at")], None, None);
    assert_eq!(
        run(&a, &s),
        ["ADD COLUMN `device` LowCardinality(String) DEFAULT 'web', \
          MODIFY COLUMN `status` LowCardinality(String), \
          COMMENT COLUMN `user_id` 'it''s from \\\\ there', \
          ADD INDEX `events_seen_at_idx` `seen_at` TYPE minmax, \
          MATERIALIZE COLUMN `device`, \
          MATERIALIZE INDEX `events_seen_at_idx`"]
    );
    assert_eq!(
        words(&a, &s),
        [
            "ADD column device, LowCardinality(String), 'web' in the rows there are",
            "TYPE status: String → LowCardinality(String)",
            "COMMENT user_id: it's from \\ there",
            "ADD index events_seen_at_idx on seen_at, minmax",
        ]
    );
    let steps = plan(&a, &table(), &s).unwrap().steps;
    let works = &steps[0].several.as_ref().unwrap().works;
    assert_eq!(
        works.iter().map(|w| (w.on, w.name.as_str())).collect::<Vec<_>>(),
        [(On::Fill, "device"), (On::Type, "status"), (On::Index, "events_seen_at_idx"),]
    );
    assert_eq!(works[1].back, ["ALTER TABLE `web`.`events` MODIFY COLUMN `status` String DEFAULT 'new'"]);
    assert_eq!(works[1].then, "status is String again");
    assert_eq!(works[2].back, ["ALTER TABLE `web`.`events` DROP INDEX `events_seen_at_idx`"]);
    // One line for one change, and each part on its own for more.
    assert!(steps[0].run[0].starts_with("ALTER TABLE `web`.`events`\n  ADD COLUMN"));
    let mut one = Alter::default();
    one.comments.insert("note".into(), None);
    assert_eq!(
        plan(&one, &table(), &s).unwrap().steps[0].preview,
        "ALTER TABLE `web`.`events` COMMENT COLUMN `note` '';"
    );
}

/// Stopped part-way, a rename reads as nothing in the rows it hadn't reached.
#[test]
fn a_rename_or_a_delete_goes_first_on_its_own_where_theres_work_that_can_be_stopped() {
    let (s, mut a) = (events(), Alter::default());
    a.renamed.insert("country".into(), "land".into());
    a.dropped.insert("note".into());
    a.comments.insert("country".into(), Some("where".into()));
    check(&mut a, "", "land != ''");
    assert_eq!(
        run(&a, &s),
        ["DROP COLUMN `note`, RENAME COLUMN `country` TO `land`, COMMENT COLUMN `land` 'where', \
          ADD CONSTRAINT `events_land_check` CHECK land != ''"],
        "nothing takes long: one will do"
    );
    a.retyped.insert("price".into(), "Float64".into());
    a.retyped.insert("country".into(), "LowCardinality(String)".into());
    index(&mut a, "i", vec![own("country")], Some("set(100)"), None);
    assert_eq!(
        run(&a, &s),
        [
            "DROP COLUMN `note`, RENAME COLUMN `country` TO `land`, COMMENT COLUMN `land` 'where'",
            "MODIFY COLUMN `land` LowCardinality(String), MODIFY COLUMN `price` Float64, \
             ADD INDEX `i` `land` TYPE set(100), ADD CONSTRAINT `events_land_check` CHECK land != '', \
             MATERIALIZE INDEX `i`",
        ]
    );
    for (n, step) in plan(&a, &table(), &s).unwrap().steps.iter().enumerate() {
        assert_eq!(step.several.as_ref().unwrap().goes_through_rows(), n == 1);
    }
}

/// 26.3 leaves out the second of two changes to a column, and says nothing.
#[test]
fn a_column_is_changed_once_in_a_statement() {
    let (s, mut a) = (events(), Alter::default());
    a.defaults.insert("status".into(), None);
    a.retyped.insert("status".into(), "UInt32".into());
    assert_eq!(run(&a, &s), ["MODIFY COLUMN `status` REMOVE DEFAULT", "MODIFY COLUMN `status` UInt32"]);
    a.renamed.insert("status".into(), "state".into());
    assert_eq!(
        run(&a, &s),
        [
            "RENAME COLUMN `status` TO `state`",
            "MODIFY COLUMN `state` REMOVE DEFAULT",
            "MODIFY COLUMN `state` UInt32"
        ]
    );
    // A new default goes with the new type, which the old one might not fit.
    let mut a = Alter::default();
    a.defaults.insert("status".into(), Some("5".into()));
    a.retyped.insert("status".into(), "UInt32".into());
    a.move_column(&s, &own("status"), 0);
    assert_eq!(run(&a, &s), ["MODIFY COLUMN `status` UInt32 DEFAULT 5 FIRST"]);
    let steps = plan(&a, &table(), &s).unwrap().steps;
    let work = &steps[0].several.as_ref().unwrap().works[0];
    assert_eq!(work.changes, [Change::Retyped("status".into()), Change::Default("status".into())]);
    // In a table where nothing else is known of, a default alone needs no type.
    let mut a = Alter::default();
    a.defaults.insert("country".into(), Some("'KE'".into()));
    assert_eq!(run(&a, &s), ["MODIFY COLUMN `country` DEFAULT 'KE'"]);
}

#[test]
fn null_goes_out_with_a_default_for_the_time_being() {
    let (s, mut a) = (events(), Alter::default());
    a.nullable.insert("email".into(), false);
    assert_eq!(
        run(&a, &s),
        ["MODIFY COLUMN `email` String DEFAULT ''", "MODIFY COLUMN `email` REMOVE DEFAULT"]
    );
    assert_eq!(
        words(&a, &s),
        ["NULL email: takes no NULL", "DEFAULT email: no default, as ClickHouse needs one to change it"]
    );
    let steps = plan(&a, &table(), &s).unwrap().steps;
    assert_eq!(
        steps[0].several.as_ref().unwrap().works[0].back,
        [
            "ALTER TABLE `web`.`events` MODIFY COLUMN `email` Nullable(String)",
            "ALTER TABLE `web`.`events` MODIFY COLUMN `email` REMOVE DEFAULT"
        ]
    );
    // Stopped between the two, what's left to do is to take it off.
    a.landed(&steps[..1], &[], &s);
    assert_eq!(a.defaults, BTreeMap::from([("email".to_owned(), None)]));
    assert!(a.nullable.is_empty());
    // Put back, it's as it was.
    let mut a = Alter::default();
    a.nullable.insert("email".into(), false);
    a.landed(&steps[..1], &[Change::Nullable("email".into())], &s);
    assert!(a.defaults.is_empty() && a.nullable.contains_key("email"));
    // And with both there's nothing left.
    a.landed(&steps, &[], &s);
    assert!(a.is_empty(), "{a:?}");
    // One of its own will do, there or new.
    let mut a = Alter::default();
    a.nullable.insert("email".into(), false);
    a.defaults.insert("email".into(), Some("'none'".into()));
    assert_eq!(run(&a, &s), ["MODIFY COLUMN `email` String DEFAULT 'none'"]);
    let mut a = Alter::default();
    a.nullable.insert("status".into(), true);
    assert_eq!(run(&a, &s), ["MODIFY COLUMN `status` Nullable(String)"]);
}

#[test]
fn columns_are_moved_from_the_left_each_after_the_one_its_to_follow() {
    let (s, mut a) = (events(), Alter::default());
    let first = added(&mut a, "first", "UInt8", None);
    added(&mut a, "last", "UInt8", None);
    a.move_column(&s, &ColumnRef::Added(first), 0);
    a.move_column(&s, &own("note"), 1);
    a.move_column(&s, &own("user_id"), 9);
    assert_eq!(
        run(&a, &s),
        [
            "ADD COLUMN `last` UInt8, ADD COLUMN `first` UInt8 FIRST, MODIFY COLUMN `note` String AFTER `first`, \
          MODIFY COLUMN `user_id` UInt64 AFTER `seen_at`"
        ]
    );
    // One that goes after a new one that's in the second statement waits for it.
    let mut a = Alter::default();
    let new = added(&mut a, "new", "UInt8", Some("1"));
    a.dropped.insert("price".into());
    a.move_column(&s, &ColumnRef::Added(new), 0);
    a.move_column(&s, &own("note"), 1);
    assert_eq!(
        run(&a, &s),
        [
            "DROP CONSTRAINT `priced`, DROP COLUMN `price`",
            "ADD COLUMN `new` UInt8 DEFAULT 1 FIRST, MODIFY COLUMN `note` String AFTER `new`, MATERIALIZE COLUMN `new`"
        ]
    );
}

#[test]
fn what_is_on_a_deleted_column_goes_with_it() {
    let (s, mut a) = (events(), Alter::default());
    a.dropped.extend(["action".to_owned(), "price".to_owned()]);
    assert_eq!(
        run(&a, &s),
        ["DROP INDEX `by_action`, DROP COLUMN `action`, DROP CONSTRAINT `priced`, DROP COLUMN `price`"]
    );
    assert_eq!(
        words(&a, &s),
        [
            "DROP column action, and the index by_action, which is on it",
            "DROP column price, and the check priced, which names it"
        ]
    );
    a.dropped_indexes.insert("by_action".into());
    assert_eq!(run(&a, &s)[0].matches("DROP INDEX").count(), 1);
}

#[test]
fn names_are_swapped_by_way_of_another() {
    let (s, mut a) = (events(), Alter::default());
    a.renamed.insert("country".into(), "status".into());
    a.renamed.insert("status".into(), "country".into());
    a.retyped.insert("country".into(), "LowCardinality(String)".into());
    assert_eq!(
        run(&a, &s),
        [
            "RENAME COLUMN `country` TO `country_ottosql_old`, RENAME COLUMN `status` TO `country`",
            "RENAME COLUMN `country_ottosql_old` TO `status`",
            "MODIFY COLUMN `status` LowCardinality(String)",
        ]
    );
    let steps = plan(&a, &table(), &s).unwrap().steps;
    let mut left = a.clone();
    left.landed(&steps[..1], &[], &s);
    assert_eq!(left.renamed, BTreeMap::from([("country_ottosql_old".to_owned(), "status".to_owned())]));
    assert_eq!(left.retyped.keys().collect::<Vec<_>>(), ["country_ottosql_old"]);
    left = a.clone();
    left.landed(&steps[..2], &[], &s);
    assert!(left.renamed.is_empty());
    assert_eq!(left.retyped.keys().collect::<Vec<_>>(), ["status"]);
    // A column's name is another one in another case.
    let mut a = Alter::default();
    a.renamed.insert("country".into(), "Status".into());
    assert_eq!(run(&a, &s), ["RENAME COLUMN `country` TO `Status`"]);
    assert_eq!(said_of(&a, &s).iter().filter(|(_, t)| t.starts_with("Two columns")).count(), 0);
}

#[test]
fn a_changed_index_is_dropped_and_then_built() {
    let (s, mut a) = (events(), Alter::default());
    a.dropped_indexes.insert("by_action".into());
    let id = index(&mut a, "by_action", vec![own("action")], Some("bloom_filter"), Some("by_action"));
    assert_eq!(
        run(&a, &s),
        [
            "DROP INDEX `by_action`",
            "ADD INDEX `by_action` `action` TYPE bloom_filter, MATERIALIZE INDEX `by_action`"
        ]
    );
    // The first of them done, the second is still to do.
    let steps = plan(&a, &table(), &s).unwrap().steps;
    let mut left = a.clone();
    left.landed(&steps[..1], &[], &s);
    assert!(left.dropped_indexes.is_empty());
    assert_eq!(left.new_indexes.iter().map(|x| (x.id, x.replaces.clone())).collect::<Vec<_>>(), [(id, None)]);
    // As it is when the second's put back.
    left = a.clone();
    left.landed(&steps, &[Change::NewIndex(id)], &s);
    assert_eq!(left.new_indexes.len(), 1);
    assert_eq!(left.count(), 1);
    left = a;
    left.landed(&steps, &[], &s);
    assert!(left.is_empty());
}

#[test]
fn a_table_that_isnt_in_pieces_has_nothing_to_write_into_them() {
    let (mut s, mut a) = (events(), Alter::default());
    s.storage.as_mut().unwrap().engine = "Memory".into();
    added(&mut a, "device", "String", Some("'web'"));
    assert_eq!(run(&a, &s), ["ADD COLUMN `device` String DEFAULT 'web'"]);
    index(&mut a, "i", vec![own("country")], None, None);
    check(&mut a, "c", "price > 1");
    assert_eq!(
        said_of(&a, &s),
        [
            (true, "A table kept by Memory has no indexes.".to_owned()),
            (true, "A table kept by Memory has no checks.".to_owned())
        ]
    );
    s.storage.as_mut().unwrap().engine = "Log".into();
    let mut a = Alter::default();
    a.comments.insert("note".into(), Some("x".into()));
    assert_eq!(said_of(&a, &s), []);
    a.renamed.insert("note".into(), "notes".into());
    assert_eq!(
        said_of(&a, &s),
        [(
            true,
            "ClickHouse can rename, empty and delete a Log table, but not change its columns.".to_owned()
        )]
    );
}

#[test]
fn a_column_the_table_is_kept_by_stays_as_it_is() {
    let s = events();
    let locked_to = "events is sorted and split by event_date: it can be moved, or get a comment or default, but not be \
                     renamed, retyped or deleted.";
    let changes: [&dyn Fn(&mut Alter); 4] = [
        &|a| drop(a.renamed.insert("event_date".into(), "day".into())),
        &|a| drop(a.retyped.insert("event_date".into(), "DateTime".into())),
        &|a| {
            a.nullable.insert("event_date".into(), true);
        },
        &|a| {
            a.dropped.insert("event_date".into());
        },
    ];
    for change in changes {
        let mut a = Alter::default();
        change(&mut a);
        assert_eq!(said_of(&a, &s), [(true, locked_to.to_owned())], "{a:?}");
    }
    let of = |column: &str| held(&s, "events", column).filter(|h| h.name).map(|h| h.text);
    assert_eq!(of("event_date").as_deref(), Some(locked_to));
    assert_eq!(of("note"), None);
    let mut a = Alter::default();
    a.comments.insert("event_date".into(), Some("when".into()));
    a.defaults.insert("event_date".into(), Some("today()".into()));
    a.move_column(&s, &own("event_date"), 0);
    assert_eq!(said_of(&a, &s), []);
    // What's in a projection too. What says when rows go can have another name, and has to stay.
    a = Alter::default();
    a.dropped.insert("country".into());
    assert!(said_of(&a, &s)[0].1.starts_with("events's projection by_country is made of country"));
    let mut s = s;
    s.storage.as_mut().unwrap().held.push((7, Hold::Ttl));
    a = Alter::default();
    a.renamed.insert("seen_at".into(), "at".into());
    assert_eq!(said_of(&a, &s), []);
    a.dropped.insert("seen_at".into());
    assert!(said_of(&a, &s)[0].1.contains("(its TTL)"));
    // An enum with more in it is as good as the same.
    s.columns[0].type_name = "Enum8('a' = 1)".into();
    a = Alter::default();
    a.retyped.insert("user_id".into(), "Enum8('a' = 1, 'b' = 2)".into());
    assert_eq!(said_of(&a, &s), []);
}

#[test]
fn the_columns_a_view_uses_are_read_from_its_query() {
    let names: Vec<String> = ["ts", "hour", "x", "id", "v"].map(str::to_owned).to_vec();
    let uses = |query: &str| {
        let (uses, all) = reads(query, "web", "events", &names);
        (uses.join(" "), all)
    };
    let one = |text: &str| (text.to_owned(), false);
    assert_eq!(
        uses("SELECT toStartOfHour(ts) AS hour, count() AS n FROM web.events GROUP BY hour"),
        one("ts")
    );
    assert_eq!(uses("SELECT upper(x) AS x FROM web.events AS e WHERE e.v > 1"), one("x v"));
    assert_eq!(uses("SELECT * FROM web.events"), ("ts hour x id v".to_owned(), true));
    assert_eq!(uses("SELECT id, x * v AS y FROM web.events"), one("x id v"));
    assert_eq!(uses("SELECT count(*) FROM web.events"), one(""));
    // Another table's, of the same name.
    assert_eq!(
        uses("SELECT events.id, d.x FROM web.events INNER JOIN web.days AS d ON events.id = d.v"),
        one("id")
    );
    assert_eq!(uses("SELECT `x` FROM `web`.`events`"), one("x"));
    assert!(reads_table("SELECT 1 FROM web.events", "web", "events"));
    assert!(!reads_table("SELECT events.id FROM web.others AS events", "web", "events"));
    assert!(!reads_table("SELECT 1 FROM other.events", "web", "events"));
}

#[test]
fn a_view_follows_its_table_to_its_new_name() {
    let follow = |query: &str| reading_from(query, "web", "events", "my visits");
    assert_eq!(
        follow("SELECT id FROM web.events WHERE id > 1"),
        "SELECT id FROM web.`my visits` WHERE id > 1"
    );
    // Its columns are still named by the old one.
    assert_eq!(
        follow("SELECT events.id FROM web.events INNER JOIN web.days ON events.id = days.id"),
        "SELECT events.id FROM web.`my visits` AS `events` INNER JOIN web.days ON events.id = days.id"
    );
    assert_eq!(follow("SELECT e.id FROM web.events AS e"), "SELECT e.id FROM web.`my visits` AS e");
    assert_eq!(follow("SELECT 1 FROM other.events"), "SELECT 1 FROM other.events");
}

#[test]
fn a_change_that_breaks_a_materialized_view_is_stopped() {
    let mut s = events();
    s.views = vec![
        view("SELECT toStartOfHour(seen_at) AS hour, sum(price) FROM web.events GROUP BY hour", true),
        view("SELECT seen_at, note FROM web.events", false),
    ];
    let mut a = Alter::default();
    a.renamed.insert("seen_at".into(), "at".into());
    assert_eq!(
        said_of(&a, &s),
        [
            (true, "The materialized view per_hour reads seen_at. With it renamed, every insert into events would \
                    fail. Change the view first.".to_owned()),
            (false, "The view lately reads seen_at by name, and fails until it's changed to use at.".to_owned()),
        ]
    );
    a = Alter::default();
    a.dropped.extend(["price".to_owned(), "note".to_owned()]);
    assert_eq!(
        said_of(&a, &s),
        [
            (false, "The view lately reads note, and fails from then on, until it's changed.".to_owned()),
            (
                true,
                "The materialized view per_hour reads price, so ClickHouse won't delete it. Change the view \
                    first."
                    .to_owned()
            ),
        ]
    );
    a = Alter::default();
    a.retyped.insert("price".into(), "Float64".into());
    let said = said_of(&a, &s);
    assert!(!said[0].0 && said[0].1.contains("gets it as Float64"), "{said:?}");
    // With `*` nothing fails, and the view gets nothing.
    s.views = vec![view("SELECT * FROM web.events", true)];
    a = Alter::default();
    a.renamed.insert("note".into(), "notes".into());
    let said = said_of(&a, &s);
    assert!(said[0].0 && said[0].1.contains("would be left empty"), "{said:?}");
    // One more column is no matter.
    a = Alter::default();
    added(&mut a, "new", "UInt8", None);
    assert_eq!(said_of(&a, &s), []);
}

#[test]
fn a_type_or_an_index_there_isnt_is_said_before() {
    let (s, mut a) = (events(), Alter::default());
    added(&mut a, "tags", "Nullable(Array(String))", None);
    index(&mut a, "i", vec![own("price")], Some("bloom_filter"), None);
    index(&mut a, "j", vec![own("price")], Some("text(tokenizer = ngrams(3))"), None);
    index(&mut a, "k", vec![own("price")], Some("  "), None);
    assert_eq!(
        said_of(&a, &s),
        [
            (true, "ClickHouse has no Nullable(Array(String)): Array(String) takes no NULL.".to_owned()),
            (true, "A bloom_filter index can't be on price, which is Decimal(9, 2).".to_owned()),
            (true, "A text index can't be on price, which is Decimal(9, 2).".to_owned()),
            (true, "Say which kind of index it is.".to_owned()),
        ]
    );
    // One that takes no NULL needs no default for the rows there are.
    let mut a = Alter::default();
    added(&mut a, "n", "UInt32", None);
    assert_eq!(said_of(&a, &s), []);
    // Not all of a table's columns can go, even for new ones.
    let mut few = events();
    few.columns.truncate(1);
    few.storage.as_mut().unwrap().held.clear();
    a.dropped.insert("user_id".into());
    assert!(said_of(&a, &few)[0].1.contains("is the last of events's columns"));
}

/// A table being made, with `sorted` of its columns to sort it by.
fn visits(sorted: &[&str], engine: Engine, split: Option<(Span, &str)>) -> Alter {
    let mut a = Alter::default();
    added(&mut a, "id", "UInt64", Some(NUMBERS));
    added(&mut a, "page", "LowCardinality(String)", None);
    added(&mut a, "referrer", "Nullable(String)", None);
    added(&mut a, "seen_at", "DateTime", Some("now()"));
    let id = |name: &str| a.added.iter().find(|c| c.name == name).unwrap().id;
    let keeps = Keeps {
        engine,
        sorted: sorted.iter().map(|c| id(c)).collect(),
        split: split.map(|(span, c)| (span, id(c))),
    };
    a.create = Some(NewTable { name: "page_views".into(), keeps, ..NewTable::default() });
    a
}

fn made(a: &Alter) -> String {
    let table = TableRef { schema: Some("web".into()), name: "page_views".into(), is_view: false };
    let plan =
        alter::plan(a, Dialect::Clickhouse, Can::of(Dialect::Clickhouse), &table, &Structure::default());
    let plan = plan.unwrap();
    assert_eq!(plan.steps.len(), 1);
    plan.steps[0].preview.clone()
}

#[test]
fn a_new_table_is_made_with_how_it_keeps_its_rows() {
    let mut a = visits(&["page", "seen_at"], Engine::Plain, Some((Span::Month, "seen_at")));
    a.added[1].comment = Some("path".into());
    index(&mut a, "", vec![ColumnRef::Added(3)], Some("bloom_filter"), None);
    check(&mut a, "", "page != ''");
    assert_eq!(
        made(&a),
        "CREATE TABLE `web`.`page_views`\n(\n    `id` UInt64 DEFAULT generateSnowflakeID(),\n    \
         `page` LowCardinality(String) COMMENT 'path',\n    `referrer` Nullable(String),\n    \
         `seen_at` DateTime DEFAULT now(),\n    \
         INDEX `page_views_referrer_idx` `referrer` TYPE bloom_filter,\n    \
         CONSTRAINT `page_views_page_check` CHECK page != ''\n)\nENGINE = MergeTree\n\
         PARTITION BY toYYYYMM(`seen_at`)\nORDER BY (`page`, `seen_at`);"
    );
    assert!(made(&visits(&[], Engine::Plain, None)).ends_with("ENGINE = MergeTree\nORDER BY tuple();"));
    let one = made(&visits(&["page"], Engine::Summing, Some((Span::Day, "seen_at"))));
    assert!(
        one.ends_with("ENGINE = SummingMergeTree\nPARTITION BY toYYYYMMDD(`seen_at`)\nORDER BY `page`;"),
        "{one}"
    );
    // A column that's taken out again takes its part in that with it.
    let mut a = visits(&["page", "seen_at"], Engine::Plain, Some((Span::Month, "seen_at")));
    a.take_back(&Change::Added(4), &Structure::default());
    assert!(made(&a).ends_with("\nORDER BY `page`;"));
}

#[test]
fn what_a_new_table_cant_be_kept_by_is_said() {
    let said = |a: &Alter| -> Vec<(bool, String)> {
        let table = TableRef { schema: Some("web".into()), name: "page_views".into(), is_view: false };
        troubles(a, &table, "page_views", &Structure::default())
            .into_iter()
            .map(|t| (t.block, t.text))
            .collect()
    };
    assert_eq!(said(&visits(&["page"], Engine::Replacing, Some((Span::Day, "seen_at")))), []);
    assert_eq!(
        said(&visits(&["referrer"], Engine::Plain, None)),
        [(true, "referrer allows NULL, and ClickHouse can't sort a table by that.".to_owned())]
    );
    assert_eq!(
        said(&visits(&["page"], Engine::Plain, Some((Span::Month, "page")))),
        [(true, "page isn't a date, so the table can't be split by its month.".to_owned())]
    );
    for engine in [Engine::Replacing, Engine::Summing] {
        let said = said(&visits(&[], engine, None));
        assert!(!said[0].0 && said[0].1.starts_with("With nothing under Sorted by"), "{said:?}");
    }
}

#[test]
fn values_are_looked_at_before_a_new_type() {
    let (s, mut a) = (events(), Alter::default());
    a.retyped.insert("status".into(), "FixedString(2)".into());
    a.nullable.insert("email".into(), false);
    a.nullable.insert("note".into(), true);
    a.defaults.insert("price".into(), Some("300".into()));
    added(&mut a, "n", "Int8", Some("300"));
    added(&mut a, "at", "DateTime", Some("now()"));
    a.renamed.insert("price".into(), "cost".into());
    check(&mut a, "", "cost > 1 AND n > 0");
    check(&mut a, "", "cost > 1");
    let fits = |column: &str, default: &str, to: &str| Probe::Default {
        column: column.into(),
        default: default.into(),
        to: to.into(),
    };
    let probes: Vec<Probe> = probes(&a, &s).into_iter().map(|(p, _)| p).collect();
    assert_eq!(
        probes,
        [
            fits("n", "300", "Int8"),
            fits("price", "300", "Decimal(9, 2)"),
            Probe::Unwritten { column: "price".into() },
            Probe::NotNull { column: "email".into() },
            Probe::Type { column: "status".into(), from: "String".into(), to: "FixedString(2)".into() },
            fits("status", "'new'", "FixedString(2)"),
            Probe::Check { expression: "`price` > 1".into() },
        ]
    );
    // A new table has no rows, and its defaults have to fit all the same.
    let mut a = visits(&["page"], Engine::Plain, None);
    a.added[1].default = Some("'x'".into());
    assert_eq!(super::probes(&a, &Structure::default()).len(), 1);
}

#[test]
fn values_are_told_apart_as_text_but_for_times() {
    let probe = |from: &str, to: &str| type_probe("`c`", from, to, "t");
    assert!(probe("Int64", "Int8").contains("ifNull(toString(CAST(`c` AS Int8)) != toString(`c`), true)"));
    assert!(probe("DateTime", "Date").contains("ifNull(CAST(CAST(`c` AS Date) AS DateTime) != `c`, true)"));
    assert!(probe("Nullable(Date)", "DateTime").contains("CAST(CAST(`c` AS DateTime) AS Nullable(Date))"));
    assert!(probe("Bool", "UInt8").contains("AS Bool)"));
    assert!(probe("DateTime", "String").contains("toString(CAST(`c` AS String))"));
    assert!(probe("Enum8('a' = 1)", "UInt8").contains("AS Enum8('a' = 1))"));
    assert!(probe("Int64", "Int8").ends_with("FROM t WHERE `c` IS NOT NULL"));
    assert!(
        unconvertible("c", "Enum8('a' = 1)", "t").contains("accurateCastOrNull(`c`, 'Enum8(''a'' = 1)')")
    );
}

fn found(probe: &Probe, row: &[Option<&str>]) -> Finding {
    let row: Vec<Option<String>> = row.iter().map(|v| v.map(str::to_owned)).collect();
    alter::finding(probe, Dialect::Clickhouse, "ClickHouse", &row, "events")
}

#[test]
fn what_the_rows_say_is_said() {
    let type_of = Probe::Type { column: "price".into(), from: "Decimal(9, 2)".into(), to: "UInt32".into() };
    let f = found(&type_of, &[Some("20000000"), Some("12408112"), Some("24.9 → 24"), Some("0"), None]);
    assert_eq!((f.level, f.short.as_str()), (Level::Warn, "! 12,408,112 change"));
    assert_eq!(f.text, "12,408,112 values in price read differently as UInt32, e.g. 24.9 → 24.");
    let row = [Some("41".to_owned()), Some("Kenya, Brazil".to_owned())];
    let f = unconvertible_finding("country", "FixedString(2)", &row).unwrap();
    assert_eq!(f.level, Level::Block);
    assert_eq!(
        f.text,
        "41 values in country don't fit in FixedString(2), e.g. Kenya, Brazil: change them first."
    );
    let f = found(&Probe::Check { expression: "price >= 0".into() }, &[Some("3")]);
    assert_eq!(
        f.text,
        "3 rows of events fail price >= 0: fix them first. ClickHouse would add the check without a word."
    );
    let default = Probe::Default { column: "n".into(), default: "300".into(), to: "Int8".into() };
    let f = found(&default, &[Some("44"), Some("300")]);
    assert_eq!((f.level, f.text.as_str()), (Level::Warn, "n's default, 300, is 44 as Int8."));
    assert_eq!(found(&default, &[Some("300"), Some("300")]).level, Level::Ok);
    let unwritten = Probe::Unwritten { column: "n".into() };
    assert_eq!(found(&unwritten, &[Some("0")]).level, Level::Ok);
    assert!(
        found(&unwritten, &[Some("5000")])
            .text
            .starts_with("5,000 rows of events are from before n was added")
    );
}

fn after(a: &Alter, s: &Structure) -> Vec<(String, Mark)> {
    alter::after_ddl(a, Dialect::Clickhouse, &table(), s).into_iter().map(|(l, m, _)| (l, m)).collect()
}

#[test]
fn the_ddl_after_commit_is_as_the_server_will_have_it() {
    let (s, mut a) = (events(), Alter::default());
    assert!(after(&a, &s).iter().all(|(_, m)| *m == Mark::Same));
    assert_eq!(after(&a, &s).into_iter().map(|(l, _)| l).collect::<Vec<_>>().join("\n"), s.ddl);
    a.dropped.insert("action".into());
    a.renamed.insert("price".into(), "cost".into());
    a.retyped.insert("note".into(), "LowCardinality(String)".into());
    a.comments.insert("note".into(), Some("it's".into()));
    a.defaults.insert("status".into(), None);
    a.nullable.insert("email".into(), false);
    let device = added(&mut a, "device", "String", Some("'web'"));
    index(&mut a, "i", vec![own("price")], None, None);
    check(&mut a, "c", "cost < 10");
    a.move_column(&s, &ColumnRef::Added(device), 1);
    let changed: Vec<(String, Mark)> = after(&a, &s).into_iter().filter(|(_, m)| *m != Mark::Same).collect();
    let line = |text: &str, mark: Mark| (format!("    {text}"), mark);
    assert_eq!(
        changed,
        [
            line("`device` String DEFAULT 'web',", Mark::Added),
            line("`action` LowCardinality(String),", Mark::Dropped),
            line("`cost` Decimal(9, 2),", Mark::Changed),
            line("`email` String,", Mark::Changed),
            line("`status` String,", Mark::Changed),
            line("`note` LowCardinality(String) COMMENT 'it''s' CODEC(ZSTD(3)),", Mark::Changed),
            line("INDEX by_action action TYPE set(100) GRANULARITY 1,", Mark::Dropped),
            line("INDEX `i` `cost` TYPE minmax,", Mark::Added),
            line("CONSTRAINT priced CHECK `cost` >= 0,", Mark::Changed),
            line("CONSTRAINT `c` CHECK cost < 10,", Mark::Added),
        ]
    );
    // The projection's lines stay where they were, under its first.
    let all: Vec<String> = after(&a, &s).into_iter().map(|(l, _)| l).collect();
    let at = all.iter().position(|l| l.contains("PROJECTION")).unwrap();
    assert_eq!(all[at + 1], "    (");
    assert_eq!(all[at + 6], "    )");
    assert_eq!(all[at + 7], ")");
}

#[test]
fn an_index_says_what_it_can_help() {
    assert!(searches("minmax", "seen_at", "DateTime").ends_with("seen_at >= '2026-12-30'."));
    assert!(searches("set(100)", "country", "LowCardinality(String)").ends_with("country = 'KE'."));
    assert!(searches("text(tokenizer=ngrams(3))", "note", "String").ends_with("note LIKE '%nai%'."));
    assert!(searches("minmax", "country", "String").ends_with("country = 'KE'."));
    assert_eq!(index_kind("text(tokenizer=ngrams(3))").map(|k| k.name), Some("Part of a text"));
    assert_eq!(index_kind("tokenbf_v1(10240, 3, 0)"), None);
}

/// Of the types that are offered for a column: which a table can be sorted and split by, which
/// can be switched to allow NULL, and which kinds of index are of use. A type that's added to them
/// has to have its answer here.
#[test]
fn each_type_has_its_uses() {
    let short = |kind: &IndexKind| kind.method.split('(').next().unwrap();
    let uses = |t: &str| {
        let kinds: Vec<&str> = INDEXES.iter().filter(|k| suits(k, t)).map(short).collect();
        let can = [(sorts(t), "sort"), (is_date(t), "split"), (null_can_change(t), "null")];
        let can: Vec<&str> = can.into_iter().filter(|(can, _)| *can).map(|(_, what)| what).collect();
        (can.join(" "), kinds.join(" "))
    };
    let all = |can: &str, kinds: &str| (can.to_owned(), kinds.to_owned());
    for t in Dialect::Clickhouse.column_types() {
        let told = match *t {
            "String" | "FixedString(2)" | "LowCardinality(String)" => {
                all("sort null", "set bloom_filter text")
            }
            "UUID" | "Bool" => all("sort null", "set bloom_filter"),
            "Date" | "DateTime" | "DateTime64(3)" => all("sort split null", "minmax set bloom_filter"),
            // A set of prices is as good as one of anything, and the server has no filter for them.
            "Decimal(12, 2)" => all("sort null", "minmax set"),
            "JSON" => all("null", ""),
            "Array(String)" => all("sort", "minmax set bloom_filter text"),
            "Map(String, String)" => all("sort", "minmax set text"),
            _ => all("sort null", "minmax set bloom_filter"),
        };
        assert_eq!(uses(t), told, "{t}");
    }
    // One that allows NULL can't be sorted or split by, can be switched back, and is indexed as well.
    assert_eq!(uses("Nullable(Date)"), all("null", "minmax set bloom_filter"));
    assert_eq!(uses("LowCardinality(Nullable(String))"), all("null", "set bloom_filter text"));
    assert!(is_enum("Enum8('a' = 1)") && is_enum("Nullable(Enum16('a' = 1))") && !is_enum("String"));
}
