//! What the tables list has in it: the tables or the views of the schema
//! shown, those the filter finds, and a partitioned table's partitions under
//! it, folded until they're asked for (design/partitions-in-list.html, 1,
//! picked 2026-12-27). Until then each partition was a row like any other, and
//! a table split by month pushed the rest out of sight.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::db::browse::{TableInfo, TableRef};

/// A row of the list.
#[derive(Debug)]
pub(super) struct Listed<'a> {
    pub info: &'a TableInfo,
    pub label: Cow<'a, str>,
    pub nest: Nest,
}

/// Where a row is among the partitions.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Nest {
    /// How many tables it's under: a partition can be in partitions itself.
    pub depth: usize,
    /// How many partitions it's directly in.
    pub partitions: usize,
    /// They're listed under it.
    pub open: bool,
    /// The filter found only something under it: it's there to say what of.
    pub only_above: bool,
}

/// What a heading has under it, and what its count says: the tables found and
/// the tables there are, partitions not among them.
#[derive(Debug)]
pub(super) struct Listing<'a> {
    pub rows: Vec<Listed<'a>>,
    pub found: usize,
    pub all: usize,
}

/// The name the list gives a table: bare while it shows one schema at a time,
/// else with its schema outside public. A partition can be in another schema
/// than its table, and then says which.
fn shown_name<'a>(info: &'a TableInfo, picked: Option<&str>) -> Cow<'a, str> {
    match (picked, info.table.schema.as_deref()) {
        (None, _) => Cow::Borrowed(&info.label),
        (Some(picked), Some(schema)) if picked != schema => {
            Cow::Owned(format!("{schema}.{}", info.table.name))
        }
        (Some(_), _) => Cow::Borrowed(&info.table.name),
    }
}

/// The rows under one heading, of `tables`, which are all of its kind. `query`
/// is the filter, in lower case. Text a table's name has finds the table, as
/// folded as it was; text only its partitions have finds those, under it.
pub(super) fn listing<'a>(
    tables: &[&'a TableInfo],
    picked: Option<&str>,
    query: &str,
    open: &HashSet<TableRef>,
) -> Listing<'a> {
    let mut list = List { picked, query, open, inside: HashMap::new(), rows: Vec::new() };
    let of_them = |t: &&&'a TableInfo| t.partition_of.is_some();
    let by_ref: HashMap<&TableRef, &'a TableInfo> = if tables.iter().any(|t| of_them(&t)) {
        tables.iter().map(|t| (&t.table, *t)).collect()
    } else {
        HashMap::new()
    };
    for t in tables.iter().filter(of_them) {
        if let Some(of) = t.partition_of.as_ref().filter(|of| by_ref.contains_key(of)) {
            list.inside.entry(of).or_default().push(t);
        }
    }
    // Under its table where that's listed, itself in the schema shown or under one
    // that is; else in its own schema, as a table is.
    let here = |t: &TableInfo| picked.is_none() || t.table.schema.as_deref() == picked;
    let above = |t: &TableInfo| t.partition_of.as_ref().and_then(|of| by_ref.get(of).copied());
    let under_one = |t: &TableInfo| std::iter::successors(above(t), |t| above(t)).any(here);
    let (mut found, mut all) = (0, 0);
    for t in tables.iter().filter(|t| here(t) && !under_one(t)) {
        all += 1;
        found += usize::from(list.add(t, 0, false));
    }
    Listing { rows: list.rows, found, all }
}

struct List<'a, 'q> {
    picked: Option<&'q str>,
    query: &'q str,
    open: &'q HashSet<TableRef>,
    inside: HashMap<&'q TableRef, Vec<&'a TableInfo>>,
    rows: Vec<Listed<'a>>,
}

impl<'a> List<'a, '_> {
    /// Adds a table's row and those under it, where the filter finds either;
    /// `found` is whether it has already found what this is a partition of.
    fn add(&mut self, info: &'a TableInfo, depth: usize, found: bool) -> bool {
        let label = shown_name(info, self.picked);
        let found = found || self.query.is_empty() || label.to_lowercase().contains(self.query);
        let inside = self.inside.get(&info.table).cloned().unwrap_or_default();
        let open = !inside.is_empty() && (!found || self.open.contains(&info.table));
        let at = self.rows.len();
        let nest = Nest { depth, partitions: inside.len(), open, only_above: !found };
        self.rows.push(Listed { info, label, nest });
        let mut any = found;
        if open {
            for t in inside {
                any |= self.add(t, depth + 1, found);
            }
        }
        if !any {
            self.rows.truncate(at);
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(name: &str, of: Option<&str>) -> TableInfo {
        let at = |name: &str| {
            let (schema, name) = name.split_once('.').unwrap_or(("public", name));
            TableRef { schema: Some(schema.into()), name: name.into(), is_view: false }
        };
        TableInfo {
            table: at(name),
            label: name.into(),
            estimated_rows: None,
            materialized: false,
            dictionary: false,
            partition_of: of.map(at),
        }
    }

    /// The rows as "  name +" (its partitions listed) or "name -" (folded), and the count.
    fn rows(tables: &[TableInfo], picked: Option<&str>, query: &str, open: &[&str]) -> (Vec<String>, String) {
        let tables: Vec<&TableInfo> = tables.iter().collect();
        let open = open.iter().map(|name| table(name, None).table).collect();
        let listing = listing(&tables, picked, query, &open);
        let rows = listing.rows.iter().map(|r| {
            let fold = match (r.nest.partitions, r.nest.open) {
                (0, _) => String::new(),
                (n, true) => format!(" +{n}"),
                (n, false) => format!(" -{n}"),
            };
            let only = if r.nest.only_above { " (above)" } else { "" };
            format!("{}{}{fold}{only}", "  ".repeat(r.nest.depth), r.label)
        });
        (rows.collect(), format!("{} of {}", listing.found, listing.all))
    }

    fn events() -> Vec<TableInfo> {
        vec![
            table("customers", None),
            table("events", None),
            table("events_01", Some("events")),
            table("events_02", Some("events")),
            table("events_02_eu", Some("events_02")),
            table("orders", None),
        ]
    }

    #[test]
    fn partitions_are_under_their_table_and_not_in_the_count() {
        let all = events();
        assert_eq!(
            rows(&all, None, "", &[]),
            (vec!["customers".into(), "events -2".into(), "orders".into()], "3 of 3".into())
        );
        let (open, count) = rows(&all, None, "", &["events"]);
        assert_eq!(open, ["customers", "events +2", "  events_01", "  events_02 -1", "orders"]);
        assert_eq!(count, "3 of 3");
        let (open, _) = rows(&all, None, "", &["events", "events_02"]);
        assert_eq!(
            open,
            ["customers", "events +2", "  events_01", "  events_02 +1", "    events_02_eu", "orders"]
        );
    }

    #[test]
    fn a_filter_finds_a_table_before_its_partitions() {
        let all = events();
        assert_eq!(rows(&all, None, "events", &[]), (vec!["events -2".into()], "1 of 3".into()));
        // Found, it opens as it does without the filter.
        assert_eq!(rows(&all, None, "events", &["events"]).0, ["events +2", "  events_01", "  events_02 -1"]);
        // What only a partition's name has brings that one up, folded or not.
        for open in [&[][..], &["events"]] {
            let (found, count) = rows(&all, None, "_02", open);
            assert_eq!(found, ["events +2 (above)", "  events_02 -1"], "{open:?}");
            assert_eq!(count, "1 of 3", "{open:?}");
        }
        assert_eq!(
            rows(&all, None, "eu", &[]).0,
            ["events +2 (above)", "  events_02 +1 (above)", "    events_02_eu"]
        );
        assert_eq!(rows(&all, None, "nothing", &["events"]), (Vec::<String>::new(), "0 of 3".into()));
    }

    #[test]
    fn a_partition_in_another_schema_is_listed_in_both() {
        let all = [
            table("events", None),
            table("archive.events_01", Some("events")),
            table("archive.old", None),
            table("events_02", Some("events")),
        ];
        // With its table where that's shown, saying its schema.
        let (open, count) = rows(&all, Some("public"), "", &["events"]);
        assert_eq!(
            (open, count),
            (vec!["events +2".into(), "  archive.events_01".into(), "  events_02".into()], "1 of 1".into())
        );
        // In its own schema, where its table isn't.
        assert_eq!(
            rows(&all, Some("archive"), "", &[]),
            (vec!["events_01".into(), "old".into()], "2 of 2".into())
        );
        assert_eq!(rows(&all, None, "", &[]).0, ["events -2", "archive.old"]);
    }

    #[test]
    fn a_partition_whose_table_isnt_in_the_list_is_a_table() {
        let all = [table("events_01", Some("events")), table("orders", None)];
        assert_eq!(rows(&all, None, "", &[]), (vec!["events_01".into(), "orders".into()], "2 of 2".into()));
    }
}
