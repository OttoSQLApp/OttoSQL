use std::ops::Range;

use super::*;

const ALL: [Dialect; 5] =
    [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse];

fn column(name: &str, type_name: &str) -> KnownColumn {
    KnownColumn { name: name.into(), type_name: type_name.into(), label: type_name.to_lowercase() }
}

fn list(column: &str, values: &[&str]) -> (String, Vec<String>) {
    (column.to_owned(), values.iter().map(|v| v.to_string()).collect())
}

fn orders(d: Dialect) -> Known {
    let columns = vec![
        column("id", "INTEGER"),
        column("customer_id", "INTEGER"),
        column("status", "TEXT"),
        column("country", "TEXT"),
        column("total", "NUMERIC"),
        column("active", "BOOLEAN"),
        column("created_at", "TIMESTAMP"),
        column("shipped_at", "TIMESTAMP"),
        column("gift_note", "TEXT"),
        column("Ship To", "TEXT"),
    ];
    let routine = |name: &str, procedure| Routine {
        label: name.into(),
        schema: "public".into(),
        name: name.into(),
        procedure,
    };
    Known::new(
        "orders",
        columns,
        vec![list("status", &["new", "paid", "it's late"])],
        vec![list("country", &["NL", "DE", "FR"]), list("status", &["seen"]), list("gift_note", &[])],
        Some(vec![routine("total_with_tax", false), routine("tidy_up", true)]),
        d,
    )
}

/// What's offered at the `|` of a bar.
fn offer(clause: Clause, d: Dialect, marked: &str, forced: bool) -> Option<Offer> {
    let cursor = marked.find('|').expect("a |");
    suggest(&marked.replacen('|', "", 1), cursor, clause, &orders(d), forced, d)
}

fn texts(offer: Option<Offer>) -> Vec<String> {
    offer.map(|o| o.items.into_iter().map(|i| i.text).collect()).unwrap_or_default()
}

fn typed(marked: &str) -> Vec<String> {
    texts(offer(Clause::Where, Dialect::Postgres, marked, false))
}

fn asked(marked: &str) -> Vec<String> {
    texts(offer(Clause::Where, Dialect::Postgres, marked, true))
}

fn sorted_by(marked: &str) -> Vec<String> {
    texts(offer(Clause::OrderBy, Dialect::Postgres, marked, false))
}

fn sorted_by_asked(marked: &str) -> Vec<String> {
    texts(offer(Clause::OrderBy, Dialect::Postgres, marked, true))
}

/// The bar with its first line taken, and `|` where the cursor goes.
fn taking(clause: Clause, d: Dialect, marked: &str, which: &str) -> String {
    let offer = offer(clause, d, marked, true).unwrap_or_else(|| panic!("nothing at {marked}"));
    let item = offer.items.iter().find(|i| i.text == which);
    let item = item.unwrap_or_else(|| panic!("no {which} at {marked}: {:?}", offer.items));
    let mut text = marked.replacen('|', "", 1);
    text.replace_range(offer.replace.clone(), &item.text);
    text.insert(offer.replace.start + item.caret.unwrap_or(item.text.len()), '|');
    text
}

#[test]
fn a_condition_begins_with_the_table_s_columns() {
    assert_eq!(typed("|"), [""; 0], "nothing's typed");
    assert_eq!(typed("c|")[..3], ["customer_id", "country", "created_at"]);
    assert_eq!(typed("cou|"), ["country"]);
    // Any word of a name finds it.
    assert_eq!(typed("total > 100 and at|"), ["created_at", "shipped_at"]);
    assert_eq!(typed("ship|"), ["shipped_at", "\"Ship To\""]);
    let all = asked("|");
    assert_eq!(all[..2], ["id", "customer_id"]);
    assert_eq!(all[all.len() - 2..], ["not", "case"]);
    assert_eq!(all.len(), 12, "its ten columns and those, and no table: {all:?}");
}

#[test]
fn what_s_said_beside_each() {
    let said = |marked: &str, forced| {
        let offer = offer(Clause::Where, Dialect::Postgres, marked, forced).unwrap();
        offer.items.into_iter().map(|i| (i.text, i.detail)).collect::<Vec<_>>()
    };
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    assert_eq!(said("tot|", false)[0], pair("total", "numeric"));
    assert_eq!(said("\"Ship\" = 1 and ship|", false)[1], pair("\"Ship To\"", "text"));
    assert_eq!(said("orders.cust|", false), [pair("customer_id", "integer")]);
    assert_eq!(said("status = |", false)[0], pair("'new'", "status"));
    assert_eq!(said("country = |", false)[0], pair("'NL'", "in these rows"));
    assert_eq!(said("Country = 'n|", false), [pair("'NL'", "in these rows")]);
    assert_eq!(said("id i|", false)[0], pair("is null", "keyword"));
}

#[test]
fn values_come_by_themselves_where_they_re_known() {
    for before in ["status = ", "status <> ", "status != ", "total > 5 or status = ", "status in ("] {
        assert_eq!(typed(&format!("{before}|")), ["'new'", "'paid'", "'it''s late'"], "{before}");
    }
    assert_eq!(typed("country = |"), ["'NL'", "'DE'", "'FR'"]);
    assert_eq!(typed("country not in ('NL', |)"), ["'NL'", "'DE'", "'FR'"]);
    assert_eq!(typed("status = 'p|"), ["'paid'"]);
    assert_eq!(typed("status = 'p|'"), ["'paid'"]);
    // Not where they aren't, nor for what isn't one of a few.
    for nothing in ["total = |", "created_at > |", "gift_note = |", "customer_id in (|", "gift_note = 'x|"] {
        assert_eq!(typed(nothing), [""; 0], "{nothing}");
    }
    // In quotes, closed: it's there.
    assert_eq!(typed("status = 'paid'|"), [""; 0]);
    // Its definition's, though the rows have shown others.
    assert!(!typed("status = |").contains(&"'seen'".to_owned()));
}

#[test]
fn a_value_goes_in_over_what_s_typed_of_it() {
    let take = |marked: &str, which: &str| taking(Clause::Where, Dialect::Postgres, marked, which);
    assert_eq!(take("status = |", "'paid'"), "status = 'paid'|");
    assert_eq!(take("status = p|", "'paid'"), "status = 'paid'|");
    assert_eq!(take("status = 'p|", "'paid'"), "status = 'paid'|");
    assert_eq!(take("status = 'p|' and total > 1", "'paid'"), "status = 'paid'| and total > 1");
    assert_eq!(take("where cou| = 'NL'", "country"), "where country| = 'NL'");
    assert_eq!(take("low|", "lower()"), "lower(|)");
    assert_eq!(take("country i|", "in ()"), "country in (|)");
    assert_eq!(take("country i| ('NL')", "in"), "country in| ('NL')");
    assert_eq!(take("ship|", "\"Ship To\""), "\"Ship To\"|");
}

#[test]
fn after_a_column_come_the_words_that_ask_it_something() {
    assert_eq!(typed("country i|"), ["is null", "is not null", "in ()", "ilike"]);
    assert_eq!(typed("country n|"), ["not in ()", "not like", "not ilike", "not between", "not similar to"]);
    assert_eq!(typed("lower(country) l|"), ["like"]);
    assert_eq!(typed("(total + 5) b|"), ["between"]);
    assert_eq!(typed("country is |"), [""; 0], "nothing's typed");
    assert_eq!(typed("country is n|"), ["null", "not null", "not true", "not false"]);
    assert_eq!(typed("country is not n|"), ["null"]);
    assert_eq!(typed("country not l|"), ["like"]);
    assert_eq!(typed("active a|"), ["and"]);
    assert_eq!(typed("COUNTRY IS N|"), ["NULL", "NOT NULL", "NOT TRUE", "NOT FALSE"]);
    // They're there already.
    for whole in ["country in|", "country like|", "country is not null|", "active and|", "total = 1 or|"] {
        let offered = typed(whole);
        assert!(offered.is_empty() || offered == ["in ()"], "{whole}: {offered:?}");
    }
}

#[test]
fn after_a_whole_condition_come_and_and_or() {
    for whole in [
        "status = 'paid' ",
        "total > 100 ",
        "total > customer_id ",
        "country is null ",
        "country is not null ",
        "country in ('NL', 'DE') ",
        "country like 'N%' ",
        "total between 1 and 5 ",
        "not active = true ",
        "(status = 'paid' or total > 1) ",
        "lower(country) = 'nl' ",
        "total > 5 and country = upper('nl') ",
        "created_at > current_date ",
        "created_at > now() - interval '1 day' ",
        "total::text = '5' ",
        "data ->> 'a' = 'b' ",
        "country is distinct from 'NL' ",
        "exists (select 1) ",
        "case when total > 1 then 2 else 3 end = 2 ",
    ] {
        assert_eq!(typed(&format!("{whole}a|")), ["and"], "{whole}");
        assert_eq!(typed(&format!("{whole}o|")), ["or"], "{whole}");
        assert_eq!(typed(&format!("{whole}|")), [""; 0], "{whole}");
        let rest = if whole.starts_with('(') {
            &asked(&format!("{whole}|"))[12..]
        } else {
            &asked(&format!("{whole}|"))
        };
        assert_eq!(rest, ["and", "or"], "{whole}");
    }
    // Its AND is BETWEEN's, and then a value comes.
    assert_eq!(asked("total between 1 |"), ["and"]);
    assert_eq!(typed("total between 1 and cu|")[0], "customer_id");
    // Not only the words: no names come after a value.
    assert_eq!(typed("total > 5 c|"), [""; 0]);
    assert_eq!(typed("total > 5 l|"), [""; 0]);
    // What goes into JSON compares nothing yet.
    assert_eq!(typed("data ->> 'a' o|"), ["or"]);
    assert_eq!(typed("(data -> 'a') i|")[..2], ["is null", "is not null"]);
}

#[test]
fn after_and_a_condition_begins_again() {
    for before in ["status = 'paid' and ", "total > 1 or ", "not ", "(", "total > 1 and (", "not ("] {
        let offered = typed(&format!("{before}c|"));
        assert_eq!(offered[..3], ["customer_id", "country", "created_at"], "{before}");
        assert!(offered.contains(&"coalesce()".to_owned()), "{before}");
        assert!(offered.contains(&"case".to_owned()), "{before}");
    }
}

#[test]
fn a_boolean_is_offered_where_one_can_be_compared() {
    assert_eq!(typed("active = t|").iter().filter(|t| *t == "true").count(), 1);
    assert_eq!(typed("active <> fal|"), ["false"]);
    assert_eq!(typed("total > tru|").iter().filter(|t| *t == "true").count(), 0);
    assert_eq!(typed("coalesce(active, fal|"), ["false"]);
}

#[test]
fn a_case_goes_on_with_its_own_words() {
    assert_eq!(asked("case |")[..2], ["when", "id"]);
    assert_eq!(typed("case w|")[0], "when");
    assert_eq!(asked("case status |"), ["when"]);
    assert_eq!(asked("case when total > 1 |"), ["then", "and", "or"]);
    assert_eq!(asked("case when total > 1 then 2 |"), ["when", "else", "end"]);
    assert_eq!(asked("case when total > 1 then 2 else 3 |"), ["end"]);
    assert_eq!(asked("case when total > 1 then 2 end = 2 |"), ["and", "or"]);
    assert_eq!(asked("case when case when active then 1 end > 0 |"), ["then", "and", "or"]);
    assert_eq!(typed("case when status = |"), ["'new'", "'paid'", "'it''s late'"]);
    assert_eq!(typed("case when active then nu|"), ["null", "nullif()", "num_nonnulls()", "num_nulls()"]);
}

#[test]
fn a_cast_takes_a_type() {
    assert_eq!(asked("cast(total |"), ["as"]);
    assert!(typed("cast(total as in|").contains(&"integer".to_owned()));
    assert!(typed("total::te|").contains(&"text".to_owned()));
    assert_eq!(asked("total::text |").len(), 14, "it's as good as the column");
    let offered = typed("cast(total as c|");
    assert!(!offered.contains(&"country".to_owned()), "{offered:?}");
    assert_eq!(asked("extract(year |"), ["from"]);
    assert_eq!(typed("extract(year from cre|"), ["created_at"]);
}

#[test]
fn nothing_is_offered_where_a_bar_has_nothing_for_it() {
    for nothing in [
        // Another statement, and another table's query.
        "total = 1; dr|",
        "id in (select cu|",
        "id in (select id from orders where cu|",
        "exists (se|",
        "exists (select 1 from orders where (cu|",
        // In a comment, a name's quotes, a text.
        "total = 1 -- cu|",
        "total = 1 /* cu| */",
        "\"cu|",
        "gift_note like 'cu|",
        // Given from outside.
        "total = :cu|",
        "total = $cu|",
        "total = 5|",
        "total = 1.5|",
        "total in (|",
        "status = 'paid' collate cu|",
        // The clause's own word, which it may be pasted with.
        "whe|",
        "where|",
    ] {
        assert_eq!(typed(nothing), [""; 0], "{nothing}");
        if !nothing.ends_with("5|") && !nothing.contains("(|") {
            assert_eq!(asked(nothing), [""; 0], "{nothing}");
        }
    }
}

#[test]
fn the_clause_s_own_words_can_come_with_it() {
    assert_eq!(typed("where cou|"), ["country"]);
    assert_eq!(typed("WHERE status = |"), ["'new'", "'paid'", "'it''s late'"]);
    assert_eq!(sorted_by("order by tot|"), ["total", "total_with_tax()"]);
    assert_eq!(sorted_by("order|"), [""; 0]);
    assert_eq!(typed("whereabouts = 1 a|"), ["and"]);
}

#[test]
fn a_function_is_offered_if_it_s_of_a_row() {
    assert_eq!(typed("low|"), ["lower()"]);
    // The table's own columns first, though it's a later word of theirs.
    let on_clickhouse = |marked| texts(offer(Clause::Where, Dialect::Clickhouse, marked, false));
    assert_eq!(on_clickhouse("no|")[..3], ["not", "gift_note", "notEmpty()"]);
    assert_eq!(on_clickhouse("at|")[..2], ["created_at", "shipped_at"]);
    // By another of its words, where nothing begins with what's typed.
    assert_eq!(typed("tot|"), ["total", "total_with_tax()"]);
    assert_eq!(typed("trunc|"), ["trunc()"]);
    assert_eq!(typed("part|"), ["date_part()", "split_part()"]);
    assert_eq!(typed("total_w|"), ["total_with_tax()"], "the database's own");
    for of_many in ["cou|", "ma|", "row_n|", "unn|", "nextv|", "pg_sl|", "pg_term|", "tidy|"] {
        let offered = typed(of_many);
        assert!(offered.iter().all(|t| t == "country" || t.starts_with("make_")), "{of_many}: {offered:?}");
    }
    let mut offered = Vec::new();
    for d in ALL {
        for letter in 'a'..='z' {
            offered.extend(texts(offer(Clause::Where, d, &format!("{letter}|"), false)));
        }
        let has = |name: &str| offered.iter().any(|t| t == name);
        assert!(has("upper()") && has("round()"), "{d:?}: {offered:?}");
        for never in
            ["count()", "sum()", "max()", "row_number()", "select", "from", "group", "limit", "orders"]
        {
            assert!(!has(never), "{d:?} offers {never}");
        }
    }
}

#[test]
fn a_sort_has_its_columns_and_which_way() {
    assert_eq!(sorted_by("tot|"), ["total", "total_with_tax()"]);
    assert_eq!(sorted_by("total |"), [""; 0]);
    assert_eq!(sorted_by("total d|"), ["desc"]);
    assert_eq!(sorted_by("total DE|"), ["DESC"]);
    assert_eq!(sorted_by_asked("total |"), ["asc", "desc", "nulls first", "nulls last"]);
    assert_eq!(sorted_by("total desc n|"), ["nulls first", "nulls last"]);
    assert_eq!(sorted_by("total desc nulls l|"), ["last"]);
    assert_eq!(sorted_by("total desc nulls last c|"), [""; 0]);
    assert_eq!(sorted_by("total desc, cou|"), ["country"]);
    assert_eq!(sorted_by("lower(country) a|"), ["asc"]);
    assert_eq!(sorted_by("2 d|"), ["desc"]);
    assert_eq!(sorted_by("lower(cou|"), ["country"]);
    assert_eq!(sorted_by("case when status = |"), ["'new'", "'paid'", "'it''s late'"]);
    assert_eq!(sorted_by("case when active then 0 else 1 e|"), ["end"]);
    assert_eq!(sorted_by("case when active then 0 end d|"), ["desc"]);
    let on_mysql = |marked| texts(offer(Clause::OrderBy, Dialect::Mysql, marked, true));
    assert_eq!(on_mysql("total |"), ["asc", "desc"]);
    assert_eq!(on_mysql("total desc |"), [""; 0]);
    assert_eq!(on_mysql("total desc nulls |"), [""; 0]);
}

#[test]
fn each_database_has_its_own_words() {
    let after = |d, marked: &str| texts(offer(Clause::Where, d, marked, false));
    for (d, offered) in [
        (Dialect::Postgres, vec!["is null", "is not null", "in ()", "ilike"]),
        (Dialect::Mysql, vec!["is null", "is not null", "in ()"]),
        (Dialect::Sqlite, vec!["is null", "is not null", "in ()"]),
        (Dialect::Duckdb, vec!["is null", "is not null", "in ()", "ilike"]),
        (Dialect::Clickhouse, vec!["is null", "is not null", "in ()", "ilike"]),
    ] {
        assert_eq!(after(d, "country i|"), offered, "{d:?}");
    }
    assert_eq!(after(Dialect::Mysql, "country r|"), ["regexp"]);
    assert_eq!(after(Dialect::Sqlite, "country g|"), ["glob"]);
    // ClickHouse 26.3 takes `IS TRUE` for a mistake.
    for d in ALL {
        let is_true = d != Dialect::Clickhouse;
        let offered = |marked: &str| after(d, marked).join(", ");
        assert_eq!(offered("country is t|"), if is_true { "true" } else { "" }, "{d:?}");
        assert_eq!(offered("country is not f|"), if is_true { "false" } else { "" }, "{d:?}");
        let with_n = if is_true { "null, not null, not true, not false" } else { "null, not null" };
        assert_eq!(offered("country is n|"), with_n, "{d:?}");
        assert_eq!(offered("country is not n|"), "null", "{d:?}");
        assert!(after(d, "active = t|").contains(&"true".to_owned()), "{d:?}");
    }
    // A name is in the quotes its database has.
    assert_eq!(after(Dialect::Mysql, "ship|"), ["shipped_at", "`Ship To`"]);
}

#[test]
fn a_word_typed_in_full_stays_on_top() {
    let offer = |marked: &str| offer(Clause::Where, Dialect::Postgres, marked, false);
    let columns = vec![column("id", "INTEGER"), column("id_card", "TEXT"), column("note", "TEXT")];
    let known = Known::new("people", columns, vec![], vec![], Some(vec![]), Dialect::Postgres);
    let of_people = |text: &str| suggest(text, text.len(), Clause::Where, &known, false, Dialect::Postgres);
    let id = of_people("id").unwrap();
    assert_eq!((id.items[0].text.as_str(), id.items[1].text.as_str(), id.whole), ("id", "id_card", true));
    let not = of_people("not").unwrap();
    assert_eq!((not.items[0].text.as_str(), not.items[1].text.as_str(), not.whole), ("not", "note", true));
    // It's all there, and there's nothing longer.
    assert_eq!(offer("country|"), None);
    assert_eq!(offer("active and|"), None);
}

#[test]
fn a_table_or_a_column_can_have_any_name() {
    for d in ALL {
        for table in ["Order Lines", "order", "shop.orders", "naïve 名前", "it's", "a--b", "x;y"] {
            let columns = vec![column("Total €", "TEXT"), column("order", "TEXT"), column("名前", "TEXT")];
            let values = vec![list("名前", &["名", "a;b", "--"])];
            let known = Known::new(table, columns, vec![], values, Some(vec![]), d);
            let at = |marked: &str, forced| {
                let cursor = marked.find('|').unwrap();
                texts(suggest(&marked.replacen('|', "", 1), cursor, Clause::Where, &known, forced, d))
            };
            let quoted = d.identifier("Total €");
            assert_eq!(at("total|", false), [quoted.as_str()], "{d:?} {table}");
            assert_eq!(at("名|", false), [d.identifier("名前")], "{d:?} {table}");
            assert_eq!(at("名前 = |", false), ["'名'", "'a;b'", "'--'"], "{d:?} {table}");
            assert_eq!(at("where total|", false), [quoted.as_str()], "{d:?} {table}");
            assert_eq!(at("|", true).len(), 5, "{d:?} {table}: {:?}", at("|", true));
        }
    }
}

/// Every place in some filters and sorts, cut short anywhere: nothing goes wrong, and what's
/// replaced is around the cursor.
#[test]
fn no_place_in_a_bar_is_too_odd() {
    let whole = [
        "status = 'it''s' and (total > 1.5 or \"Ship To\" is not null) -- done",
        "case when a then b else c end desc nulls last, `x` asc; drop table orders",
        "x in ('a', (select 1)) and y::text like '%é名%' /* c */ or z[1:2] = '{1}'",
        ")) and ( [ } not not is is between between and and",
        "$$a$$ = $1 and @x := 5 and 名前 = \"é",
        "WHERE order by order by where",
    ];
    for d in ALL {
        let known = orders(d);
        for text in whole {
            let places = (0..=text.len()).filter(|i| text.is_char_boundary(*i));
            for at in places {
                for (typed, cursor) in [(text, at), (&text[..at], at)] {
                    for clause in [Clause::Where, Clause::OrderBy] {
                        for forced in [true, false] {
                            let Some(offer) = suggest(typed, cursor, clause, &known, forced, d) else {
                                continue;
                            };
                            let Range { start, end } = offer.replace;
                            assert!(
                                start <= cursor && cursor <= end && end <= typed.len(),
                                "{typed} at {at}"
                            );
                            assert!(typed.is_char_boundary(start) && typed.is_char_boundary(end));
                            assert!(!offer.items.is_empty());
                        }
                    }
                }
            }
        }
    }
}
