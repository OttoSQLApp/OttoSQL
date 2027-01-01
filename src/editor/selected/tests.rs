use super::super::complete::{Link, Needs, Offer, SchemaIndex, SuggestionKind, suggest};
use super::super::sql::Dialect::{self, *};
use super::in_lines;

const ALL: [Dialect; 5] = [Postgres, Mysql, Sqlite, Duckdb, Clickhouse];

fn named(columns: &[&str]) -> Vec<(String, String)> {
    columns.iter().map(|c| ((*c).to_owned(), "int".to_owned())).collect()
}

/// A shop: `lines` and `orders` share two columns, and `Odd names` need quotes.
fn shop() -> SchemaIndex {
    let tables = ["customers", "lines", "Odd names", "orders", "archive.orders", "unread"];
    let mut s = SchemaIndex::new(tables.map(String::from).to_vec()).with_schemas(
        [
            ("public", "customers"),
            ("public", "lines"),
            ("public", "Odd names"),
            ("public", "orders"),
            ("archive", "orders"),
        ]
        .map(|(s, t)| (s.to_owned(), t.to_owned()))
        .to_vec(),
    );
    s.set_columns("customers", named(&["id", "email"]));
    s.set_columns("orders", named(&["total", "id", "customer_id"]));
    s.set_columns("lines", named(&["sku", "customer_id", "id"]));
    s.set_columns("Odd names", named(&["Full Name", "order", "plain"]));
    s.set_columns("archive.orders", named(&["gone"]));
    s.add_links(vec![Link {
        from: "orders".into(),
        from_columns: vec!["customer_id".into()],
        to: "customers".into(),
        to_columns: vec!["id".into()],
    }]);
    s
}

/// What's offered at the `|` in `text`, and what has to be asked for.
fn look(text: &str, forced: bool, dialect: Dialect) -> (Option<Offer>, Needs) {
    let at = text.find('|').expect("a cursor");
    suggest(&text.replacen('|', "", 1), at, &shop(), forced, dialect)
}

/// `text` with the first line of the list in it, asked for at its `|`. `None` where there's none.
fn taken(text: &str, dialect: Dialect) -> Option<String> {
    let offer = look(text, true, dialect).0?;
    let mut text = text.replacen('|', "", 1);
    text.replace_range(offer.replace, &offer.items[0].text);
    Some(text)
}

fn expanded(text: &str, dialect: Dialect) -> String {
    taken(text, dialect).unwrap_or_else(|| panic!("{dialect:?}: nothing for {text}"))
}

fn names(offer: Option<Offer>) -> Vec<String> {
    offer.map(|o| o.items.into_iter().map(|i| i.text).collect()).unwrap_or_default()
}

/// The names of `text`'s own that are offered at its `|`.
fn given(text: &str, forced: bool, dialect: Dialect) -> Vec<String> {
    let items = look(text, forced, dialect).0.map(|o| o.items).unwrap_or_default();
    items.into_iter().filter(|i| i.detail == "alias").map(|i| i.text).collect()
}

// ---- `*` ----

#[test]
fn a_star_is_its_table_s_columns() {
    for d in ALL {
        for (text, wanted) in [
            ("select *| from orders", "select total, id, customer_id from orders"),
            (
                "select *| from orders o where o.id > 1",
                "select total, id, customer_id from orders o where o.id > 1",
            ),
            ("select o.*| from orders o", "select o.total, o.id, o.customer_id from orders o"),
            (
                "select orders.*|, 1 from orders",
                "select orders.total, orders.id, orders.customer_id, 1 from orders",
            ),
            ("select 1, *| from customers", "select 1, id, email from customers"),
            ("select distinct *| from customers", "select distinct id, email from customers"),
            (
                "select *| from orders o join customers c on c.id = o.customer_id",
                "select o.total, o.id, o.customer_id, c.id, c.email from orders o join customers c on c.id = o.customer_id",
            ),
            (
                "select *| from orders, customers",
                "select orders.total, orders.id, orders.customer_id, customers.id, customers.email from orders, customers",
            ),
            (
                "select c.*| from orders o left outer join customers c on true",
                "select c.id, c.email from orders o left outer join customers c on true",
            ),
            (
                "insert into customers select *| from customers",
                "insert into customers select id, email from customers",
            ),
            (
                "select id from orders union select *| from customers",
                "select id from orders union select id, email from customers",
            ),
            (
                "select 1; select *| from customers; select 2",
                "select 1; select id, email from customers; select 2",
            ),
        ] {
            assert_eq!(expanded(text, d), wanted, "{d:?}");
        }
    }
}

#[test]
fn one_in_a_query_of_its_own_is_that_one_s() {
    for d in ALL {
        let text = "select (select max(x.id) from (select *| from customers) x) from orders";
        assert_eq!(expanded(text, d), text.replace("*|", "id, email"), "{d:?}");
        let text = "with c as (select *| from customers) select * from c, orders";
        assert_eq!(expanded(text, d), text.replace("*|", "id, email"), "{d:?}");
        // And round it, what the inner one gives.
        for (inner, columns) in [
            ("select id as uno, email from customers", "uno, email"),
            ("select * from customers", "id, email"),
            ("select c.*, 1 as one from customers c", "id, email, one"),
            ("select o.id a, count(*) n from orders o group by o.id", "a, n"),
        ] {
            let text = format!("select *| from ({inner}) x");
            assert_eq!(expanded(&text, d), text.replace("*|", columns), "{d:?}");
            let text = format!("with w as ({inner}) select *| from w");
            assert_eq!(expanded(&text, d), text.replace("*|", columns), "{d:?}");
        }
        let text = "with w (a, b) as (select * from customers) select *| from w";
        assert_eq!(expanded(text, d), text.replace("*|", "a, b"), "{d:?}");
        let text = "create temp table t (a int, b text); select *| from t";
        assert_eq!(expanded(text, d), text.replace("*|", "a, b"), "{d:?}");
    }
}

/// Each database gives a column that a join makes of two at a place of its own.
#[test]
fn a_column_two_tables_are_joined_by_is_there_once_and_where_the_database_has_it() {
    let first = |d| matches!(d, Postgres | Mysql | Clickhouse);
    for d in ALL {
        let using = |join: &str| {
            let text = format!("select *| from orders o {join}");
            expanded(&text, d).split(" from ").next().unwrap()["select ".len()..].to_owned()
        };
        let one = using("join lines l using (id)");
        let wanted = if first(d) {
            "id, o.total, o.customer_id, l.sku, l.customer_id"
        } else {
            "o.total, id, o.customer_id, l.sku, l.customer_id"
        };
        assert_eq!(one, wanted, "{d:?}");
        let two = using("join lines l using (customer_id, id)");
        let wanted = match d {
            Postgres | Clickhouse => "customer_id, id, o.total, l.sku",
            Mysql => "id, customer_id, o.total, l.sku",
            Sqlite | Duckdb => "o.total, id, customer_id, l.sku",
        };
        assert_eq!(two, wanted, "{d:?}");
        let natural = using("natural join lines l");
        let wanted =
            if first(d) { "id, customer_id, o.total, l.sku" } else { "o.total, id, customer_id, l.sku" };
        assert_eq!(natural, wanted, "{d:?}");
        let right = using("right join lines l using (customer_id, id)");
        let wanted = match d {
            Postgres | Clickhouse => "customer_id, id, o.total, l.sku",
            Mysql => "customer_id, id, l.sku, o.total",
            Sqlite | Duckdb => "o.total, id, customer_id, l.sku",
        };
        assert_eq!(right, wanted, "{d:?}");
    }
}

/// Better nothing than columns that aren't all of them, or that the database would refuse.
#[test]
fn a_star_that_isn_t_all_known_is_left_alone() {
    for d in ALL {
        for text in [
            // A table that's not read, or none that's known.
            "select *| from unread",
            "select *| from orders o join unread u on true",
            "select *| from nowhere",
            "select *|",
            "select *| from ",
            "select x.*| from orders o",
            // What a query gives without a name for it, or twice by the same.
            "select *| from (select id, count(*) from orders group by id) x",
            "select *| from (select o.id, c.id from orders o, customers c) x",
            "select *| from (select id::text from orders) x",
            "with w (a) as (select * from customers) select *| from w",
            // A table that only it knows the columns of.
            "select *| from generate_series(1, 3) n",
            "select *| from orders o, lateral unnest(a) u",
            "select *| from 'a file.csv'",
            "select *| from orders, 'a file.csv'",
            // Joins and more that change what's given.
            "select *| from orders o semi join customers c on true",
            "select *| from orders o left anti join customers c on true",
            "select *| from orders o asof join customers c on true",
            "select *| from orders o array join customers",
            "select *| from orders o straight_join customers c",
            "select *| from orders pivot (sum(total) for id in (1, 2))",
            "select *| from orders o join customers c on c.id = o.id, lines",
            // The plain name would be the third's as well.
            "select *| from orders o join lines l using (id) join customers c on true",
        ] {
            assert_eq!(taken(text, d), None, "{d:?}");
        }
        let (offer, needs) = look("select *| from unread", true, d);
        assert!(offer.is_none() && needs.tables == ["unread"], "{d:?}: it's asked for, and comes then");
    }
}

#[test]
fn a_star_that_s_something_else_has_no_columns_to_be() {
    for d in ALL {
        for text in [
            "select count(*|) from orders",
            "select count(distinct *|) from orders",
            "select total *| from orders",
            "select (total + 1) *| from orders",
            "select * |from orders",
            "select *| except (id) from orders",
            "select *| exclude (id) from orders",
            "select *| replace (1 as id) from orders",
            "select id from orders where total *|",
            "select '*|' from orders",
            "select id /* *| */ from orders",
            "select id -- *|\n from orders",
            "delete *| from orders",
        ] {
            let offer = look(text, true, d).0;
            let is_all = |o: &Offer| o.items.iter().any(|i| i.shown.is_some());
            assert!(!offer.as_ref().is_some_and(is_all), "{d:?} {text}: {:?}", names(offer));
        }
        // Not asked for, nothing opens.
        assert!(look("select *| from orders", false, d).0.is_none(), "{d:?}");
        assert!(look("select o.*| from orders o", false, d).0.is_none(), "{d:?}");
    }
}

#[test]
fn columns_go_in_as_the_database_reads_them() {
    let odd = |d| expanded("select *| from \"Odd names\"", d);
    for d in [Postgres, Sqlite, Duckdb] {
        assert_eq!(odd(d), "select \"Full Name\", \"order\", plain from \"Odd names\"", "{d:?}");
    }
    assert_eq!(
        expanded("select *| from `Odd names`", Mysql),
        "select `Full Name`, `order`, plain from `Odd names`"
    );
    // Behind a table's name as the statement has it.
    for d in ALL {
        for (text, wanted) in [
            ("select *| from Orders O, customers C", "O.total, O.id, O.customer_id, C.id, C.email"),
            ("select O.*| from Orders O", "O.total, O.id, O.customer_id"),
            (
                "select *| from archive.orders, customers",
                "archive.orders.gone, customers.id, customers.email",
            ),
            ("select archive.orders.*| from archive.orders, orders", "archive.orders.gone"),
        ] {
            let all = expanded(text, d);
            assert_eq!(all.split(" from ").next().unwrap(), format!("select {wanted}"), "{d:?}: {text}");
        }
    }
    // PostgreSQL makes a name small that has no quotes.
    let text = "select *| from (select id as Uno, email as \"Due\" from customers) x";
    assert!(expanded(text, Postgres).starts_with("select uno, \"Due\" from"));
    assert!(expanded(text, Sqlite).starts_with("select Uno, Due from"));
}

#[test]
fn what_a_star_leaves_out_is_left_out() {
    let mut s = shop();
    s.set_not_in_star("orders", vec!["id".into()]);
    for (text, wanted) in [
        ("select * from orders", "total, customer_id"),
        ("select o.* from orders o", "o.total, o.customer_id"),
        ("select x.* from (select * from orders) x", "x.total, x.customer_id"),
    ] {
        let at = text.find('*').unwrap() + 1;
        let offer = suggest(text, at, &s, true, Clickhouse).0.unwrap();
        assert_eq!(offer.items[0].text, wanted, "{text}");
        // Named, they're there.
        assert!(
            names(suggest("select i from orders", 8, &s, false, Clickhouse).0).contains(&"id".to_owned())
        );
    }
    // As it was made in this tab: worked out, and changed since.
    for text in [
        "create temporary table t (a Int32, b Int32 alias a + 1); select *| from t",
        "create temp table t (a int); alter table t add column b int; select *| from t",
        "create temp table t (a int, like orders); select *| from t",
        "create temp table t (a int) inherits (orders); select *| from t",
    ] {
        for d in ALL {
            assert_eq!(taken(text, d), None, "{d:?}: {text}");
        }
    }
}

#[test]
fn the_list_says_all_of_it_on_one_line_and_how_many() {
    let item = look("select *| from orders", true, Postgres).0.unwrap().items.remove(0);
    assert_eq!((item.shown(), item.detail.as_str()), ("total, id, customer_id", "3 columns"));
    assert_eq!((item.kind, item.caret), (SuggestionKind::Column, None));
    let one = look("select *| from archive.orders", true, Postgres).0.unwrap().items.remove(0);
    assert_eq!((one.shown(), one.detail.as_str()), ("gone", "1 column"));
}

#[test]
fn many_columns_go_on_several_lines() {
    let columns: Vec<String> = (10..40).map(|i| format!("column_{i}")).collect();
    let text = in_lines("select ", &columns);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    assert!(lines[0].starts_with("column_10, ") && lines[1].starts_with("       column_1"), "{text}");
    assert!(
        format!("select {}", lines[0]).len() <= 100 && lines[1..].iter().all(|l| l.len() <= 100),
        "{text}"
    );
    assert!(lines[..3].iter().all(|line| line.ends_with(',')), "{text}");
    let all: Vec<&str> = text.split(',').map(str::trim).collect();
    assert_eq!(all, columns);
    // Under the first, by what the line has in front of it; and not far off to the right.
    assert!(in_lines("a;\n\t select ", &columns).contains("\n\t        column_"));
    let far = format!("\n  {}", "x".repeat(60));
    assert!(in_lines(&far, &columns).contains("\n      column_"));
    // Those that fit stay together, and one too long for any line is on its own.
    assert_eq!(in_lines("select ", &columns[..3]), "column_10, column_11, column_12");
    let long = vec!["a".into(), "b".repeat(120), "c".into()];
    assert_eq!(in_lines("select ", &long), format!("a,\n       {},\n       c", "b".repeat(120)));
    assert_eq!(in_lines("", &[]), "");
}

// ---- Names a SELECT gives ----

#[test]
fn a_name_the_select_gives_is_offered_where_it_can_be_used() {
    for d in ALL {
        for text in [
            "select total as grand from orders order by gr|",
            "select total grand from orders order by gr|",
            "select sum(total) as grand from orders order by id, gr|",
            "select sum(total) grand from orders group by id order by gr|",
            "select case when id > 1 then 2 end grand from orders order by gr| desc",
            "select x.grand from (select total as grand from orders order by gr|) x",
            "with w as (select 1 as other) select total as grand from orders order by gr|",
            "select total as grand from orders group by gr|",
            "select total as grand from orders group by id, gr| having total > 1",
        ] {
            assert_eq!(given(text, false, d), ["grand"], "{d:?}: {text}");
        }
        for text in [
            // Only what the query gives, of its own, and what's given a name.
            "select total from orders order by to|",
            "select total as grand from orders where gr|",
            "select total as grand, gr| from orders",
            "select total as grand from orders join customers on gr|",
            "select total as grand from orders limit gr|",
            "select total as grand, rank() over (order by gr|) from orders",
            "select total as grand from orders where id in (select id from customers order by gr|)",
            "select 1 from (select total as grand from orders) x where id in (select 1 order by gr|)",
            // Worked out from the groups, so not what makes them.
            "select sum(total) as grand from orders group by gr|",
            "select total as grand from orders group by abs(gr|)",
            "select total as grand from orders group by gr| + 1",
            "select id, rank() over (order by id) as grand from orders group by gr|",
            "update orders set total = 1 order by gr|",
        ] {
            assert!(given(text, false, d).is_empty(), "{d:?}: {text}");
        }
    }
}

/// PostgreSQL takes it only by itself, and not in HAVING.
#[test]
fn a_name_in_an_expression_is_offered_where_the_database_takes_it() {
    for d in ALL {
        for text in [
            "select total as grand from orders order by 1 + gr|",
            "select total as grand from orders order by abs(gr|)",
            "select total as grand from orders order by gr| + 1",
            "select sum(total) as grand from orders group by id having gr|",
            "select sum(total) as grand from orders group by id having id > 1 and gr|",
        ] {
            assert_eq!(!given(text, false, d).is_empty(), d != Postgres, "{d:?}: {text}");
        }
        // MariaDB takes no `count(*)` by its name there.
        let text = "select sum(total) as grand from orders group by id order by 1 + gr|";
        assert_eq!(given(text, false, d).is_empty(), matches!(d, Postgres | Mysql), "{d:?}");
        // A UNION goes by its first query's names, and ClickHouse sorts only the last.
        let text =
            "select total as gross from orders union all select id as grand from customers order by gr|";
        let wanted = if d == Clickhouse { "grand" } else { "gross" };
        assert_eq!(given(text, false, d), [wanted], "{d:?}");
    }
}

#[test]
fn a_given_name_goes_first_and_as_it_s_written() {
    for d in ALL {
        let asked = look("select total as t2, id, email mail from orders order by |", true, d).0;
        assert_eq!(names(asked)[..3], ["t2", "mail", "total"], "{d:?}: over the columns");
        // One that's a column's name too is there once, as the SELECT's.
        let both = look("select lower(email) as email from customers order by em|", false, d).0.unwrap();
        let emails: Vec<_> = both.items.iter().filter(|i| i.text == "email").collect();
        assert_eq!((emails.len(), emails[0].detail.as_str()), (1, "alias"), "{d:?}");
        assert_eq!(both.items[0].text, "email", "{d:?}");
        // Typed in full, Enter leaves it alone.
        let whole = look("select total as grand from orders order by grand|", false, d).0;
        assert!(whole.is_none_or(|o| o.whole), "{d:?}");
    }
    let text = "select total as Grand, id as \"Grand Total\" from orders order by gr|";
    assert_eq!(given(text, false, Postgres), ["Grand", "\"Grand Total\""], "as PostgreSQL reads them");
}

// ---- The list after FROM ----

#[test]
fn the_tables_come_by_themselves_where_one_is_due() {
    let tables = ["customers", "lines", "orders"];
    for d in ALL {
        for text in [
            "select * from |",
            "select * from\n  |",
            "select * from | where id = 1",
            "select * from orders, |",
            "select * from orders o, |",
            "select id from orders where id in (select id from |)",
            "with w as (select 1) select * from |",
            "delete from |",
            "from |",
            "update |",
            "insert into |",
            "replace into |",
            "insert into orders select * from |",
            "select 1 union all select id from |",
            "explain select * from |",
            "select * from orders cross join |",
            "select 1; select * from |; select 2",
        ] {
            let offer = look(text, false, d).0.unwrap_or_else(|| panic!("{d:?}: nothing for {text}"));
            assert!(offer.unchosen && !offer.whole, "{d:?} {text}: Enter is still a new line");
            let at = text.find('|').unwrap();
            assert_eq!(offer.replace, at..at, "{d:?}: {text}");
            assert!(
                offer.items.iter().all(|i| matches!(i.kind, SuggestionKind::Table | SuggestionKind::Join)),
                "{d:?}: {text}"
            );
            let all = names(Some(offer));
            assert!(tables.iter().all(|t| all.iter().any(|n| n == t)), "{d:?} {text}: {all:?}");
        }
        // After JOIN with those a foreign key links first.
        let joined = names(look("select * from orders o join |", false, d).0);
        assert_eq!(joined[..2], ["customers c ON c.id = o.customer_id", "customers"], "{d:?}");
    }
    let with = names(look("with recent as (select 1 as a) select * from |", false, Postgres).0);
    assert_eq!(with[0], "recent", "what the statement makes itself first");
}

#[test]
fn no_table_comes_by_itself_where_none_is_due() {
    for d in ALL {
        for text in [
            // It's there already, or its alias is next.
            "select * from |orders",
            "select * from | o where o.id = 1",
            "select * from orders |",
            "select * from orders o |",
            "select * from orders o join customers |",
            "update orders |",
            "insert into orders |",
            // A new table's name, one to be rid of, and none at all.
            "create table |",
            "create view |",
            "drop table |",
            "alter table |",
            "truncate table |",
            "select |",
            "select * |",
            "|",
            // These say something else.
            "select extract(year from |) from orders",
            "select trim(both from |) from orders",
            "select 1 where a is distinct from |",
            "select * from orders for update |",
            "insert into orders (id) values (1) on conflict (id) do update |",
            "insert into orders (id) values (1) on duplicate key update |",
            "copy orders from |",
            "revoke select on orders from |",
            "revoke select, update |",
            "grant select, update |",
            "create trigger t before update |",
            "create table t (id int references orders on update |",
            "select id, |",
            "select * from orders where id in (1, |",
            "select * from orders order by id, |",
            "select * from f(1, |",
            "select id from orders array join |",
            "select 'a from |' from orders",
            "select 1 -- from |",
        ] {
            let offer = look(text, false, d).0;
            assert!(offer.is_none(), "{d:?} {text}: {:?}", names(offer));
        }
    }
}

/// A table by any name, an alias in capitals and a WITH's too, is offered as the database reads it.
#[test]
fn names_typed_in_capitals_stay_what_they_are() {
    for d in ALL {
        let shared = "select * from Orders O join Customers C on C.id = O.customer_id where i|";
        assert_eq!(names(look(shared, false, d).0)[..2], ["O.id", "C.id"], "{d:?}");
        let join = names(look("select * from Orders O join cust|", false, d).0);
        assert_eq!(join[0], "customers c ON c.id = O.customer_id", "{d:?}");
        let quoted = names(look("select * from Orders \"O\", Customers C where i|", false, d).0);
        assert_eq!(quoted[0], if d == Mysql { quoted[0].as_str() } else { "\"O\".id" }, "{d:?}");
    }
    let with = "with Big as (select total as Grand from orders) select gr| from Big";
    assert_eq!(names(look(with, false, Postgres).0)[0], "grand");
    assert_eq!(names(look("with Big as (select 1 as a) select * from B|", false, Postgres).0), ["big"]);
    let made = "create temp table Recent (Id int); select * from Rec|";
    assert_eq!(names(look(made, false, Postgres).0), ["recent"]);
}
