//! The values a table tab's rows have shown, for its Where bar to offer where the table's
//! definition lists none (WS-4): `country = ` gets those of the rows that were read. Only of the
//! columns that have few different ones, and nothing's asked of the database for it.

use crate::db::browse::{Row, Shape};
use crate::db::bytes::Form;
use crate::editor::clause::ColumnValues;
use crate::editor::sql::Dialect;

use super::filters::FilterColumn;

/// More different values than this aren't one of a few.
const MOST_VALUES: usize = 20;
/// In characters. A longer one is somebody's writing.
const LONGEST: usize = 60;

/// Names of columns about a person, which aren't one of a few however few there are so far.
const PERSONAL: [&str; 14] = [
    "address",
    "email",
    "firstname",
    "fullname",
    "lastname",
    "mail",
    "mobile",
    "nickname",
    "password",
    "phone",
    "secret",
    "surname",
    "token",
    "username",
];
/// What's in front of `name` where it's a person's.
const PERSON_S: [&str; 12] = [
    "contact", "customer", "display", "family", "first", "full", "given", "last", "middle", "nick", "person",
    "user",
];

#[derive(Default)]
pub struct Seen {
    columns: Vec<Values>,
}

/// One column's.
#[derive(Default)]
struct Values {
    /// Each and how often it was there, in the order they came.
    each: Vec<(Box<str>, u64)>,
    /// Rows with no filter had each of theirs twice or more, so it's one of a few. A filter's
    /// rows can't say so: they may all be one person's.
    few: bool,
    /// It had too many, or one that's no choice among a few.
    many: bool,
}

impl Seen {
    /// Takes in `rows` that were read, of a table with these `columns`. `all`: no filter chose
    /// them. True if there's more to offer than before.
    pub fn read(
        &mut self,
        d: Dialect,
        shape: &Shape,
        columns: &[FilterColumn],
        rows: &[Row],
        all: bool,
    ) -> bool {
        self.columns.resize_with(columns.len(), Values::default);
        let before = self.values(columns);
        for (at, (column, values)) in columns.iter().zip(&mut self.columns).enumerate() {
            if !column.is_plain_text() || is_personal(&column.name) {
                continue;
            }
            let texts = rows.iter().filter(|row| shape.form(d, row, at) == Form::Text);
            values.read(texts.filter_map(|row| row.get(at)?.as_deref()), all);
        }
        self.values(columns) != before
    }

    /// The values of each column that's one of a few, those there most first.
    pub fn values(&self, columns: &[FilterColumn]) -> ColumnValues {
        let columns = columns.iter().zip(&self.columns).filter(|(column, _)| column.is_plain_text());
        let few = columns.filter(|(_, values)| values.few && !values.many);
        few.map(|(column, values)| {
            let mut each: Vec<&(Box<str>, u64)> = values.each.iter().collect();
            each.sort_by_key(|(_, times)| std::cmp::Reverse(*times));
            (column.name.clone(), each.into_iter().map(|(value, _)| value.to_string()).collect())
        })
        .collect()
    }
}

impl Values {
    fn read<'a>(&mut self, texts: impl Iterator<Item = &'a str>, all: bool) {
        let (mut rows, mut different) = (0, Vec::<&str>::new());
        for text in texts {
            if self.many {
                return;
            }
            // Nothing to choose, or no text to show in a line.
            if text.trim().is_empty() || text.chars().any(char::is_control) {
                continue;
            }
            rows += 1;
            match self.each.iter_mut().find(|(value, _)| **value == *text) {
                Some((_, times)) => *times += 1,
                None => self.each.push((text.into(), 1)),
            }
            if !different.contains(&text) {
                different.push(text);
            }
            let is_long = text.chars().nth(LONGEST).is_some();
            self.many = self.each.len() > MOST_VALUES || is_long || text.contains('@');
        }
        self.few |= all && !different.is_empty() && different.len() * 2 <= rows;
    }
}

/// Whether a column's name says that it has people's names, or how to reach them.
fn is_personal(column: &str) -> bool {
    let mut words: Vec<String> = Vec::new();
    let mut was_lower = false;
    for c in column.chars() {
        // `first_name`, `firstName`
        if words.is_empty() || !c.is_alphanumeric() || was_lower && c.is_uppercase() {
            words.push(String::new());
        }
        was_lower = c.is_lowercase();
        words.last_mut().unwrap().extend(c.to_lowercase().filter(|c| c.is_alphanumeric()));
    }
    words.retain(|word| !word.is_empty());
    let is_named = |i: usize| {
        words[i] == "name" && i.checked_sub(1).is_none_or(|i| PERSON_S.contains(&words[i].as_str()))
    };
    words.iter().any(|word| PERSONAL.contains(&word.as_str())) || (0..words.len()).any(is_named)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::browse::Column;
    use crate::db::can::Can;

    fn shape_of(columns: Vec<Column>) -> Shape {
        Shape {
            columns,
            key: Vec::new(),
            order: Vec::new(),
            apart: Vec::new(),
            indexes: Vec::new(),
            rows: 0,
            rows_exact: true,
            size: None,
            read_only: None,
            no_delete: false,
        }
    }

    fn read(d: Dialect, named: &[(&str, &str)], pages: &[(&[&[&str]], bool)]) -> ColumnValues {
        let columns: Vec<Column> = named.iter().map(|(n, t)| Column::for_tests(n, t, false)).collect();
        let shape = shape_of(columns);
        let columns: Vec<FilterColumn> =
            shape.columns.iter().map(|c| FilterColumn::new(d, Can::of(d), c, None)).collect();
        let mut seen = Seen::default();
        for (rows, all) in pages {
            let rows: Vec<Row> = rows
                .iter()
                .map(|row| row.iter().map(|v| (*v != "NULL").then(|| Box::from(*v))).collect())
                .collect();
            seen.read(d, &shape, &columns, &rows, *all);
        }
        seen.values(&columns)
    }

    /// One text column's, a page at a time.
    fn of(name: &str, pages: &[(&[&str], bool)]) -> Vec<String> {
        let pages: Vec<(Vec<Vec<&str>>, bool)> =
            pages.iter().map(|(values, all)| (values.iter().map(|v| vec![*v]).collect(), *all)).collect();
        let pages: Vec<(Vec<&[&str]>, bool)> =
            pages.iter().map(|(rows, all)| (rows.iter().map(Vec::as_slice).collect(), *all)).collect();
        let pages: Vec<(&[&[&str]], bool)> = pages.iter().map(|(rows, all)| (&rows[..], *all)).collect();
        read(Dialect::Postgres, &[(name, "text")], &pages).pop().map(|(_, values)| values).unwrap_or_default()
    }

    const NONE: [&str; 0] = [];

    #[test]
    fn a_column_with_few_different_values_offers_them_the_most_frequent_first() {
        assert_eq!(
            of("country", &[(&["NL", "DE", "DE", "FR", "DE", "NL", "NULL", "FR", "DE"], true)]),
            ["DE", "NL", "FR"]
        );
        // What later pages have is added.
        let pages: [(&[&str], bool); 2] = [(&["NL", "NL"], true), (&["BE", "BE", "BE"], true)];
        assert_eq!(of("country", &pages), ["BE", "NL"]);
    }

    #[test]
    fn one_that_s_different_in_every_row_or_nearly_offers_none() {
        assert_eq!(of("title", &[(&["a", "b", "c", "d"], true)]), NONE);
        assert_eq!(of("title", &[(&["a", "b", "c", "a"], true)]), NONE);
        assert_eq!(of("title", &[(&["a"], true)]), NONE);
        assert_eq!(of("title", &[(&["NULL", "NULL"], true)]), NONE);
        // Read again and again, it's no more often there.
        let again: [(&[&str], bool); 4] = [(&["a", "b", "c"], true); 4];
        assert_eq!(of("title", &again), NONE);
        // Filtered to one, it's not one of a few.
        let filtered: [(&[&str], bool); 2] = [(&["a", "b", "c", "d"], true), (&["a", "a", "a", "a"], false)];
        assert_eq!(of("title", &filtered), NONE);
        // Too many, though each is there often.
        let many: Vec<String> = (0..63).map(|i| format!("v{}", i % 21)).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(of("title", &[(&many, true)]), NONE);
        assert_eq!(of("title", &[(&many[..20], true), (&many[..20], true)]), NONE);
        assert_eq!(of("title", &[(&[&many[..20], &many[..20]].concat(), true)]).len(), 20);
        // Another page brings it over: it was never one of a few.
        assert_eq!(of("title", &[(&[&many[..20], &many[..20]].concat(), true), (&["new"], true)]), NONE);
    }

    #[test]
    fn a_filter_s_rows_add_to_what_s_known_to_be_few() {
        let pages: [(&[&str], bool); 2] = [(&["NL", "NL", "DE", "DE"], true), (&["LU"], false)];
        assert_eq!(of("country", &pages), ["NL", "DE", "LU"]);
    }

    #[test]
    fn people_s_names_and_addresses_are_never_offered() {
        let twice: &[&str] = &["Ada", "Ada", "Bo", "Bo"];
        for name in [
            "name",
            "Name",
            "first_name",
            "firstName",
            "lastname",
            "customer_name",
            "email",
            "contact_email",
            "e-mail",
            "phone",
            "userName",
            "api_token",
            "password",
        ] {
            assert_eq!(of(name, &[(twice, true)]), NONE, "{name}");
        }
        for name in ["country", "plan_name", "product_name", "status", "renamed", "mailbox_kind", "名前"] {
            assert_eq!(of(name, &[(twice, true)]), ["Ada", "Bo"], "{name}");
        }
        assert_eq!(of("sent_to", &[(&["a@b.nl", "a@b.nl"], true)]), NONE);
    }

    #[test]
    fn what_can_t_be_shown_or_typed_as_it_is_is_left_out() {
        let odd: &[&str] =
            &["NL", "NL", "", "", "  ", "two\nlines", "two\nlines", "tab\there", "it's", "it's"];
        assert_eq!(of("country", &[(odd, true)]), ["NL", "it's"]);
        let long = "x".repeat(61);
        assert_eq!(of("note", &[(&["NL", "NL", "NL", &long], true)]), NONE);
        assert_eq!(of("note", &[(&["NL", "NL", "NL", &long[1..]], true)]).len(), 2);
    }

    #[test]
    fn only_columns_of_plain_text_are_looked_at() {
        let rows: &[&[&str]] = &[&["a", "1", "1"], &["a", "1", "1"], &["b", "2", "2"], &["b", "2", "2"]];
        for (d, other) in [
            (Dialect::Postgres, "jsonb"),
            (Dialect::Postgres, "uuid"),
            (Dialect::Postgres, "integer"),
            (Dialect::Postgres, "date"),
            (Dialect::Sqlite, ""),
            (Dialect::Mysql, "enum('a','b')"),
        ] {
            let named = [("kind", "varchar(9)"), ("other", other), ("Tier", "TEXT")];
            let found = read(d, &named, &[(rows, true)]);
            let names: Vec<&str> = found.iter().map(|(name, _)| name.as_str()).collect();
            assert_eq!(names, ["kind", "Tier"], "{d:?} {other}");
        }
    }

    #[test]
    fn it_says_when_there_s_more_to_offer() {
        let d = Dialect::Postgres;
        let shape = shape_of(vec![Column::for_tests("country", "text", false)]);
        let columns = [FilterColumn::new(d, Can::of(d), &shape.columns[0], None)];
        let rows =
            |values: &[&str]| values.iter().map(|v| Box::from([Some(Box::from(*v))])).collect::<Vec<Row>>();
        let mut seen = Seen::default();
        assert!(!seen.read(d, &shape, &columns, &rows(&["NL", "DE"]), true));
        assert!(seen.read(d, &shape, &columns, &rows(&["NL", "NL"]), true));
        assert!(!seen.read(d, &shape, &columns, &rows(&["NL", "NL"]), true));
        assert!(seen.read(d, &shape, &columns, &rows(&["BE"]), false));
    }
}
