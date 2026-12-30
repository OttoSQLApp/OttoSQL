//! What the dialogs say on ClickHouse (design/clickhouse-tables.html): it has no keys to other
//! tables, but views that copy each new row as it comes in, which know a table by its name.

use super::{Choices, Content, Facts, Opt, Pick, Which, list, staged_are};
use crate::db::alter::clickhouse::{reading_from, view_of};
use crate::db::browse::TableRef;
use crate::db::dialect::Dialect;
use crate::db::structure::{Dependent, Filler, Storage};
use crate::db::tables::{Repointed, TableAction};
use crate::workspace::changes::Staged;

const D: Dialect = Dialect::Clickhouse;

/// "the materialized view a", "the views a and b".
fn named(views: &[&str], materialized: bool) -> String {
    let kind = if materialized { "materialized view" } else { "view" };
    let names: Vec<String> = views.iter().map(|v| (*v).to_owned()).collect();
    format!("the {kind}{} {}", if names.len() == 1 { "" } else { "s" }, list(&names))
}

fn capital(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// The views that what's staged on other tables than `table` changes or deletes.
pub(super) fn staged_views(actions: &[Staged], table: &TableRef) -> Vec<(TableRef, Option<String>)> {
    let mut out = Vec::new();
    for staged in actions.iter().filter(|staged| &staged.table != table) {
        match &staged.action {
            TableAction::Rename { views, .. } => {
                out.extend(views.iter().map(|v| (view_of(&v.view), Some(staged.label.clone()))));
            }
            TableAction::Delete { views, .. } => out.extend(views.iter().map(|v| (v.clone(), None))),
            TableAction::Truncate { .. } => {}
        }
    }
    out
}

pub(super) fn compose(
    f: &Facts,
    views: &[Dependent],
    kept: &Storage,
    pick: Pick,
    c: &Choices,
    name: &str,
) -> Content {
    let label = &f.label;
    // One that's staged to go with another table is as good as gone.
    let going = |name: &str| f.elsewhere.contains(&(view_of(name), None));
    let views: Vec<Dependent> = views.iter().filter(|v| !going(&v.name)).cloned().collect();
    let filled_by: Vec<&Filler> = kept.filled_by.iter().filter(|v| !going(&v.name)).collect();
    let labels = |of: &dyn Fn(&Dependent) -> bool| {
        views.iter().filter(|v| of(v)).map(|v| v.label.as_str()).collect::<Vec<_>>()
    };
    let (copying, reading) = (labels(&|v| v.materialized), labels(&|v| !v.materialized));
    let filling: Vec<&str> = filled_by.iter().map(|v| v.label.as_str()).collect();
    let s = |n: usize| if n == 1 { "s" } else { "" };
    let (mut paras, mut warns, mut options) = (Vec::new(), Vec::new(), Vec::new());
    let (mut ready, mut bad_name) = (true, None);
    let needed = |verb: &str| {
        let by = list(&kept.needed_by);
        let (dictionary, reads) =
            if kept.needed_by.len() == 1 { ("dictionary", "reads") } else { ("dictionaries", "read") };
        format!("The {dictionary} {by} {reads} {label}, so ClickHouse won't {verb} it.")
    };
    let (title, action, foot, ok) = match pick {
        Pick::Rename => {
            let to = name.trim();
            if to.is_empty() || to == f.table.name {
                ready = false;
            } else if f.taken.iter().any(|t| t == to) {
                ready = false;
                bad_name = Some(format!("{to} is taken."));
            }
            let to = if to.is_empty() { f.table.name.clone() } else { to.to_owned() };
            let mut follow = Vec::new();
            if !kept.needed_by.is_empty() {
                warns.push(needed("rename"));
                ready = false;
            } else if !filling.is_empty() {
                let (it, them) = if filling.len() == 1 { ("it", "it") } else { ("they", "them") };
                warns.push(format!(
                    "{} write{} to {label} by this name. With it renamed, every new row of the table {it} read{} \
                     would be refused. Delete {them} first, and make {them} again after.",
                    capital(&named(&filling, true)),
                    s(filling.len()),
                    s(filling.len())
                ));
                ready = false;
            } else {
                paras.push("Its indexes and checks go with it.".to_owned());
                // One whose query this login can't see can't be written again.
                let (can, cant): (Vec<&Dependent>, Vec<&Dependent>) =
                    views.iter().filter(|v| v.materialized).partition(|v| !v.definition.is_empty());
                let of = |v: &[&Dependent]| v.iter().map(|v| v.label.clone()).collect::<Vec<_>>();
                if !can.is_empty() {
                    let one = can.len() == 1;
                    let copies = if one {
                        format!("This materialized view copies each new row of {label} as it comes in.")
                    } else {
                        format!("These materialized views copy each new row of {label} as it comes in.")
                    };
                    let sub = if !c.leave_views {
                        format!("{copies} A row that comes in between the two statements is missed.")
                    } else if one {
                        format!("{copies} With this off it gets no new rows, and ClickHouse doesn't say so.")
                    } else {
                        format!("{copies} With this off they get no new rows, and ClickHouse doesn't say so.")
                    };
                    options.push(Opt {
                        which: Which::Follow,
                        label: format!("Point {} at the new name", list(&of(&can))),
                        sub: Some(sub),
                        needed: false,
                        on: !c.leave_views,
                    });
                }
                if !c.leave_views {
                    let database = f.table.schema.as_deref().unwrap_or("");
                    let again = |v: &&Dependent| Repointed {
                        view: v.name.clone(),
                        query: reading_from(&v.definition, database, &f.table.name, &to),
                    };
                    follow = can.iter().map(again).collect();
                    // Its query is written once, so it can't be both tables' new names in it.
                    for v in &can {
                        let at = view_of(&v.name);
                        let other = f.elsewhere.iter().find(|(view, by)| *view == at && by.is_some());
                        if let Some((_, Some(other))) = other {
                            warns.push(format!(
                                "{} is to follow {other} to its new name too, and can only follow one table in \
                                 a commit. Commit that first.",
                                v.label
                            ));
                            ready = false;
                        }
                    }
                }
                if !cant.is_empty() {
                    let labels = of(&cant);
                    let names: Vec<&str> = labels.iter().map(String::as_str).collect();
                    warns.push(format!(
                        "{} cop{} each new row of {label}, and won't get any once it's renamed. This login can't \
                         see the query, so OttoSQL can't change it.",
                        capital(&named(&names, true)),
                        if names.len() == 1 { "ies" } else { "y" }
                    ));
                }
                if !reading.is_empty() {
                    let (fails, it) =
                        if reading.len() == 1 { ("fails", "it's") } else { ("fail", "they're") };
                    warns.push(format!(
                        "{} use{} {label} by name, and {fails} until {it} changed: ClickHouse doesn't rewrite \
                         views.",
                        capital(&named(&reading, false)),
                        s(reading.len())
                    ));
                }
            }
            if f.changes > 0 {
                paras.push(format!(
                    "Its {} kept, and made first, under the old name.",
                    staged_are(f.changes, "change")
                ));
            }
            let foot = "ClickHouse renames it as it runs: it can't be rolled back.".to_owned();
            (format!("Rename {label}"), TableAction::Rename { to, views: follow }, foot, "Stage rename")
        }
        Pick::Truncate => {
            paras.push(match f.rows.phrase() {
                Some(rows) => format!("All {rows} go. The table, its columns and its indexes stay."),
                None => "Every row goes. The table, its columns and its indexes stay.".to_owned(),
            });
            if !copying.is_empty() {
                paras.push(format!(
                    "{} keep{} the rows {} made from them.",
                    capital(&named(&copying, true)),
                    s(copying.len()),
                    if copying.len() == 1 { "it" } else { "they" }
                ));
            }
            if f.edits > 0 {
                paras.push(format!("Its {} thrown away.", staged_are(f.edits, "edit")));
            }
            let foot = "ClickHouse empties it as it runs: it can't be rolled back.".to_owned();
            let action = TableAction::Truncate { also: Vec::new(), restart: false };
            (format!("Truncate {label}?"), action, foot, "Stage truncate")
        }
        Pick::Delete => {
            paras.push(match f.rows.phrase() {
                Some(rows) => format!("{label} and its {rows} go, with its indexes."),
                None => format!("{label} and all its rows go, with its indexes."),
            });
            let mut gone = Vec::new();
            if !kept.needed_by.is_empty() {
                warns.push(needed("delete"));
                ready = false;
            } else {
                if !copying.is_empty() {
                    let one = copying.len() == 1;
                    paras.push(format!(
                        "{} read{} {label}. {} the rows {}, but get{} no new ones.",
                        capital(&named(&copying, true)),
                        s(copying.len()),
                        if one { "It keeps" } else { "They keep" },
                        if one { "it has" } else { "they have" },
                        s(copying.len())
                    ));
                }
                if !reading.is_empty() {
                    let (it, fails) =
                        if reading.len() == 1 { ("it", "it fails") } else { ("them", "they fail") };
                    paras.push(format!(
                        "{} use{} {label}. ClickHouse leaves {it}, and {fails} until changed or deleted.",
                        capital(&named(&reading, false)),
                        s(reading.len())
                    ));
                }
                if !filling.is_empty() {
                    let it = if filling.len() == 1 { "it" } else { "they" };
                    warns.push(format!(
                        "{} write{} to {label}. Without it, every new row of the table {it} read{} is refused.",
                        capital(&named(&filling, true)),
                        s(filling.len()),
                        s(filling.len())
                    ));
                }
                let mut all: Vec<(&str, &str)> =
                    filled_by.iter().map(|v| (v.name.as_str(), v.label.as_str())).collect();
                all.extend(views.iter().map(|v| (v.name.as_str(), v.label.as_str())));
                let mut seen = std::collections::BTreeSet::new();
                all.retain(|(name, _)| seen.insert(*name));
                if !all.is_empty() {
                    let names: Vec<String> = all.iter().map(|(_, label)| (*label).to_owned()).collect();
                    // Those with rows of their own, and those that keep them in a table that stays.
                    let own: Vec<String> = views
                        .iter()
                        .filter(|v| v.materialized && v.into.is_none())
                        .map(|v| v.label.clone())
                        .collect();
                    let into: Vec<String> = views.iter().filter_map(|v| v.into.clone()).collect();
                    let mut sub = Vec::new();
                    if !own.is_empty() {
                        sub.push(if names.len() == 1 {
                            "Its own rows go with it.".to_owned()
                        } else {
                            format!(
                                "The rows of {} go with {}.",
                                list(&own),
                                if own.len() == 1 { "it" } else { "them" }
                            )
                        });
                    }
                    if !into.is_empty() {
                        sub.push(format!("The rows it has written to {} stay.", list(&into)));
                    }
                    options.push(Opt {
                        which: Which::DropViews,
                        label: format!(
                            "Delete the view{} {} too",
                            if names.len() == 1 { "" } else { "s" },
                            list(&names)
                        ),
                        sub: (!sub.is_empty()).then(|| sub.join(" ")),
                        // The server doesn't ask for it, but would refuse rows from then on.
                        needed: !filling.is_empty(),
                        on: c.drop_views,
                    });
                    ready &= c.drop_views || filling.is_empty();
                    if c.drop_views {
                        gone = all.iter().map(|(name, _)| view_of(name)).collect();
                    }
                }
                if let Some(seconds) = kept.undrop {
                    let long = match seconds {
                        s if s >= 7200 => format!("{} hours", s / 3600),
                        s if s >= 120 => format!("{} minutes", s / 60),
                        60..=119 => "a minute".to_owned(),
                        s => format!("{s} seconds"),
                    };
                    paras.push(format!(
                        "For {long} after that, a SQL tab can bring it back: UNDROP TABLE {}",
                        D.qualified(&f.table)
                    ));
                }
            }
            if f.changes > 0 {
                paras.push(format!("Its {} thrown away.", staged_are(f.changes, "change")));
            }
            let foot =
                "ClickHouse makes each statement as it runs: none of it can be rolled back.".to_owned();
            let action =
                TableAction::Delete { cascade: false, views: gone, keys: Vec::new(), sequences: Vec::new() };
            (format!("Delete {label}?"), action, foot, "Stage delete")
        }
    };
    Content {
        title,
        paras,
        warns,
        options,
        sql: action.statements(D, &f.table),
        action,
        ready,
        bad_name,
        rolled_back: false,
        foot,
        ok,
    }
}

#[cfg(test)]
mod tests {
    use super::super::Rows;
    use super::*;
    use crate::db::can::Can;

    fn events() -> Facts {
        Facts {
            dialect: D,
            server: "ClickHouse",
            can: Can::of(D),
            table: TableRef { schema: Some("web".into()), name: "events".into(), is_view: false },
            label: "events".into(),
            rows: Rows::About(10_000_000),
            edits: 0,
            changes: 0,
            pointing: Vec::new(),
            closure: Vec::new(),
            chain: Vec::new(),
            views: Vec::new(),
            enforced: true,
            autoincrement: false,
            kept: Vec::new(),
            taken: vec!["visits".into()],
            unnamed: None,
            aimed: Vec::new(),
            sequences: Vec::new(),
            kept_by: None,
            elsewhere: Vec::new(),
        }
    }

    fn view(label: &str, query: &str, materialized: bool) -> Dependent {
        Dependent {
            name: format!("`web`.`{label}`"),
            label: label.into(),
            uses: Vec::new(),
            definition: query.into(),
            materialized,
            into: None,
        }
    }

    const HOURS: &str = "SELECT toStartOfHour(seen_at) AS hour FROM web.events GROUP BY hour";

    fn dialog(views: Vec<Dependent>, kept: Storage, pick: Pick, c: Choices, name: &str) -> Content {
        super::super::compose(&Facts { kept_by: Some((views, kept)), ..events() }, pick, &c, name)
    }

    /// The views that copy its rows follow it unless that's unticked; plain ones can't.
    #[test]
    fn a_renamed_table_takes_its_materialized_views_along() {
        let views = || {
            vec![
                view("by_hour", HOURS, true),
                view("recent", "SELECT * FROM web.events", false),
                view("secret", "", true),
            ]
        };
        let ask = |c| dialog(views(), Storage::default(), Pick::Rename, c, "seen");
        let on = ask(Choices::default());
        assert!(on.ready && on.options[0].on && !on.rolled_back);
        assert_eq!(on.options[0].label, "Point by_hour at the new name");
        assert_eq!(
            on.sql,
            [
                "RENAME TABLE `web`.`events` TO `web`.`seen`",
                "ALTER TABLE `web`.`by_hour` MODIFY QUERY SELECT toStartOfHour(seen_at) AS hour FROM web.`seen` \
                 GROUP BY hour",
            ]
        );
        assert_eq!(on.warns.len(), 2, "{:?}", on.warns);
        assert!(
            on.warns[0].starts_with("The materialized view secret copies each new row"),
            "{:?}",
            on.warns
        );
        assert!(on.warns[1].starts_with("The view recent uses events by name, and fails"), "{:?}", on.warns);
        let off = ask(Choices { leave_views: true, ..Choices::default() });
        assert!(off.ready && !off.options[0].on && off.sql.len() == 1);
        assert!(off.options[0].sub.as_deref().unwrap().contains("ClickHouse doesn't say so"));
        assert!(!dialog(views(), Storage::default(), Pick::Rename, Choices::default(), "visits").ready);
        // Another name to it.
        assert!(dialog(views(), Storage::default(), Pick::Rename, Choices::default(), "Visits").ready);
    }

    /// What needs it by its name stops a rename, and a delete that would have rows refused.
    #[test]
    fn a_table_others_need_by_its_name_keeps_it() {
        let filler = Filler { name: "`web`.`fills`".into(), label: "fills".into(), columns: Vec::new() };
        let filled = || Storage { filled_by: vec![filler.clone()], ..Storage::default() };
        let read = || Storage { needed_by: vec!["countries".into()], ..Storage::default() };
        let none = Choices::default();
        for pick in [Pick::Rename, Pick::Delete] {
            let by = dialog(Vec::new(), read(), pick, none, "seen");
            assert!(!by.ready && by.options.is_empty());
            assert!(by.warns[0].starts_with("The dictionary countries reads events, so ClickHouse won't"));
        }
        assert!(!dialog(Vec::new(), filled(), Pick::Rename, none, "seen").ready);
        let stays = dialog(Vec::new(), filled(), Pick::Delete, none, "");
        assert!(!stays.ready && stays.options[0].needed && stays.warns.len() == 1);
        let goes = dialog(Vec::new(), filled(), Pick::Delete, Choices { drop_views: true, ..none }, "");
        assert!(goes.ready);
        assert_eq!(goes.sql, ["DROP VIEW `web`.`fills`", "DROP TABLE `web`.`events`"]);
        // Emptying it takes nothing from any of them.
        assert!(dialog(Vec::new(), read(), Pick::Truncate, none, "").ready);
    }

    /// A view that reads two tables follows one of them in a commit, as the query it's given has the
    /// other by its old name: the server refuses it, with both renamed by then. And one that goes
    /// with another table isn't there to follow, or to be deleted again.
    #[test]
    fn a_view_two_tables_share_is_changed_once_in_a_commit() {
        let at = |name: &str| TableRef { schema: Some("web".into()), name: name.into(), is_view: false };
        let staged = |name: &str, action| Staged { table: at(name), label: name.into(), action };
        let by_hour = || view_of("`web`.`by_hour`");
        let follows = staged(
            "users",
            TableAction::Rename {
                to: "people".into(),
                views: vec![Repointed { view: "`web`.`by_hour`".into(), query: String::new() }],
            },
        );
        let goes = staged(
            "users",
            TableAction::Delete {
                cascade: false,
                views: vec![by_hour()],
                keys: Vec::new(),
                sequences: Vec::new(),
            },
        );
        let ask = |other: &Staged, pick, c| {
            let elsewhere = staged_views(std::slice::from_ref(other), &at("events"));
            let views = vec![view("by_hour", HOURS, true)];
            let facts = Facts { kept_by: Some((views, Storage::default())), elsewhere, ..events() };
            super::super::compose(&facts, pick, &c, "seen")
        };
        let both = ask(&follows, Pick::Rename, Choices::default());
        assert!(!both.ready);
        assert_eq!(
            both.warns,
            [
                "by_hour is to follow users to its new name too, and can only follow one table in a commit. Commit \
              that first."
            ]
        );
        let left = ask(&follows, Pick::Rename, Choices { leave_views: true, ..Choices::default() });
        assert!(left.ready && left.warns.is_empty() && left.sql.len() == 1);
        // What's staged on the table itself is what the dialog changes.
        assert!(staged_views(std::slice::from_ref(&follows), &at("users")).is_empty());

        let renamed = ask(&goes, Pick::Rename, Choices::default());
        assert!(renamed.ready && renamed.options.is_empty() && renamed.sql.len() == 1);
        let deleted = ask(&goes, Pick::Delete, Choices { drop_views: true, ..Choices::default() });
        assert!(deleted.ready && deleted.options.is_empty());
        assert_eq!(deleted.sql, ["DROP TABLE `web`.`events`"]);
    }

    #[test]
    fn a_delete_says_what_stays_and_for_how_long_it_can_come_back() {
        let kept = || Storage { undrop: Some(480), ..Storage::default() };
        let views = || vec![view("by_hour", HOURS, true)];
        let c = dialog(views(), kept(), Pick::Delete, Choices::default(), "");
        assert!(c.ready && c.warns.is_empty());
        assert_eq!(
            c.paras,
            [
                "events and its about 10,000,000 rows go, with its indexes.",
                "The materialized view by_hour reads events. It keeps the rows it has, but gets no new ones.",
                "For 8 minutes after that, a SQL tab can bring it back: UNDROP TABLE `web`.`events`",
            ]
        );
        assert_eq!(c.options[0].sub.as_deref(), Some("Its own rows go with it."));
        assert_eq!(c.sql, ["DROP TABLE `web`.`events`"]);
        let elsewhere = vec![Dependent { into: Some("hours".into()), ..view("by_hour", HOURS, true) }];
        let c = dialog(elsewhere, Storage::default(), Pick::Delete, Choices::default(), "");
        assert_eq!(c.options[0].sub.as_deref(), Some("The rows it has written to hours stay."));
        assert_eq!(c.paras.len(), 2, "nothing's said of bringing it back where it can't be");
    }
}
