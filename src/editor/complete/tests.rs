use super::*;

fn schema() -> SchemaIndex {
    let mut s = SchemaIndex::new(vec![
        "customers".into(),
        "orders".into(),
        "order_items".into(),
        "plans".into(),
        "billing.invoices".into(),
    ])
    .with_schemas(vec![
        ("public".into(), "customers".into()),
        ("public".into(), "orders".into()),
        ("public".into(), "order_items".into()),
        ("public".into(), "plans".into()),
        ("billing".into(), "invoices".into()),
        ("billing".into(), "refunds".into()),
    ]);
    s.set_columns(
        "customers",
        vec![
            ("id".into(), "integer".into()),
            ("email".into(), "text".into()),
            ("name".into(), "text".into()),
            ("manager_id".into(), "integer".into()),
        ],
    );
    s.set_columns(
        "orders",
        vec![
            ("id".into(), "integer".into()),
            ("customer_id".into(), "integer".into()),
            ("total".into(), "numeric".into()),
        ],
    );
    s.set_columns("order_items", vec![("order_id".into(), "integer".into()), ("sku".into(), "text".into())]);
    s.set_columns(
        "billing.invoices",
        vec![("id".into(), "integer".into()), ("amount".into(), "numeric".into())],
    );
    s
}

fn linked() -> SchemaIndex {
    let mut s = schema();
    s.add_links(vec![
        Link {
            from: "orders".into(),
            from_columns: vec!["customer_id".into()],
            to: "customers".into(),
            to_columns: vec!["id".into()],
        },
        Link {
            from: "order_items".into(),
            from_columns: vec!["order_id".into()],
            to: "orders".into(),
            to_columns: vec!["id".into()],
        },
        Link {
            from: "customers".into(),
            from_columns: vec!["manager_id".into()],
            to: "customers".into(),
            to_columns: vec!["id".into()],
        },
    ]);
    s
}

fn offer_with(text: &str, schema: &SchemaIndex, forced: bool, dialect: Dialect) -> Option<Offer> {
    let cursor = text.find('|').unwrap();
    let text = text.replace('|', "");
    suggest(&text, cursor, schema, forced, dialect).0
}

/// Suggestions at the `|` in `text`.
fn at(text: &str) -> Vec<String> {
    texts(offer_with(text, &schema(), false, Dialect::Postgres))
}

fn forced(text: &str) -> Vec<String> {
    texts(offer_with(text, &schema(), true, Dialect::Postgres))
}

fn texts(offer: Option<Offer>) -> Vec<String> {
    offer.map(|o| o.items.into_iter().map(|s| s.text).collect()).unwrap_or_default()
}

/// The first few suggestions.
fn first(text: &str, n: usize) -> Vec<String> {
    at(text).into_iter().take(n).collect()
}

// ---- What worked before, still working ----

#[test]
fn tables_after_from_and_join() {
    assert_eq!(at("select * from c|"), ["customers"]);
    assert_eq!(at("select * from customers c join p|"), ["plans"]);
    assert_eq!(at("SELECT * FROM CU|"), ["customers"], "in any case");
    assert_eq!(at("delete from p|"), ["plans"]);
    assert_eq!(at("update p|"), ["plans"]);
    assert_eq!(at("select * from customers, ord|"), ["orders", "order_items"]);
}

#[test]
fn columns_after_an_alias() {
    assert_eq!(at("select o.| from orders o"), ["id", "customer_id", "total"]);
    assert_eq!(at("select c.e| from customers as c"), ["email"]);
    assert_eq!(at("select customers.| from customers"), ["id", "email", "name", "manager_id"]);
    assert_eq!(
        at("select * from orders o join customers c on o.customer_id = c.|"),
        ["id", "email", "name", "manager_id"]
    );
    assert_eq!(at("select i.| from billing.invoices i"), ["id", "amount"]);
}

#[test]
fn columns_of_named_tables_then_keywords() {
    assert_eq!(at("select em| from customers"), ["email"]);
    assert_eq!(first("select * from orders where cu|", 2), ["customer_id", "current_date"]);
    assert!(at("select * from orders where cu|").contains(&"customers".to_owned()));
    assert_eq!(at("sel|"), ["select"]);
    assert_eq!(at("update customers set em|"), ["email"]);
    assert_eq!(first("select customer_id, count(*) from orders group by cu|", 1), ["customer_id"]);
    assert_eq!(first("select * from orders where total is nu|", 2), ["null", "nulls"]);
}

#[test]
fn forced_offers_columns_then_tables() {
    let items = forced("select * from orders where |");
    assert_eq!(items[..3], ["id", "customer_id", "total"]);
    assert!(items.contains(&"customers".to_owned()));
    assert!(!items.contains(&"select".to_owned()), "no keywords before anything is typed");
}

#[test]
fn nothing_inside_strings_or_when_already_typed() {
    assert!(at("select 'cust|' from customers").is_empty());
    assert!(at("select * from customers|").is_empty());
    assert!(at("select * -- from cu|").is_empty());
}

/// `public.customers` is the table the list calls `customers` (ISSUES-OTHERS.md, 14).
#[test]
fn a_table_named_with_its_schema_is_the_same_table() {
    let columns = ["id", "email", "name", "manager_id"];
    assert_eq!(at("select * from public.customers c where c.|"), columns);
    assert_eq!(at("select * from PUBLIC.Customers c where c.|"), columns);
    assert_eq!(at("select * from \"public\".\"customers\" as c where c.|"), columns);
    assert_eq!(at("select c.| from public.customers c"), columns);
    assert_eq!(at("select em| from public.customers"), ["email"]);
    assert_eq!(at("update public.customers set em|"), ["email"]);
    assert_eq!(forced("insert into public.customers (id, |"), ["email", "name", "manager_id"]);
    assert_eq!(at("select x.| from (select * from public.customers) x"), columns);
    // By its own name too, in any schema.
    assert_eq!(at("select customers.| from public.customers"), columns);
    assert_eq!(at("select invoices.| from billing.invoices"), ["id", "amount"]);
    // Its columns are asked for by the name they're kept under.
    let text = "select * from public.plans p join billing.invoices i where true";
    let (_, wants) = suggest(text, text.len(), &schema(), false, Dialect::Postgres);
    assert_eq!(wants.tables, ["plans"]);
    // One that isn't in that schema is another table, and so is a WITH's of the same name.
    assert!(at("select * from billing.customers c where c.|").is_empty());
    let shadowed = "with customers as (select 1 as one) select * from public.customers c where c.|";
    assert_eq!(at(shadowed), columns);
    assert_eq!(at("with customers as (select 1 as one) select * from customers c where c.|"), ["one"]);
}

/// With another schema first on the path, a name without one is that schema's, and
/// public's own has its schema in front.
#[test]
fn a_table_two_schemas_have_is_the_one_named() {
    let pair = |s: &str, t: &str| (s.to_owned(), t.to_owned());
    let mut s = SchemaIndex::new(vec!["job".into(), "public.job".into()])
        .with_schemas(vec![pair("pgboss", "job"), pair("public", "job")]);
    s.set_columns("job", vec![pair("queue", "text")]);
    s.set_columns("public.job", vec![pair("salary", "text")]);
    let at = |text: &str| texts(offer_with(text, &s, false, Dialect::Postgres));
    assert_eq!(at("select j.| from job j"), ["queue"]);
    assert_eq!(at("select j.| from pgboss.job j"), ["queue"]);
    assert_eq!(at("select j.| from public.job j"), ["salary"]);
}

#[test]
fn a_join_from_a_table_named_with_its_schema() {
    let items = joined("select * from public.orders o join |");
    assert_eq!(items[0], "customers c ON c.id = o.customer_id");
    assert_eq!(
        joined("select * from public.orders join |")[0],
        "customers c ON c.id = public.orders.customer_id"
    );
}

#[test]
fn the_statement_the_cursor_is_in() {
    assert_eq!(at("select 1; select * from pl|"), ["plans"]);
    assert_eq!(at("select * from pl|; select * from customers"), ["plans"]);
}

#[test]
fn unknown_columns_are_asked_for() {
    let text = "select * from plans p, customers c where true";
    let (_, wants) = suggest(text, text.len(), &schema(), false, Dialect::Postgres);
    assert_eq!(wants.tables, ["plans"]);
    // Its own tables aren't asked for: they aren't the database's.
    let text = "with recent as (select * from plans) select * from recent";
    let (_, wants) = suggest(text, text.len(), &schema(), false, Dialect::Postgres);
    assert_eq!(wants.tables, ["plans"]);
}

// ---- 2: a choice made inside a word replaces all of it ----

#[test]
fn a_choice_inside_a_word_replaces_the_whole_word() {
    let offer = offer_with("select * from cus|tomers c", &schema(), false, Dialect::Postgres);
    assert!(offer.is_none(), "the word is already what it would offer");
    let offer = offer_with("select * from or|dersx", &schema(), false, Dialect::Postgres).unwrap();
    assert_eq!(offer.replace, 14..21, "all of \"ordersx\"");
    let offer = offer_with("select em|ail from customers", &schema(), false, Dialect::Postgres);
    assert!(offer.is_none());
}

// ---- 3: INSERT's column list ----

#[test]
fn insert_s_column_list_offers_the_table_s_columns() {
    assert_eq!(at("insert into customers (em|"), ["email"]);
    assert_eq!(forced("insert into customers (|"), ["id", "email", "name", "manager_id"]);
    // Those listed already aren't offered again.
    assert_eq!(forced("insert into customers (id, email, |"), ["name", "manager_id"]);
    assert_eq!(forced("insert into billing.invoices (|"), ["id", "amount"]);
    assert_eq!(forced("INSERT INTO orders (customer_id, |) VALUES (1, 2)"), ["id", "total"]);
    // In VALUES, the usual: columns of the table, and the rest.
    assert!(forced("insert into orders (id) values (|").contains(&"total".to_owned()));
}

// ---- 4: another schema's tables ----

#[test]
fn a_schema_s_tables_after_its_name() {
    assert_eq!(at("select * from billing.in|"), ["invoices"]);
    assert_eq!(forced("select * from billing.|"), ["invoices", "refunds"]);
    assert_eq!(at("select * from BILLING.re|"), ["refunds"]);
    // An alias by the same name as a schema is the alias.
    assert_eq!(at("select billing.| from customers billing"), ["id", "email", "name", "manager_id"]);
}

// ---- 5: functions ----

#[test]
fn functions_with_their_brackets() {
    let offer = offer_with("select cou|", &schema(), false, Dialect::Postgres).unwrap();
    assert_eq!(offer.items[0].text, "count()");
    assert_eq!(offer.items[0].caret, Some(6), "inside the brackets");
    assert_eq!(offer.items[0].kind, SuggestionKind::Function);
    assert_eq!(offer.items[0].detail, "value or *", "what goes in them");
    assert_eq!(first("select coal|", 1), ["coalesce()"]);
    assert_eq!(first("SELECT COU|", 1), ["COUNT()"], "in the case typed");
    assert_eq!(first("select * from orders where id > no|", 1), ["now()"]);
    assert!(at("select row_|").contains(&"row_number()".to_owned()));
}

#[test]
fn functions_written_without_brackets_and_before_one() {
    assert_eq!(first("select current_d|", 1), ["current_date"]);
    assert_eq!(first("select cou|(*) from orders", 1), ["count"], "the bracket's there already");
}

#[test]
fn functions_follow_the_database() {
    let pg = texts(offer_with("select date_|", &schema(), false, Dialect::Postgres));
    assert!(pg.contains(&"date_trunc()".to_owned()) && !pg.contains(&"date_format()".to_owned()));
    let my = texts(offer_with("select date_|", &schema(), false, Dialect::Mysql));
    assert!(my.contains(&"date_format()".to_owned()) && !my.contains(&"date_trunc()".to_owned()));
    let sq = texts(offer_with("select strf|", &schema(), false, Dialect::Sqlite));
    assert_eq!(sq, ["strftime()"]);
    let sq = texts(offer_with("select group_c|", &schema(), false, Dialect::Sqlite));
    assert_eq!(sq, ["group_concat()"]);
    let duck = texts(offer_with("select list_t|", &schema(), false, Dialect::Duckdb));
    assert_eq!(duck, ["list_transform()"]);
}

#[test]
fn no_functions_where_a_table_goes() {
    assert_eq!(at("select * from cou|"), Vec::<String>::new());
}

#[test]
fn columns_come_before_functions_and_keywords() {
    let items = at("select c| from customers");
    let column = items.iter().position(|i| i == "customers").unwrap();
    let function = items.iter().position(|i| i == "count()").unwrap();
    let keyword = items.iter().position(|i| i == "case").unwrap();
    assert!(function < column && column < keyword, "{items:?}");
    let items = at("select ma| from customers");
    assert_eq!(items[0], "manager_id", "{items:?}");
}

// ---- 6: WITH's and subqueries' tables ----

#[test]
fn a_with_s_name_and_columns() {
    assert_eq!(at("with recent as (select * from orders) select * from rec|"), ["recent"]);
    assert_eq!(at("with recent as (select id, total from orders) select r.| from recent r"), ["id", "total"]);
    assert_eq!(
        at("with recent as (select id, total as amount from orders) select am| from recent"),
        ["amount"]
    );
    // Its own column names, when it lists them.
    assert_eq!(at("with t (a, b) as (select id, total from orders) select t.| from t"), ["a", "b"]);
    // * stands for the columns of what it selects from.
    assert_eq!(
        at("with recent as (select * from orders) select r.| from recent r"),
        ["id", "customer_id", "total"]
    );
    // Two of them, and RECURSIVE.
    let two = "with recursive a as (select id from orders), b as (select email from customers) select b.| from a, b";
    assert_eq!(at(two), ["email"]);
}

#[test]
fn a_with_s_types_come_along() {
    let offer = offer_with(
        "with recent as (select id, total from orders) select r.| from recent r",
        &schema(),
        false,
        Dialect::Postgres,
    )
    .unwrap();
    assert_eq!(offer.items[1].detail, "numeric");
}

#[test]
fn a_subquery_s_columns_by_its_alias() {
    assert_eq!(at("select x.| from (select id, total from orders) x"), ["id", "total"]);
    assert_eq!(
        at("select x.| from (select o.id, count(*) as n from orders o group by o.id) as x"),
        ["id", "n"]
    );
    assert_eq!(
        at("select * from customers c join (select customer_id, sum(total) s from orders) t on t.|"),
        ["customer_id", "s"]
    );
    // Implicit aliases, and unnamed expressions left out.
    assert_eq!(at("select x.| from (select o.total t, count(*) from orders o) x"), ["t"]);
    // Its columns are offered bare too.
    assert_eq!(first("select tot| from (select id, total from orders) x", 1), ["total"]);
}

// ---- 9: joins from foreign keys ----

fn joined(text: &str) -> Vec<String> {
    texts(offer_with(text, &linked(), true, Dialect::Postgres))
}

#[test]
fn after_join_the_linked_tables_come_first_with_their_on_clauses() {
    let items = joined("select * from orders o join |");
    assert_eq!(items[..2], ["customers c ON c.id = o.customer_id", "order_items oi ON oi.order_id = o.id"]);
    // Then the tables, the linked ones first.
    assert_eq!(items[2..4], ["customers", "order_items"]);
    assert!(items.contains(&"plans".to_owned()));
    // Typing narrows them as it does tables.
    let typed = texts(offer_with("select * from orders o join cu|", &linked(), false, Dialect::Postgres));
    assert_eq!(typed, ["customers c ON c.id = o.customer_id", "customers"]);
}

#[test]
fn a_join_uses_the_table_s_name_when_it_has_no_alias() {
    assert_eq!(joined("select * from orders join |")[0], "customers c ON c.id = orders.customer_id");
}

#[test]
fn a_join_s_alias_is_one_not_taken() {
    let items = joined("select * from orders c join |");
    assert_eq!(items[0], "customers c2 ON c2.id = c.customer_id");
    // A table's key to itself: another alias for it.
    let items = joined("select * from customers c join |");
    assert!(items.contains(&"customers c2 ON c2.id = c.manager_id".to_owned()), "{items:?}");
    assert!(items.contains(&"customers c2 ON c2.manager_id = c.id".to_owned()), "{items:?}");
}

#[test]
fn a_join_after_two_tables_links_with_either() {
    let items = joined("select * from customers c join orders o on o.customer_id = c.id join |");
    assert!(items.contains(&"order_items oi ON oi.order_id = o.id".to_owned()), "{items:?}");
}

#[test]
fn a_join_s_detail_says_the_key() {
    let offer = offer_with("select * from orders o join |", &linked(), true, Dialect::Postgres).unwrap();
    assert_eq!(offer.items[0].kind, SuggestionKind::Join);
    assert_eq!(offer.items[0].detail, "on customer_id");
}

#[test]
fn no_joins_without_known_keys_or_outside_join() {
    assert_eq!(forced("select * from orders o join |")[0], "customers");
    assert!(!joined("select * from orders o, |").iter().any(|i| i.contains(" ON ")));
}

#[test]
fn a_join_quotes_names_that_need_it() {
    let mut s = SchemaIndex::new(vec!["Order".into(), "line".into()]);
    s.add_links(vec![Link {
        from: "line".into(),
        from_columns: vec!["OrderId".into()],
        to: "Order".into(),
        to_columns: vec!["Id".into()],
    }]);
    let items = texts(offer_with("select * from line l join |", &s, true, Dialect::Postgres));
    assert_eq!(items[0], "\"Order\" o ON o.\"Id\" = l.\"OrderId\"");
}

// ---- A word that's whole ----

const DIALECTS: [Dialect; 5] =
    [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse];

/// Names that begin as SQL's own words do.
fn lookalikes() -> SchemaIndex {
    let tables = ["orders", "settings", "online_orders", "addresses", "keys", "Totals"];
    let mut s = SchemaIndex::new(tables.map(str::to_owned).to_vec());
    let columns =
        ["id", "id_type", "description", "order_id", "is_active", "first_name", "counter", "left_at", "Id2"];
    s.set_columns("orders", columns.map(|c| (c.to_owned(), "text".to_owned())).to_vec());
    s
}

/// The first item at the `|`, and whether it's the word as it stands.
fn top(text: &str, dialect: Dialect) -> Option<(String, bool)> {
    offer_with(text, &lookalikes(), false, dialect).map(|o| (o.items[0].text.clone(), o.whole))
}

/// The table called `settings`, as `dialect` has it in a query: a word of ClickHouse's own.
fn settings(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Clickhouse => "`settings`",
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => "settings",
    }
}

#[test]
fn a_word_typed_in_full_goes_on_top_in_every_dialect() {
    for dialect in DIALECTS {
        for (text, whole) in [
            ("select * from orders order by id desc|", "desc"),
            ("select * from orders order by id Desc|", "Desc"),
            ("select * from orders order by id|", "id"),
            ("select * from orders order by ID|", "ID"),
            ("select o.id| from orders o", "id"),
            ("select * from orders where counter = 1 or|", "or"),
            ("select * from orders where id is|", "is"),
            ("insert into orders (id|", "id"),
            // LEFT the keyword, though LEFT() is a function.
            ("select * from settings s join orders o on o.id = s.id left|", "left"),
        ] {
            assert_eq!(top(text, dialect), Some((whole.to_owned(), true)), "{dialect:?} {text}");
        }
        // Nothing else can come there.
        assert_eq!(top("alter table t add|", dialect), None, "{dialect:?}");
        // The words that could still be meant.
        for (text, first) in [
            ("select * from orders where is|", "is_active"),
            ("select * from orders where not is|", "is_active"),
            ("select first| from orders", "first_name"),
            ("select count| from orders", "count()"),
            ("select * from key|", "keys"),
            ("select * from orders, set|", settings(dialect)),
            ("update add|", "addresses"),
        ] {
            assert_eq!(top(text, dialect), Some((first.to_owned(), false)), "{dialect:?} {text}");
        }
    }
}

#[test]
fn a_name_that_needs_quotes_isn_t_whole_without_them() {
    let text = "select * from orders where id2|";
    assert_eq!(top(text, Dialect::Postgres), Some(("\"Id2\"".to_owned(), false)));
    // MySQL can tell the two tables' names apart.
    assert_eq!(top("select * from totals|", Dialect::Mysql), Some(("Totals".to_owned(), false)));
}

#[test]
fn a_joined_table_typed_in_full_still_gets_its_on_clause() {
    let offer = offer_with("select * from orders o join customers|", &linked(), false, Dialect::Postgres);
    let offer = offer.unwrap();
    assert!(!offer.whole);
    let items = texts(Some(offer));
    assert_eq!(items[0], "customers c ON c.id = o.customer_id");
    assert_eq!(items.last().unwrap(), "customers");
}

#[test]
fn nothing_is_offered_where_a_name_is_given() {
    for dialect in DIALECTS {
        for text in [
            "select * from orders as o|",
            "select * from orders as wh|",
            "select * from settings s join orders as o|",
            "select * from (select id from orders where id = 1) o|",
            "select * from settings, (select id from orders where id = 1) o|",
            "select id as o| from orders",
            "delete from orders as wh|",
            // No word that goes on begins so.
            "select * from orders x|",
            "select * from shop.orders x|",
            "update orders o|",
            "truncate table orders c|",
            "drop table orders c|",
            "describe orders w|",
            // There in full, or nothing typed yet.
            "select * from orders where|",
            "select * from orders left|",
            "select * from orders |",
        ] {
            assert_eq!(top(text, dialect), None, "{dialect:?} {text}");
        }
        // Those that look like it and aren't.
        for (text, first) in [
            ("create view v as sel|", "select"),
            ("create table t as sel|", "select"),
            ("prepare p as sel|", "select"),
            ("select * from orders where (id = 1) lim|", "limit"),
            ("select * from orders o, set|", settings(dialect)),
            ("update ignore ord|", "orders"),
        ] {
            assert_eq!(top(text, dialect).map(|t| t.0), Some(first.to_owned()), "{dialect:?} {text}");
        }
        // A join with a word of its database's own.
        let join = match dialect {
            Dialect::Clickhouse => "select * from orders any join onl|",
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => {
                "select * from orders straight_join onl|"
            }
        };
        assert_eq!(top(join, dialect).map(|t| t.0), Some("online_orders".to_owned()), "{dialect:?} {join}");
    }
}

/// It may be the table's alias, so none is chosen: Enter leaves it as it is (until 2026-12-31
/// nothing was offered: `select * from orders wh` had to be typed to the end).
#[test]
fn right_after_a_table_come_the_words_that_go_on_from_it() {
    use Dialect::*;
    let all = &DIALECTS[..];
    let but = |not: Dialect| DIALECTS.into_iter().filter(|d| *d != not).collect::<Vec<_>>();
    let (but_mysql, but_clickhouse) = (but(Mysql), but(Clickhouse));
    let cases: &[(&str, &str, &[Dialect])] = &[
        ("select * from orders wh|", "where", all),
        ("SELECT * FROM orders WH|", "WHERE", all),
        ("select * from orders\nwh|", "where", all),
        ("select * from orders wh|\norder by id", "where", all),
        ("select * from shop.orders wh|", "where", all),
        ("select * from settings s, orders wh|", "where", all),
        ("select * from settings where id in (select id from orders wh|)", "where", all),
        ("with a as (select 1 as b) select * from a wh|", "where", all),
        ("select * from generate_series(1, 3) wh|", "where", all),
        ("select * from orders o|", "order", all),
        // OR is a word of SQL's, but not one that can come here.
        ("select * from orders or|", "order", all),
        ("select * from orders gr|", "group", all),
        ("select * from orders li|", "limit", all),
        ("select * from orders jo|", "join", all),
        ("select * from orders le|", "left", all),
        ("select * from orders in|", "inner", all),
        ("select * from orders un|", "union", all),
        ("select * from orders ha|", "having", all),
        ("select * from orders fu|", "full", &but_mysql),
        ("select * from orders na|", "natural", &but_clickhouse),
        ("select * from orders off|", "offset", &[Postgres, Duckdb, Clickhouse]),
        ("select * from orders fet|", "fetch", &[Postgres]),
        ("select * from orders fi|", "final", &[Clickhouse]),
        ("select * from settings s join orders o|", "on", all),
        ("select * from settings s join orders us|", "using", all),
        ("select * from settings s cross join orders o|", "order", all),
        ("update orders se|", "set", all),
        ("update orders jo|", "join", &[Mysql]),
        ("delete from orders wh|", "where", all),
        ("delete from orders ret|", "returning", &[Postgres, Sqlite, Duckdb]),
        ("delete from orders li|", "limit", &[Mysql]),
        ("insert into settings select id from orders re|", "returning", &[Postgres, Sqlite, Duckdb]),
        ("from orders sel|", "select", &[Duckdb, Clickhouse]),
    ];
    for &(text, first, dialects) in cases {
        for dialect in DIALECTS {
            for forced in [false, true] {
                let offer = offer_with(text, &lookalikes(), forced, dialect);
                let found = offer.as_ref().map(|offer| offer.items[0].text.as_str());
                let due = dialects.contains(&dialect).then_some(first);
                assert_eq!(found, due, "{dialect:?} {text}");
                assert!(
                    offer.is_none_or(|o| o.unchosen && !o.whole),
                    "{dialect:?} {text}: Enter's a new line"
                );
            }
        }
    }
    // Only words: another table can't come there, nor a column.
    for dialect in DIALECTS {
        for letter in 'a'..='z' {
            let offer = offer_with(&format!("select * from orders {letter}|"), &lookalikes(), false, dialect);
            let items = offer.map(|offer| offer.items).unwrap_or_default();
            assert!(
                items.iter().all(|i| i.kind == SuggestionKind::Keyword),
                "{dialect:?} {letter}: {items:?}"
            );
        }
    }
}

/// With its alias there, it's one of them for sure, and the first is chosen.
#[test]
fn after_a_table_s_alias_the_first_word_is_chosen() {
    for dialect in DIALECTS {
        for (text, first) in [
            ("select * from orders o wh|", "where"),
            ("select * from orders as o or|", "order"),
            ("select * from settings s join orders o o|", "on"),
            ("update orders o se|", "set"),
        ] {
            let offer = offer_with(text, &lookalikes(), false, dialect).unwrap();
            assert_eq!(offer.items[0].text, first, "{dialect:?} {text}");
            assert!(!offer.unchosen && !offer.whole, "{dialect:?} {text}");
        }
        // SET goes on from UPDATE's table only.
        assert_eq!(
            top("select * from orders o se|", dialect).map(|t| t.0 == "set"),
            match dialect {
                Dialect::Duckdb | Dialect::Clickhouse => Some(false),
                Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite => None,
            }
        );
    }
}

#[test]
fn a_delimiter_line_parts_statements_and_is_offered_nothing() {
    let my = Dialect::Mysql;
    let s = SchemaIndex::new(vec!["orders".into(), "goods".into()]);
    for on_it in ["DELIMITER g|", "DELIMITER $$|", "SELECT 1;\nDELIMITER $|$\nSELECT 2$$"] {
        assert!(offer_with(on_it, &s, true, my).is_none(), "{on_it}");
    }
    // What's before the `$$` isn't the statement's: `goods` isn't a table it names.
    for apart in
        ["DELIMITER $$\nSELECT * FROM goods$$\nSELECT * FROM ord|$$", "DELIMITER $$\nselect * from ord|"]
    {
        assert_eq!(texts(offer_with(apart, &s, false, my)), ["orders"], "{apart}");
    }
}

#[test]
fn aliases_are_the_words_first_letters() {
    let none = BTreeSet::new();
    let pg = Dialect::Postgres;
    assert_eq!(alias_for("order_items", &none, pg), "oi");
    assert_eq!(alias_for("billing.invoice_lines", &none, pg), "il");
    assert_eq!(alias_for("customers", &BTreeSet::from(["c".to_owned()]), pg), "c2");
    // Not a keyword: "on", "as", "or" and the like.
    assert_eq!(alias_for("order_numbers", &none, pg), "on2");
    // Nor a word that only one database keeps.
    assert_eq!(alias_for("account_types", &none, pg), "at");
    assert_eq!(alias_for("account_types", &none, Dialect::Duckdb), "at2");
}

#[test]
fn the_index_s_version_moves_as_columns_and_keys_arrive() {
    let mut s = SchemaIndex::new(vec!["a".into()]);
    let before = s.version();
    s.set_columns("a", vec![("x".into(), "int".into())]);
    assert!(s.version() > before);
    let after = s.version();
    s.add_links(Vec::new());
    assert!(s.version() > after);
}

// ---- A name used both in and out of a subquery (ISSUES-OTHERS.md, 20) ----

const CUSTOMERS: [&str; 4] = ["id", "email", "name", "manager_id"];
const ORDERS: [&str; 3] = ["id", "customer_id", "total"];

#[test]
fn an_alias_is_its_own_query_s() {
    let inside =
        "select * from customers x where x.id in (select x.customer_id from orders x where x.total > 1)";
    assert_eq!(at(&inside.replace("where x.id", "where x.|")), CUSTOMERS);
    assert_eq!(at(&inside.replace("select x.customer_id", "select x.|")), ORDERS);
    assert_eq!(at(&inside.replace("x.total", "x.|")), ORDERS);
    assert_eq!(at(&format!("{inside} and x.|")), CUSTOMERS, "after it");
    assert_eq!(at("select (select max(x.id) from orders x), x.| from customers x"), CUSTOMERS);
    // While its bracket is still open.
    assert_eq!(at("select * from customers x where x.id in (select x.| from orders x"), ORDERS);
    // The tables' own names.
    assert_eq!(
        at("select customers.| from customers where exists (select 1 from orders customers)"),
        CUSTOMERS
    );
}

#[test]
fn a_subquery_sees_the_names_outside_it() {
    assert_eq!(
        at("select * from customers c where exists (select 1 from orders o where o.customer_id = c.|)"),
        CUSTOMERS
    );
    assert_eq!(
        at("select * from customers c where exists (select 1 from orders where id in (select c.|))"),
        CUSTOMERS
    );
    // One it doesn't know is nobody else's.
    assert!(at("select * from customers c where exists (select 1 from typo c where c.|)").is_empty());
}

#[test]
fn each_query_of_a_union_has_its_own_names() {
    assert_eq!(at("select x.| from orders x union all select x.id from customers x"), ORDERS);
    assert_eq!(at("select x.id from orders x union all select x.| from customers x"), CUSTOMERS);
    assert_eq!(
        at("select * from (select x.id from orders x except select x.| from customers x) y"),
        CUSTOMERS
    );
}

#[test]
fn two_subqueries_can_share_a_name() {
    let text = "select * from customers c where c.id in (select x.id from (select id, total from orders) x) \
                and c.id in (select x.| from (select email from customers) x)";
    assert_eq!(at(text), ["email"]);
    let first = text.replace('|', "email").replace("select x.id", "select x.|");
    assert_eq!(at(&first), ["id", "total"]);
}

#[test]
fn a_query_s_star_is_its_own_tables() {
    assert_eq!(at("select x.| from (select * from (select id from orders) y) x"), ["id"]);
    assert_eq!(at("with a as (select id from orders), b as (select * from a) select b.| from b"), ["id"]);
    assert_eq!(
        at("select x.| from (select * from customers where id in (select customer_id from orders)) x"),
        CUSTOMERS
    );
}

#[test]
fn bare_columns_are_those_in_sight() {
    let has = |text: &str, name: &str| at(text).contains(&name.to_owned());
    // An inner table's aren't the outer query's.
    assert!(!has("select tot| from customers where exists (select 1 from orders)", "total"));
    assert!(has("select * from customers where exists (select 1 from orders where tot|)", "total"));
    // The outer's are the inner's too, after its own.
    assert_eq!(first("select * from customers where exists (select 1 from orders where i|)", 1), ["id"]);
    assert_eq!(first("select * from customers where exists (select 1 from orders where em|)", 1), ["email"]);
    assert_eq!(first("select id from orders union select em| from customers", 1), ["email"]);
    assert!(!has("select id from orders union select tot| from customers", "total"));
}

#[test]
fn a_from_that_names_no_table() {
    assert_eq!(at("select extract(year from o.|) from orders o"), ORDERS);
    assert_eq!(first("select extract(year from tot|) from orders o", 1), ["total"]);
    assert_eq!(first("select * from orders where id is distinct from cus|", 1), ["customer_id"]);
    // After a bracket with a FROM in it, the outer query goes on as it was.
    assert_eq!(first("select (select max(id) from customers), tot| from orders", 1), ["total"]);
}

#[test]
fn after_a_table_and_its_alias_come_keywords() {
    assert_eq!(first("select * from orders o wh|", 1), ["where"]);
    assert_eq!(first("select * from orders as o le|", 1), ["left"]);
    assert_eq!(first("select * from (select id from orders) o wh|", 1), ["where"]);
    assert_eq!(at("select * from orders o join customers c us|"), ["using"]);
    assert_eq!(at("select * from orders o join customers c o|")[0], "on");
    for from in ["orders o", "orders as o", "(select id from orders where id = 1) o"] {
        assert_eq!(
            at(&format!("select * from {from}, cu|")),
            ["customers"],
            "{from}: a comma starts another"
        );
        assert_eq!(at(&format!("select c.| from {from}, customers c")), CUSTOMERS, "{from}");
    }
    assert!(at("select * from orders o cus|").is_empty(), "no tables there");
    assert_eq!(at("select * from orders o tab|"), ["tablesample"]);
    // INSERT's table has none, as a rule.
    assert_eq!(at("insert into orders (id) val|"), ["values"]);
    assert_eq!(at("insert into orders (id, total) s|"), ["select", "set"]);
    assert_eq!(at("insert into public.orders v|"), ["values"]);
    assert_eq!(at("insert into cus|"), ["customers"]);
}

// ---- The row an upsert didn't insert (21) ----

#[test]
fn excluded_is_the_row_the_upsert_was_to_insert() {
    for dialect in [Dialect::Postgres, Dialect::Sqlite, Dialect::Duckdb] {
        let at = |text: &str| texts(offer_with(text, &schema(), false, dialect));
        let upsert = "insert into customers (id, email) values (1, 'a') on conflict (id) do update set ";
        assert_eq!(at(&format!("{upsert}email = excluded.|")), CUSTOMERS, "{dialect:?}");
        assert_eq!(at(&format!("{upsert}email = EXCLUDED.em|")), ["email"], "{dialect:?}");
        assert_eq!(at(&format!("{upsert}name = coalesce(excluded.na|, 'x')")), ["name"], "{dialect:?}");
        assert_eq!(at(&format!("{upsert}email = excluded.email where excluded.na|")), ["name"]);
        assert_eq!(at(&format!("{upsert}email = excl|")), ["excluded"], "{dialect:?}");
        assert_eq!(at(&format!("{upsert}em|")), ["email"], "{dialect:?}: what's set is the table's");
        // From a query, with tables of its own.
        let from = "insert into customers (id) select id from orders on conflict (id) do update set id = ";
        assert_eq!(at(&format!("{from}excluded.|")), CUSTOMERS, "{dialect:?}");
        let union = "insert into customers (id) select id from orders union select id from orders \
                     on conflict (id) do update set id = excluded.|";
        assert_eq!(at(union), CUSTOMERS, "{dialect:?}");
        // Only in an upsert.
        assert!(!at("insert into customers (id) values (excl|").contains(&"excluded".to_owned()));
        assert!(at("select excluded.| from customers").is_empty());
    }
    // With its schema in front, and one of that name.
    assert_eq!(
        at("insert into public.customers (id) values (1) on conflict do update set id = excluded.|"),
        CUSTOMERS
    );
    assert_eq!(at("select excluded.| from orders excluded"), ORDERS);
}

#[test]
fn mysql_s_upsert_offers_columns_and_the_new_row() {
    let my = |text: &str| texts(offer_with(text, &schema(), false, Dialect::Mysql));
    let insert = "insert into customers (id, email) values (1, 'a')";
    assert_eq!(my(&format!("{insert} on duplicate key update em|")), ["email"]);
    assert_eq!(my(&format!("{insert} on duplicate key update email = values(em|)")), ["email"]);
    assert_eq!(my(&format!("{insert} as new on duplicate key update email = new.|")), CUSTOMERS);
    assert_eq!(my(&format!("{insert} as new(a, b) on duplicate key update email = new.|")), ["a", "b"]);
    assert_eq!(
        my("insert into customers set id = 1 as fresh on duplicate key update id = fresh.|"),
        CUSTOMERS
    );
    assert!(my(&format!("{insert} on duplicate key update email = excl|")).is_empty());
}

// ---- Tables the tab's own SQL makes (22) ----

#[test]
fn a_temporary_table_made_above_is_known() {
    let made =
        "create temp table recent (id integer primary key, note varchar(20) not null, \"Big\" bigint);\n";
    assert_eq!(at(&format!("{made}select * from rec|")), ["recent"]);
    assert_eq!(at(&format!("{made}select r.| from recent r")), ["id", "note", "\"Big\""]);
    assert_eq!(at(&format!("{made}select recent.| from recent")), ["id", "note", "\"Big\""]);
    assert_eq!(first(&format!("{made}select no| from recent"), 1), ["note"]);
    assert_eq!(forced(&format!("{made}insert into recent (id, |")), ["note", "\"Big\""]);
    assert_eq!(first(&format!("{made}update recent set no|"), 1), ["note"]);
    assert_eq!(at(&format!("{made}select r.| from pg_temp.recent r")), ["id", "note", "\"Big\""]);
    let offer = offer_with(&format!("{made}select r.| from recent r"), &schema(), false, Dialect::Postgres);
    let details: Vec<String> = offer.unwrap().items.into_iter().map(|i| i.detail).collect();
    assert_eq!(details, ["integer", "varchar(20)", "bigint"]);
}

#[test]
fn a_table_made_from_a_query_has_its_columns() {
    for made in [
        "create temporary table recent as select id, total as amount from orders where id > 1",
        "create table recent as (select id, total as amount from orders)",
        "create temp table if not exists recent on commit drop as select id, total amount from orders",
        "create temp table recent as with o as (select * from orders) select id, total as amount from o",
        "create or replace temp view recent as select id, total as amount from orders",
        "create table recent (id, amount) as select id, total from orders",
        "create view recent (id, amount) as select id, total from orders",
        "select id, total as amount into temp recent from orders",
        "select id, total as amount into recent from orders",
    ] {
        assert_eq!(at(&format!("{made};\nselect r.| from recent r")), ["id", "amount"], "{made}");
        assert_eq!(at(&format!("{made};\nselect * from rece|")), ["recent"], "{made}");
    }
    // One made from another made here.
    let two = "create temp table a as select id, total from orders; create temp table b as select * from a;";
    assert_eq!(at(&format!("{two} select b.| from b")), ["id", "total"]);
    // MySQL's own ways.
    let my = |text: &str| texts(offer_with(text, &schema(), false, Dialect::Mysql));
    for made in [
        "create temporary table recent select id, total from orders",
        "create temporary table recent (id int, total int)",
        "create temporary table recent (`id` int, total int, key total_key (total), index (id))",
    ] {
        assert_eq!(my(&format!("{made}; select r.| from recent r")), ["id", "total"], "{made}");
    }
    for made in ["create temporary table recent like orders", "create temporary table recent (like orders)"] {
        assert_eq!(my(&format!("{made}; select r.| from recent r")), ORDERS, "{made}");
    }
    assert_eq!(
        at("create temp table recent (like orders including all, note text); select r.| from recent r"),
        ["id", "customer_id", "total", "note"]
    );
    // A column can be called what an index is elsewhere.
    assert_eq!(at("create temp table kv (key text, value text); select k.| from kv k"), ["\"key\"", "value"]);
}

#[test]
fn a_table_made_in_the_tab_comes_and_goes_with_its_sql() {
    // A temporary one stands before the database's; another doesn't.
    let made = "table orders (mine integer); select o.| from orders o";
    assert_eq!(at(&format!("create temp {made}")), ["mine"]);
    assert_eq!(at(&format!("create {made}")), ORDERS);
    // The database's by its schema's name.
    assert_eq!(at("create temp table orders (mine int); select o.| from public.orders o"), ORDERS);
    // Once, in the list.
    assert_eq!(at("create temp table customers (mine int); select * from cust|"), ["customers"]);
    // Dropped, and made again as something else.
    assert!(at("create temp table a (x int); drop table a; select a.| from a").is_empty());
    let again = "create temp table a (x int); drop table if exists a; create temp table a (y int);";
    assert_eq!(at(&format!("{again} select a.| from a")), ["y"]);
    // From below too, unless one above has the name.
    assert_eq!(at("select a.| from a; create temp table a (x int)"), ["x"]);
    let both = "create temp table a (x int); select a.| from a; create temp table a (y int)";
    assert_eq!(at(both), ["x"]);
}

#[test]
fn a_table_made_from_one_not_read_yet_asks_for_it() {
    let made = "create temp table recent as select * from plans;";
    let wants = |text: &str| suggest(text, text.len(), &schema(), false, Dialect::Postgres).1;
    assert_eq!(wants(&format!("{made} select * from recent r where r.")).tables, ["plans"]);
    assert!(wants(&format!("{made} select * from orders o where o.")).tables.is_empty(), "not for another");
}

#[test]
fn a_temporary_table_that_ran_is_known_when_its_sql_is_gone() {
    let mut s = schema();
    let before = s.version();
    s.set_temporary(vec!["create temp table recent as select id, total from orders".into()]);
    assert!(s.version() > before);
    let at = |text: &str| texts(offer_with(text, &s, false, Dialect::Postgres));
    assert_eq!(at("select r.| from recent r"), ["id", "total"]);
    assert_eq!(at("select * from rec|"), ["recent"]);
    // What the tab says is newer.
    assert_eq!(at("create temp table recent (x int); select r.| from recent r"), ["x"]);
    // It outlasts a fresh list of tables, which it's never in.
    s.replace_tables(vec!["orders".into()], Vec::new());
    assert_eq!(texts(offer_with("select * from rec|", &s, false, Dialect::Postgres)), ["recent"]);
    s.set_temporary(Vec::new());
    assert!(texts(offer_with("select * from rec|", &s, false, Dialect::Postgres)).is_empty());
}

// ---- Types where a column is defined (23) ----

#[test]
fn a_column_s_type_in_create_and_alter_table() {
    let at = |text: &str, dialect| texts(offer_with(text, &schema(), false, dialect));
    for dialect in DIALECTS {
        // ClickHouse knows its own types in one case only.
        let (integer, capitals) = match dialect {
            Dialect::Clickhouse => ("Int64", "Int64"),
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => ("integer", "INTEGER"),
        };
        for text in [
            "create table t (id in|",
            "create table t (id integer primary key, n in|",
            "create temporary table if not exists s.t (id in|",
            "create table t (\"some id\" in|",
            "create table t (check_in in|, b text)",
            "alter table orders add n in|",
            "alter table orders add column n in|",
        ] {
            let offered = at(text, dialect);
            let ints = offered.iter().all(|t| t.to_lowercase().starts_with("in"));
            assert!(ints && offered.contains(&integer.to_owned()), "{dialect:?} {text}: {offered:?}");
        }
        assert!(at("CREATE TABLE t (id INT|", dialect).contains(&capitals.to_owned()), "in the case typed");
        // Where a new name goes, none of the database's, and no type.
        for text in ["create table t (or|", "alter table orders add column or|", "create table or|"] {
            assert!(at(text, dialect).is_empty(), "{dialect:?} {text}");
        }
        assert_eq!(at("create table t (id int, pri|", dialect), ["primary"], "{dialect:?}");
        assert_eq!(at("create table t (id int pri|", dialect), ["primary"], "{dialect:?}");
        assert_eq!(at("alter table orders add con|", dialect), ["constraint"], "{dialect:?}");
    }
    for (text, wanted, dialect) in [
        ("create table t (key numer|", "numeric", Dialect::Postgres),
        ("alter table orders alter column total type numer|", "numeric", Dialect::Postgres),
        ("alter table orders alter total set data type numer|", "numeric", Dialect::Postgres),
        ("alter table orders add a int, add b numer|", "numeric", Dialect::Postgres),
        ("alter table orders alter column total type hug|", "hugeint", Dialect::Duckdb),
        ("alter table orders modify total deci|", "decimal()", Dialect::Mysql),
        ("alter table orders modify column total deci|", "decimal()", Dialect::Mysql),
        ("alter table orders change total amount deci|", "decimal()", Dialect::Mysql),
        ("create table t (id int, name varch|", "varchar()", Dialect::Mysql),
        ("create table t (id int, name varch|", "varchar", Dialect::Postgres),
        ("select cast(total as deci|) from orders", "decimal", Dialect::Postgres),
        ("select cast(total as uns|) from orders", "unsigned", Dialect::Mysql),
        ("select total::nume| from orders", "numeric", Dialect::Postgres),
        ("select total::hug| from orders", "hugeint", Dialect::Duckdb),
        ("create table t (id UInt64, name lowc|", "LowCardinality()", Dialect::Clickhouse),
        ("create table t on cluster c (id UInt64, name lowc|", "LowCardinality()", Dialect::Clickhouse),
        ("alter table orders on cluster c add column name lowc|", "LowCardinality()", Dialect::Clickhouse),
        ("alter table orders modify column total deci|", "Decimal()", Dialect::Clickhouse),
        ("select total::lowc| from orders", "LowCardinality()", Dialect::Clickhouse),
    ] {
        assert_eq!(at(text, dialect), [wanted], "{dialect:?} {text}");
    }
    let every = texts(offer_with("create table t (id |", &schema(), true, Dialect::Postgres));
    assert_eq!(every[..3], ["text", "integer", "bigint"], "Ctrl+Space, the usual ones first");
}

#[test]
fn a_type_typed_in_full_is_left_alone() {
    let offer = offer_with("create table t (id int|", &schema(), false, Dialect::Postgres).unwrap();
    assert!(offer.whole && offer.items[0].text == "int", "{offer:?}");
    // The brackets a length goes in.
    let offer = offer_with("create table t (id varch|", &schema(), false, Dialect::Mysql).unwrap();
    assert_eq!(offer.items[0].caret, Some("varchar(".len()));
}

#[test]
fn a_definition_s_other_places() {
    // The table altered, and the one a key points at.
    assert_eq!(first("alter table orders alter column cus|", 1), ["customer_id"]);
    assert_eq!(first("alter table orders drop column tot|", 1), ["total"]);
    assert_eq!(first("alter table orders rename column tot|", 1), ["total"]);
    assert_eq!(at("create table t (c int references cus|"), ["customers"]);
    assert_eq!(at("create table t (c int references customers (em|"), ["email"]);
    // The columns written so far.
    assert_eq!(first("create table t (price int, check (pri|", 1), ["price"]);
    assert_eq!(first("create table t (price int, primary key (pri|", 1), ["price"]);
    assert_eq!(first("create table t (price int default no|", 1), ["now()"], "a value");
    // After it.
    assert_eq!(at("alter table orders re|"), ["rename"]);
    assert_eq!(first("create table t as sel|", 1), ["select"]);
    assert_eq!(at("create table t as select * from cus|"), ["customers"]);
    // Not the names of what's made; one that's replaced may be meant.
    assert!(at("create view cus|").is_empty() && at("create index cus|").is_empty());
    assert_eq!(at("create or replace view cus|"), ["customers"]);
    assert_eq!(at("drop table cus|"), ["customers"]);
}

// ---- Words that are keywords in their place (24) ----

#[test]
fn keywords_that_are_only_so_in_their_place_are_offered_there() {
    use Dialect::{Clickhouse, Duckdb, Mysql, Postgres, Sqlite};
    for (text, wanted, dialects) in [
        ("create func|", "function", &[Postgres, Mysql, Duckdb, Clickhouse][..]),
        ("create or replace func|", "function", &[Postgres, Mysql, Duckdb, Clickhouse]),
        ("drop trig|", "trigger", &[Postgres, Mysql, Sqlite]),
        ("create tempo|", "temporary", &DIALECTS),
        ("create mat|", "materialized", &[Postgres, Clickhouse]),
        ("refresh mat|", "materialized", &[Postgres]),
        ("create function f() returns int lang|", "language", &[Postgres, Mysql]),
        ("create trigger t bef|", "before", &[Postgres, Mysql, Sqlite]),
        ("create trigger t before insert on orders for ea|", "each", &[Postgres, Mysql, Sqlite]),
        ("select count(*) filt|", "filter", &[Postgres, Sqlite, Duckdb, Clickhouse]),
        ("select now() - inter|", "interval", &[Postgres, Mysql, Duckdb, Clickhouse]),
        ("insert into orders (id) values (1) on conf|", "conflict", &[Postgres, Sqlite, Duckdb]),
        ("insert into orders (id) values (1) on conflict do noth|", "nothing", &[Postgres, Sqlite, Duckdb]),
        ("insert into orders (id) values (1) on dup|", "duplicate", &[Mysql]),
        ("create table t (id int auto_|", "auto_increment", &[Mysql]),
        ("create table t (id integer primary key auto|", "autoincrement", &[Sqlite]),
        ("create table t (id int gener|", "generated", &[Postgres, Mysql, Sqlite, Duckdb]),
        ("create table t (id int) eng|", "engine", &[Mysql, Clickhouse]),
        ("create table t on cluster c (id int) eng|", "engine", &[Mysql, Clickhouse]),
        ("create table t on clu|", "cluster", &[Clickhouse]),
        ("alter table orders mod|", "modify", &[Mysql, Clickhouse]),
        ("alter table orders alter column total ty|", "type", &[Postgres, Duckdb]),
        ("vac|", "vacuum", &[Postgres, Sqlite, Duckdb]),
        ("prag|", "pragma", &[Sqlite, Duckdb]),
        ("savep|", "savepoint", &[Postgres, Mysql, Sqlite]),
        ("select * from orders where id = 1 qual|", "qualify", &[Duckdb, Clickhouse]),
        ("select * from orders o fin|", "final", &[Clickhouse]),
        ("select * from orders o prew|", "prewhere", &[Clickhouse]),
        ("select * from orders where id = 1 sett|", "settings", &[Clickhouse]),
        ("select * from orders order by id coll|", "collate", &DIALECTS),
        ("select sum(id) over (order by id rows between unb|", "unbounded", &DIALECTS),
        ("select sum(id) over (order by id rows unbounded prec|", "preceding", &DIALECTS),
        ("select * from orders for update ski|", "skip", &[Postgres, Mysql]),
        ("begin transaction iso|", "isolation", &[Postgres]),
    ] {
        for dialect in DIALECTS {
            let offered = texts(offer_with(text, &schema(), false, dialect));
            let has = offered.contains(&wanted.to_owned());
            assert_eq!(has, dialects.contains(&dialect), "{dialect:?} {text}: {offered:?}");
        }
    }
    // Not where it isn't one.
    for text in
        ["select filt| from orders", "select * from func|", "select lang|", "select * from orders where typ|"]
    {
        let offer = offer_with(text, &schema(), false, Dialect::Postgres);
        let keywords = offer.iter().flat_map(|o| &o.items).filter(|i| i.kind == SuggestionKind::Keyword);
        assert_eq!(keywords.count(), 0, "{text}: {:?}", at(text));
    }
}

#[test]
fn a_placed_keyword_typed_in_full_is_left_alone() {
    for (text, dialect) in [
        ("create function|", Dialect::Postgres),
        ("select count(*) filter|", Dialect::Postgres),
        ("create table t (id int auto_increment|", Dialect::Mysql),
        ("insert into orders (id) values (1) on conflict|", Dialect::Sqlite),
    ] {
        // Offered nothing more, or itself on top.
        let offer = offer_with(text, &schema(), false, dialect);
        assert!(offer.as_ref().is_none_or(|o| o.whole), "{text}: {offer:?}");
    }
    // The usual ones still come first.
    let f = at("select count(*) f|");
    let place = |word: &str| f.iter().position(|i| i == word).unwrap();
    assert!(place("from") < place("filter") && place("filter") < place("floor()"), "{f:?}");
    assert_eq!(first("select id from orders where id > 1 and cu|", 1), ["customer_id"]);
    assert_eq!(at("create t|")[0], "table");
}

/// SQL is asked about at every step of its being typed, so half of anything has to be fine.
#[test]
fn nothing_half_written_is_too_much() {
    let whole = [
        "create temp table if not exists s.t (id int primary key, n varchar(20) not null default 'x', check (n > 1)) as select * from orders;",
        "create or replace function f(a int) returns setof int language sql as $$ select 1 $$; select x.y.z.id from a.b.c.d x(p, q)",
        "alter table only shop.orders add column if not exists n numeric(12, 2), alter column total set data type text using total::text, rename to t",
        "with recursive a (x, y) as materialized (select 1, 2 union all select x, y from a), b as (select a.*, c.* from a, c) select * from a join b using (x)",
        "insert into t as x (a, b) values (1, 2), (3, 4) as new(m, n) on conflict (a) do update set a = excluded.a, b = new.m where t.a > 1 returning *",
        "select (select max(x.id) from lateral (select id from orders) x), extract(year from o.at) from only orders as o, unnest(a) u(v) where ((a))",
        "select 'a''b', \"c\"\"d\", `e`, [f], $1, 1.5e3 -- done\n/* more */ into temp t from orders) ) union ( select )",
        "drop table if exists a, \"b\".c; create table like x (like orders); create temp view v as (select 1 as one); merge into t using s on",
        "create table é (ü int); select é.ü from é, 日本 where 日本.名 = 1",
        ". , ( ) as as from from . join ) ( , with with create alter drop table",
    ];
    for dialect in DIALECTS {
        for text in whole {
            let ends = (0..=text.len()).filter(|i| text.is_char_boundary(*i));
            for at in ends {
                for forced in [false, true] {
                    // As it's typed, and in the middle of the rest.
                    suggest(&text[..at], at, &linked(), forced, dialect);
                    suggest(text, at, &linked(), forced, dialect);
                }
                let part = &text[..at];
                let tokens = placed::with_placed(part, sql::script_tokens(part, dialect), dialect);
                assert_eq!(tokens.len(), sql::script_tokens(part, dialect).len());
            }
        }
    }
}

// ---- Names found by more than their start ----

/// Where one of the database's own functions could go, and nowhere else, until they're read.
#[test]
fn own_functions_are_waited_for_where_one_can_go() {
    let tables = vec!["orders".to_owned(), "billing.invoices".to_owned()];
    let named = vec![("public".into(), "orders".into()), ("billing".into(), "invoices".into())];
    let mut s = SchemaIndex::new(tables).with_schemas(named);
    let waits =
        |text: &str, s: &SchemaIndex| suggest(text, text.len(), s, false, Dialect::Postgres).1.functions;
    let can =
        ["select zz", "select * from orders where zz", "select billing.", "select billing.n", "call cl"];
    let cannot = [
        "select ",
        "select 1",
        "select 'zz",
        "select * from zz",
        "select * from billing.n",
        "select * from orders o where o.zz",
        "create table zz",
        "select total as zz",
    ];
    for text in can {
        assert!(waits(text, &s), "{text}");
    }
    for text in cannot {
        assert!(!waits(text, &s), "{text}");
    }
    assert_eq!(s.routines(), None);
    // Read, and there are none. What's read stays so while the tables are read again.
    let version = s.version();
    s.set_routines(Vec::new());
    assert_ne!(s.version(), version, "what waited looks again");
    s.replace_tables(vec!["orders".into()], vec![("billing".into(), "invoices".into())]);
    assert_eq!(s.routines(), Some(&[][..]));
    for text in can {
        assert!(!waits(text, &s), "{text}");
    }
}

/// Until the list of tables is read, any name could be one's or a schema's.
#[test]
fn the_list_of_tables_is_waited_for_till_it_s_read() {
    let waits = |text: &str, s: &SchemaIndex| {
        let (offer, needs) = suggest(text, text.len(), s, false, Dialect::Postgres);
        (offer.is_some(), needs.list)
    };
    let typed = [
        "select * from ",
        "select * from ord",
        "select billing.inv",
        "select * from orders wh",
        "update ord",
    ];
    let mut s = SchemaIndex::default();
    for text in typed {
        assert_eq!(waits(text, &s), (false, true), "{text}");
    }
    // The functions are another list.
    s.set_routines(Vec::new());
    assert_eq!(waits("select * from ord", &s), (false, true));
    let version = s.version();
    s.replace_tables(
        vec!["orders".into(), "billing.invoices".into()],
        vec![("public".into(), "orders".into()), ("billing".into(), "invoices".into())],
    );
    assert_ne!(s.version(), version, "what waited looks again");
    for text in typed {
        assert_eq!(waits(text, &s), (true, false), "{text}");
    }
    // There may be none to read, and then there's nothing to wait for.
    s.replace_tables(Vec::new(), Vec::new());
    assert_eq!(waits("select * from ord", &s), (false, false));
    // Lost, they're waited for again. The functions stay read.
    s.forget_tables();
    assert_eq!(waits("select * from ord", &s), (false, true));
    assert!(s.routines().is_some());
}

/// A shop whose names have words in them, and what its definitions say.
fn shop() -> SchemaIndex {
    let mut s = linked();
    let named = |names: &[&str]| -> Vec<(String, String)> {
        names.iter().map(|n| ((*n).to_owned(), "text".to_owned())).collect()
    };
    s.set_columns("orders", named(&["id", "customer_id", "total", "status"]));
    s.set_columns("customers", named(&["id", "email", "name", "manager_id", "status"]));
    let values = |column: &str, values: &[&str]| {
        vec![(column.to_owned(), values.iter().map(|v| (*v).to_owned()).collect())]
    };
    s.set_values("orders", values("Status", &["new", "paid", "in progress", "it's"]));
    s.set_values("customers", values("status", &["active", "gone"]));
    s.set_values("order_items", Vec::new());
    s.set_values("plans", Vec::new());
    s.set_routines(vec![
        Routine {
            label: "price_with_tax".into(),
            schema: "public".into(),
            name: "price_with_tax".into(),
            procedure: false,
        },
        Routine {
            label: "billing.net_price".into(),
            schema: "billing".into(),
            name: "net_price".into(),
            procedure: false,
        },
        Routine {
            label: "billing.close_month".into(),
            schema: "billing".into(),
            name: "close_month".into(),
            procedure: true,
        },
    ]);
    s
}

fn offer_in(text: &str, dialect: Dialect) -> Option<Offer> {
    offer_with(text, &shop(), false, dialect)
}

/// What's offered in the shop at the `|`.
fn shows(text: &str) -> Vec<String> {
    texts(offer_in(text, Dialect::Postgres))
}

#[test]
fn a_table_is_found_by_any_word_of_its_name() {
    for dialect in DIALECTS {
        for (typed, found) in [
            ("items", "order_items"),
            ("oi", "order_items"),
            ("ordit", "order_items"),
            ("cstmr", "customers"),
            ("inv", "billing.invoices"),
        ] {
            let offered = texts(offer_in(&format!("select * from {typed}|"), dialect));
            assert_eq!(offered, [found], "{dialect:?} {typed}");
        }
        assert!(offer_in("select * from xyz|", dialect).is_none(), "{dialect:?}");
    }
    // Those that begin with it are still first, and in the order they were.
    assert_eq!(shows("select * from ord|"), ["orders", "order_items"]);
    assert_eq!(shows("select * from or|"), ["orders", "order_items"]);
    // A letter is in nearly every name.
    assert!(shows("select * from i|").is_empty());
}

#[test]
fn a_column_a_function_and_a_joined_table_are_too() {
    assert_eq!(shows("select o.stat| from orders o"), ["status"]);
    assert_eq!(shows("select c.mana| from customers c"), ["manager_id"]);
    assert_eq!(shows("select o.cust| from orders o"), ["customer_id"]);
    assert_eq!(shows("select c.gerid| from customers c"), Vec::<String>::new());
    assert_eq!(shows("insert into customers (mngr|"), ["manager_id"]);
    assert_eq!(shows("select trunc| from orders")[..2], ["trunc()", "truncate"]);
    assert!(shows("select trunc| from orders").contains(&"date_trunc()".to_owned()));
    assert_eq!(shows("select * from orders o join items|")[0], "order_items oi ON oi.order_id = o.id");
}

/// Where a word can be one that nothing here knows, Enter mustn't turn it into another.
#[test]
fn a_word_that_may_be_new_is_only_offered_what_begins_with_it() {
    for text in [
        // A unit, an alias, a value's end.
        "select now() - interval 1 mail|",
        "select o.total mail| from orders o",
        "select * from orders where id = 1 tems|",
        "tems|",
        // Given from outside.
        "select * from orders where id = :tems|",
        "select * from orders where id = @tems|",
        // Written elsewhere in it, so it's all there.
        "select count(*) as mail from customers order by mail|",
        "select count(*) mail from customers order by mail|",
        "with items as (select 1 as one) select * from order_items join items|",
    ] {
        for dialect in DIALECTS {
            let offer = offer_in(text, dialect);
            let offered = texts(offer.clone());
            assert!(
                !offered.iter().any(|t| t.contains("email") || t.contains("order_items")),
                "{dialect:?} {text}: {offered:?}"
            );
        }
    }
    // A number is one.
    assert!(shows("select * from orders limit 10|").is_empty());
}

/// Longer lists of functions mustn't bury what comes there.
#[test]
fn after_a_value_keywords_come_first() {
    for dialect in DIALECTS {
        for (text, keyword) in [
            ("select * from orders order by id de|", "desc"),
            ("select * from orders where id = 1 an|", "and"),
            ("select * from orders where total > 1 li|", "like"),
            ("select * from orders where total > 1 un|", "union"),
            ("select * from orders where total is nu|", "null"),
            ("upd|", "update"),
            ("insert into orders (id) values (1) ret|", "returning"),
        ] {
            assert_eq!(texts(offer_in(text, dialect))[0], keyword, "{dialect:?} {text}");
        }
        // And where a value does, those every database has.
        let offered = texts(offer_in("select * from orders where id = co|", dialect));
        assert_eq!(offered[..2], ["coalesce()", "count()"], "{dialect:?}");
    }
    // A function of its own isn't likelier than a column that begins like it.
    let mut s = shop();
    s.set_columns("orders", vec![("user_id".into(), "int".into()), ("year_made".into(), "int".into())]);
    for (typed, column) in [("user", "user_id"), ("year", "year_made")] {
        let text = format!("select {typed}| from orders");
        assert_eq!(texts(offer_with(&text, &s, false, Dialect::Mysql))[0], column);
    }
}

// ---- A column that two tables have ----

#[test]
fn a_column_two_tables_have_is_offered_with_each_one_s_name() {
    let from = "from orders o join customers c on c.id = o.customer_id";
    for dialect in DIALECTS {
        let shows = |text: &str| texts(offer_in(text, dialect));
        assert_eq!(shows(&format!("select st| {from}"))[..2], ["o.status", "c.status"], "{dialect:?}");
        assert_eq!(shows(&format!("select * {from} where st|"))[..2], ["o.status", "c.status"]);
        // One that only one of them has is as it was.
        assert_eq!(shows(&format!("select tot| {from}"))[0], "total", "{dialect:?}");
        assert_eq!(shows(&format!("select ema| {from}"))[0], "email", "{dialect:?}");
        // By the table's own name, with none other.
        let plain = "from orders join customers on true";
        assert_eq!(shows(&format!("select st| {plain}"))[..2], ["orders.status", "customers.status"]);
        assert_eq!(shows("select st| from orders"), shows("select st| from orders o"), "{dialect:?}");
    }
    let offer = offer_in(&format!("select st| {from}"), Dialect::Postgres).unwrap();
    assert_eq!((offer.items[0].detail.as_str(), offer.items[1].detail.as_str()), ("orders", "customers"));
    let quoted = "select st| from orders \"O\" join public.customers on true";
    assert_eq!(shows(quoted)[..2], ["\"O\".status", "public.customers.status"]);
}

/// Enter leaves it alone, as any word typed in full.
#[test]
fn one_typed_in_full_is_all_there() {
    let offer = offer_in("select id| from orders o join customers c on true", Dialect::Postgres).unwrap();
    assert!(offer.whole);
    assert_eq!(offer.items[0].detail, "orders, customers");
    assert_eq!(texts(Some(offer)), ["id", "o.id", "c.id"]);
}

#[test]
fn a_column_that_joins_two_tables_is_one() {
    for dialect in DIALECTS {
        let first = |text: &str| texts(offer_in(text, dialect))[0].clone();
        assert_eq!(first("select * from orders join customers using (id) where i|"), "id");
        assert_eq!(first("select * from orders o join customers c using (id) where st|"), "o.status");
        assert_eq!(first("select * from orders o join customers c using (id, status) where st|"), "status");
        assert_eq!(first("select * from orders natural join customers where st|"), "status", "{dialect:?}");
        assert_eq!(first("select * from orders o join customers c using (st|"), "status", "{dialect:?}");
    }
}

#[test]
fn the_nearest_query_s_column_is_the_plain_one() {
    let inside = "select * from orders o where exists (select 1 from customers where st|)";
    assert_eq!(shows(inside)[..2], ["status", "o.status"]);
    // A subquery with no name has none to put before it.
    let nameless = "select st| from orders, (select status from customers)";
    assert_eq!(shows(nameless)[..2], ["orders.status", "status"]);
}

#[test]
fn what_a_statement_sets_is_its_own_table_s() {
    for dialect in [Dialect::Postgres, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse] {
        let shows = |text: &str| texts(offer_in(text, dialect));
        for set in
            ["set st|", "set total = 1, st|", "set total = case when 1 = 1 then 2 end, st|", "set (id, st|)"]
        {
            let text = format!("update orders o {set} from customers c");
            assert_eq!(shows(&text)[0], "status", "{dialect:?} {text}");
            assert!(!shows(&text).contains(&"c.status".to_owned()), "{dialect:?} {text}");
        }
        for set in
            ["set total = st|", "set total = coalesce(1, st|)", "set total = 1 from customers c where st|"]
        {
            let text = format!("update orders o {set} from customers c");
            assert_eq!(shows(&text)[..2], ["o.status", "c.status"], "{dialect:?} {text}");
        }
    }
    // MySQL's can set the columns of several.
    let my = offer_in("update orders o join customers c on true set st|", Dialect::Mysql);
    assert_eq!(texts(my)[..2], ["o.status", "c.status"]);
    // The table inserted into isn't one its SELECT reads.
    assert_eq!(shows("insert into customers (id) select st| from orders")[0], "status");
    assert_eq!(shows("insert into customers (id) select ema| from orders")[0], "email");
}

/// PostgreSQL asks which of the two rows a plain name is, and MySQL where the new one has a name:
/// tests/every_database.rs asks each.
#[test]
fn an_upsert_s_columns_are_the_row_s_that_s_there_and_the_new_one_s() {
    let upsert = "insert into orders (id) select id from customers on conflict (id) do update set";
    let postgres = |text: String| texts(offer_in(&text, Dialect::Postgres));
    assert_eq!(postgres(format!("{upsert} tot|"))[0], "total");
    assert_eq!(postgres(format!("{upsert} total = tot|"))[..2], ["orders.total", "excluded.total"]);
    assert_eq!(postgres(format!("{upsert} total = 1 where st|"))[..2], ["orders.status", "excluded.status"]);
    let new = offer_in(&format!("{upsert} total = tot|"), Dialect::Postgres).unwrap();
    assert_eq!(new.items[1].detail, "new row");
    // These read it as the row that's there.
    for dialect in [Dialect::Sqlite, Dialect::Duckdb] {
        let first = |text: &str| texts(offer_in(text, dialect))[0].clone();
        assert_eq!(first(&format!("{upsert} tot|")), "total", "{dialect:?}");
        assert_eq!(first(&format!("{upsert} total = tot|")), "total", "{dialect:?}");
        assert_eq!(first("insert into orders (id) values (1) on conflict (st|"), "status", "{dialect:?}");
    }
    let my = |text: &str| texts(offer_in(text, Dialect::Mysql));
    let insert = "insert into orders (id) values (1)";
    assert_eq!(my(&format!("{insert} on duplicate key update total = tot|"))[0], "total");
    let named = my(&format!("{insert} as new on duplicate key update total = tot|"));
    assert_eq!(named[..2], ["orders.total", "new.total"]);
    let selected = "insert into orders (id) select id from customers on duplicate key update";
    assert_eq!(my(&format!("{selected} st|"))[0], "status");
    assert_eq!(my(&format!("{selected} total = st|"))[..2], ["orders.status", "customers.status"]);
}

// ---- The values a column can have ----

const STATUSES: [&str; 4] = ["'new'", "'paid'", "'in progress'", "'it''s'"];

#[test]
fn a_column_s_values_are_offered_where_it_s_compared() {
    for dialect in DIALECTS {
        for text in [
            "select * from orders where status = |",
            "select * from orders where status=|",
            "select * from orders where status <> |",
            "select * from orders o where o.STATUS != | and o.id = 1",
            "select * from orders where status in (|)",
            "select * from orders where status not in ('new', |)",
            "select * from orders where status = |\norder by id",
            "select case when status = | then 1 end from orders",
            "update orders set status = |",
            "update orders set total = 1, status = | where id = 1",
            "select * from orders o join customers c on true where o.status = |",
        ] {
            let offer = offer_in(text, dialect).unwrap_or_else(|| panic!("{dialect:?} {text}"));
            assert!(offer.unchosen, "{dialect:?} {text}: Enter is still a new line");
            assert_eq!(offer.items[0].kind, SuggestionKind::Value);
            assert_eq!(offer.items[0].detail.to_lowercase(), "status");
            assert_eq!(texts(Some(offer)), STATUSES, "{dialect:?} {text}");
        }
        // Asked for, they're over all that can come there.
        let asked = offer_with("select * from orders where status = |", &shop(), true, dialect).unwrap();
        assert!(!asked.unchosen);
        assert_eq!(texts(Some(asked))[..4], STATUSES, "{dialect:?}");
        // As one's typed, without its quotes.
        assert_eq!(texts(offer_in("select * from orders where status = pa|", dialect))[0], "'paid'");
        assert_eq!(texts(offer_in("select * from orders where status = prog|", dialect))[0], "'in progress'");
    }
}

#[test]
fn and_in_its_quotes() {
    for dialect in DIALECTS {
        for (text, offered, replaced) in [
            ("select * from orders where status = '|", &STATUSES[..], "'"),
            ("select * from orders where status = '|'", &STATUSES, "''"),
            ("select * from orders where status = 'p|'", &STATUSES[1..2], "'p'"),
            ("select * from orders where status = 'p| and id = 1", &STATUSES[1..2], "'p"),
            ("select * from orders where status = 'in p|'", &STATUSES[2..3], "'in p'"),
            ("select * from orders where status in ('new', '|')", &STATUSES, "''"),
            ("update orders set status = 'n|", &STATUSES[..1], "'n"),
        ] {
            let offer = offer_in(text, dialect).unwrap_or_else(|| panic!("{dialect:?} {text}"));
            assert_eq!(&text.replace('|', "")[offer.replace.clone()], replaced, "{dialect:?} {text}");
            assert_eq!(texts(Some(offer)), offered, "{dialect:?} {text}");
        }
        // All there, and none of them.
        assert!(offer_in("select * from orders where status = 'paid|'", dialect).is_none());
        assert!(offer_in("select * from orders where status = 'xyz|'", dialect).is_none());
        assert!(offer_in("select * from orders where status = 'paid'|", dialect).is_none());
    }
}

#[test]
fn values_are_offered_only_where_they_re_all_there_are() {
    for dialect in DIALECTS {
        for text in [
            // Already there, or not equal to one of them.
            "select * from orders where status = | 'new'",
            "select * from orders where status = |other",
            "select * from orders where status > |",
            "select * from orders where lower(status) = |",
            // No list of its own, and two that aren't the same.
            "select * from orders where total = |",
            "select * from orders, customers where status = |",
            "select * from (select status from customers) x where status = |",
            "select * from nowhere where status = |",
            "insert into orders (status) values (|",
            // A comment, a name in quotes.
            "select * from orders where status = -- '|",
            "select * from orders where status = \"|",
        ] {
            let offer = offer_in(text, dialect);
            let values = offer.iter().flat_map(|o| &o.items).filter(|i| i.kind == SuggestionKind::Value);
            assert_eq!(values.count(), 0, "{dialect:?} {text}");
        }
    }
    // A string anywhere else is the writer's own.
    for text in ["select 'pa|' from orders", "select * from orders where total = 'pa|'"] {
        assert!(shows(text).is_empty(), "{text}");
    }
}

#[test]
fn a_type_can_say_them_itself() {
    let mut s = SchemaIndex::new(vec!["t".into()]);
    for (dialect, type_name) in [
        (Dialect::Mysql, "enum('a','b\\\\c')"),
        (Dialect::Clickhouse, "Nullable(Enum8('a' = 1, 'b\\\\c' = 2))"),
        (Dialect::Duckdb, "ENUM('a', 'b\\c')"),
    ] {
        s.set_columns("t", vec![("kind".into(), type_name.into())]);
        let offered = texts(offer_with("select * from t where kind = |", &s, false, dialect));
        let second = if dialect == Dialect::Duckdb { "'b\\c'" } else { "'b\\\\c'" };
        assert_eq!(offered, ["'a'", second], "{dialect:?}");
        // Through a query that only passes it on.
        let through = "with x as (select kind as k from t) select * from x where k = |";
        assert_eq!(texts(offer_with(through, &s, false, dialect)), ["'a'", second], "{dialect:?}");
    }
}

/// They come with the table's definition, after its columns: it's asked for, and the offer
/// comes when it's there.
#[test]
fn a_definition_not_read_yet_is_asked_for() {
    let mut s = schema();
    s.set_columns("orders", vec![("id".into(), "integer".into()), ("status".into(), "text".into())]);
    for text in ["select * from orders where status = ", "select * from orders where status = '"] {
        let look = |s: &SchemaIndex| suggest(text, text.len(), s, false, Dialect::Postgres);
        let (offer, needs) = look(&s);
        assert_eq!((offer, needs.tables), (None, vec!["orders".to_owned()]), "{text}");
    }
    let before = s.version();
    s.set_values("orders", vec![("status".into(), vec!["new".into()])]);
    assert_ne!(s.version(), before);
    let text = "select * from orders where status = ";
    let (offer, needs) = suggest(text, text.len(), &s, false, Dialect::Postgres);
    assert_eq!((texts(offer), needs), (vec!["'new'".to_owned()], Needs::default()));
}

// ---- Functions ----

#[test]
fn a_function_says_what_it_takes() {
    for (dialect, typed, name, takes) in [
        (Dialect::Postgres, "date_tr", "date_trunc()", "field, timestamp"),
        (Dialect::Postgres, "percentile_c", "percentile_cont()", "(fraction) within group (order by value)"),
        (Dialect::Mysql, "date_f", "date_format()", "date, format"),
        (Dialect::Sqlite, "strf", "strftime()", "format, date, modifier, …"),
        (Dialect::Duckdb, "strf", "strftime()", "timestamp, format"),
        (Dialect::Clickhouse, "toStartOfI", "toStartOfInterval()", "datetime, interval"),
        (Dialect::Postgres, "gen_r", "gen_random_uuid()", "function"),
        (Dialect::Postgres, "row_n", "row_number()", "window"),
    ] {
        let offer = offer_in(&format!("select {typed}| from orders"), dialect).unwrap();
        assert_eq!((offer.items[0].text.as_str(), offer.items[0].detail.as_str()), (name, takes));
        assert_eq!(offer.items[0].caret, Some(name.len() - 1), "{name}");
    }
}

#[test]
fn the_database_s_own_functions_are_offered_where_a_value_goes() {
    assert_eq!(shows("select price| from orders"), ["price_with_tax()", "billing.net_price()"]);
    let offer = offer_in("select pri|(1) from orders", Dialect::Postgres).unwrap();
    assert_eq!(offer.items[0].text, "price_with_tax", "the bracket's there already");
    assert_eq!(offer.items[0].detail, "this database");
    // After its schema, with that schema's tables, and not where only a table can come.
    assert_eq!(shows("select billing.n| from orders"), ["net_price()"]);
    assert_eq!(shows("select billing.| from orders"), ["invoices", "refunds", "net_price()"]);
    assert_eq!(shows("select * from billing.|"), ["invoices", "refunds"]);
    assert!(shows("select * from price|").is_empty());
    // A procedure is only called.
    assert_eq!(shows("call clo|"), ["billing.close_month()"]);
    assert_eq!(shows("call billing.|"), ["close_month()"]);
    assert!(!shows("select close| from orders").iter().any(|t| t.contains("close_month")));
}

#[test]
fn own_functions_are_kept_while_the_tables_are_read_again() {
    let mut s = shop();
    let version = s.version();
    s.replace_tables(vec!["orders".into()], vec![]);
    assert_ne!(s.version(), version);
    assert_eq!(texts(offer_with("select price_|", &s, false, Dialect::Postgres))[0], "price_with_tax()");
    // Two that differ only in what they take are written alike.
    let one = |label: &str| Routine {
        label: label.into(),
        schema: "public".into(),
        name: label.into(),
        procedure: false,
    };
    s.set_routines(vec![one("twice"), one("twice")]);
    assert_eq!(texts(offer_with("select twi|", &s, false, Dialect::Postgres)), ["twice()"]);
    let version = s.version();
    s.set_routines(vec![one("twice"), one("twice")]);
    assert_eq!(s.version(), version, "nothing's new");
}

// ---- A JOIN's condition ----

#[test]
fn after_on_comes_what_joins_the_two() {
    for dialect in DIALECTS {
        for (text, on) in [
            ("select * from orders o join customers c on |", "c.id = o.customer_id"),
            ("select * from customers c left join orders o on |", "o.customer_id = c.id"),
            ("select * from orders join customers on |", "customers.id = orders.customer_id"),
            ("select * from orders as o join public.customers as c on |", "c.id = o.customer_id"),
            ("select * from orders o join customers c on |\nwhere o.id = 1", "c.id = o.customer_id"),
            ("select * from orders o join customers c on | join plans p on true", "c.id = o.customer_id"),
            (
                "select * from orders o join order_items i on i.order_id = o.id join customers c on |",
                "c.id = o.customer_id",
            ),
        ] {
            let offer = offer_in(text, dialect).unwrap_or_else(|| panic!("{dialect:?} {text}"));
            assert!(offer.unchosen && offer.items[0].kind == SuggestionKind::Join, "{text}");
            assert_eq!(texts(Some(offer)), [on], "{dialect:?} {text}");
        }
        let typed = texts(offer_in("select * from orders o join customers c on c|", dialect));
        assert_eq!(typed[0], "c.id = o.customer_id", "{dialect:?}");
    }
    // Both ways, for a key to its own table.
    let itself = shows("select * from customers c join customers m on |");
    assert_eq!(itself, ["m.id = c.manager_id", "m.manager_id = c.id"]);
}

#[test]
fn nothing_is_offered_after_an_on_that_joins_nothing_known() {
    for text in [
        "select * from orders o join plans p on |",
        "select * from orders o join customers c on | c.id = 1",
        "select * from orders o join customers c on c.id = |",
        "select * from orders o join customers c on true and |",
        "select * from orders o join (select id from customers) c on |",
        "create index i on |",
        "select distinct on |",
        "insert into orders (id) values (1) on |",
        "on |",
    ] {
        assert!(shows(text).is_empty(), "{text}: {:?}", shows(text));
    }
    // Its keys come with its definition.
    let text = "select * from orders o join customers c on ";
    let (_, needs) = suggest(text, text.len(), &schema(), false, Dialect::Postgres);
    assert_eq!(needs.tables, ["customers"]);
}

/// `join c` was offered `customers c2`: the `c` it's a part of took the name.
#[test]
fn the_table_being_typed_takes_no_name() {
    assert_eq!(shows("select * from orders o join c|")[0], "customers c ON c.id = o.customer_id");
    assert_eq!(shows("select * from customers c join o|")[0], "orders o ON o.customer_id = c.id");
    assert_eq!(shows("select * from customers join oi|"), ["order_items"], "which nothing links it with");
    // Nor is it one to join with.
    let whole = shows("select * from orders o join customers|");
    assert_eq!(whole, ["customers c ON c.id = o.customer_id", "customers"]);
    // One that's there does.
    assert_eq!(shows("select * from orders c join cu|")[0], "customers c2 ON c2.id = c.customer_id");
}

// ---- A SELECT that hasn't come to its FROM ----

#[test]
fn every_table_s_columns_before_there_s_a_from() {
    for dialect in DIALECTS {
        let shows = |text: &str| texts(offer_in(text, dialect));
        assert_eq!(shows("select ema|")[0], "email", "{dialect:?}");
        assert_eq!(shows("select id, tot|")[0], "total", "{dialect:?}");
        assert_eq!(shows("select max(tot|")[0], "total", "{dialect:?}");
        assert_eq!(shows("select * from orders where id in (select sk|")[0], "sku", "{dialect:?}");
        assert_eq!(shows("insert into plans select ema|")[0], "email", "{dialect:?}");
        // What a SELECT most often begins with is still over them.
        assert_eq!(shows("select cou|")[0], "count()", "{dialect:?}");
        assert_eq!(shows("select dis|")[0], "distinct", "{dialect:?}");
        // Not once it says which, nor in what isn't one.
        assert!(!shows("select ema| from orders").contains(&"email".to_owned()), "{dialect:?}");
        assert!(!shows("update orders set total = ema|").contains(&"email".to_owned()), "{dialect:?}");
        assert!(!shows("ema|").contains(&"email".to_owned()), "{dialect:?}");
    }
    let detail = |text: &str| offer_in(text, Dialect::Postgres).unwrap().items[0].detail.clone();
    assert_eq!(detail("select ema|"), "customers");
    assert_eq!(detail("select custo|"), "orders");
    assert_eq!(detail("select statu|"), "customers and 1 more");
    // WITH's own are the likeliest.
    let with = "with t as (select id, email as mail from customers) select mai|";
    assert_eq!(shows(with)[0], "mail");
}

#[test]
fn they_re_asked_for_once_and_a_table_that_s_named_is_still_read() {
    let mut s = SchemaIndex::new(vec!["orders".into(), "customers".into()]);
    s.set_routines(Vec::new());
    let needs = |text: &str, s: &SchemaIndex| suggest(text, text.len(), s, false, Dialect::Postgres).1;
    assert_eq!(needs("select to", &s), Needs { all: true, ..Needs::default() });
    assert_eq!(needs("select ", &s), Needs::default(), "not before a letter's typed");
    assert_eq!(needs("select 1", &s), Needs::default());
    assert_eq!(needs("select * from orders where to", &s).tables, ["orders"]);
    let columns = |names: &[&str]| names.iter().map(|n| ((*n).to_owned(), "int".to_owned())).collect();
    s.set_columns("customers", columns(&["id", "read"]));
    s.suppose_columns(vec![("orders".into(), columns(&["total"])), ("customers".into(), columns(&["old"]))]);
    assert_eq!(needs("select to", &s), Needs::default());
    assert_eq!(texts(offer_with("select tot|", &s, false, Dialect::Postgres))[0], "total");
    // What was read stays.
    assert_eq!(
        texts(offer_with("select c.| from customers c", &s, false, Dialect::Postgres)),
        ["id", "read"]
    );
    // Named, its columns are there at once, and it's asked about all the same.
    assert_eq!(texts(offer_with("select o.| from orders o", &s, false, Dialect::Postgres)), ["total"]);
    assert_eq!(needs("select * from orders o where o.", &s).tables, ["orders"]);
    s.set_columns("orders", columns(&["total", "id"]));
    assert_eq!(needs("select * from orders o where o.", &s), Needs::default());
    // The tables are read again: so are these.
    s.replace_tables(vec!["orders".into()], vec![]);
    assert!(needs("select to", &s).all);
}
