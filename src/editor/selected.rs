//! What a query's SELECT says of the rest of it: the columns its `*` stands for, and the names it
//! gives its own items, which ORDER BY, GROUP BY and HAVING can go by.

use std::ops::Range;

use super::complete::{Found, Suggestion, SuggestionKind};
use super::functions;
use super::here::Here;
use super::matching::Typed;
use super::scope::{Blocks, Named, innermost_open, is, is_any, is_name, item_name, select_items, unquote};
use super::sql::{Dialect, Kind, Token};

/// The `*` right before `cursor`, by index, where it stands for columns: `select *`, `a, o.*`. Not
/// `count(*)`, `price * 2`, nor one that goes on to say which it leaves out (`* except (id)`).
pub fn star_at(text: &str, words: &[&Token], cursor: usize, blocks: &Blocks) -> Option<usize> {
    let star = words.iter().position(|t| t.range.end == cursor).filter(|i| is(text, words.get(*i), "*"))?;
    let at = |back: usize| star.checked_sub(back).and_then(|i| words.get(i));
    let of_a_table = is(text, at(1), ".") && is_name(at(2));
    // `distinct on (id) *`
    let after_on = is(text, at(1), ")") && !is_operand(text, words, star);
    if !of_a_table && !after_on && !is_any(text, at(1), &["SELECT", "DISTINCT", "ALL", ","]) {
        return None;
    }
    let own = |i: &usize| blocks.at(*i) == blocks.at(star);
    let begins = ["SELECT", "FROM", "BY", "RETURNING", "SET", "VALUES", "WHERE"];
    let part = (0..star).rev().filter(own).find(|i| is_any(text, words.get(*i), &begins))?;
    let ends = [",", ")", "FROM", "INTO", "WHERE", "GROUP", "ORDER", "LIMIT", "UNION"];
    let next = words.get(star + 1);
    let is_all = next.is_none() || is_any(text, next, &ends);
    (is(text, words.get(part), "SELECT") && is_all).then_some(star)
}

/// Whether what's before the `*` at `star` is multiplied by it: its bracket isn't DISTINCT ON's.
fn is_operand(text: &str, words: &[&Token], star: usize) -> bool {
    let mut depth = 0;
    let open = words[..star].iter().rposition(|t| {
        depth += i32::from(is(text, Some(t), ")")) - i32::from(is(text, Some(t), "("));
        depth == 0
    });
    open.and_then(|open| open.checked_sub(1)).is_none_or(|on| !is(text, words.get(on), "ON"))
}

/// A line of the SQL is no longer than this once the columns are in it, if that can be.
const LINE: usize = 100;

/// Where a clause is that can go by a name the SELECT gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    OrderBy,
    GroupBy,
    Having,
}

impl Here<'_> {
    /// The columns that the `*` at `star` stands for, to go where it is, or where it is with its
    /// table's name. `None` while they aren't all known.
    pub fn all_columns(&self, star: usize) -> Option<(Range<usize>, Suggestion)> {
        let (text, words) = (self.text, self.words);
        let end = words[star].range.end;
        let (start, columns) = if star > 0 && is(text, words.get(star - 1), ".") {
            let mut first = star - 2;
            while first >= 2 && is(text, words.get(first - 1), ".") && is_name(words.get(first - 2)) {
                first -= 2;
            }
            let name: String = words[first..star - 1].iter().map(|t| &text[t.range.clone()]).collect();
            let schema = self.tables.schema;
            // Of two called `orders`, in two schemas, it's the one that's written so.
            let written = |t: &&Named| t.called().is_some_and(|called| called.eq_ignore_ascii_case(&name));
            let table = if first == star - 2 {
                self.scope.find(&unquote(&name), self.block, schema)
            } else {
                self.scope.in_sight(self.block).into_iter().find(written)
            };
            let columns = table?.in_star(schema, self.dialect)?;
            let column =
                |(column, _): (String, String)| format!("{name}.{}", self.dialect.identifier(&column));
            (words[first].range.start, columns.into_iter().map(column).collect::<Vec<_>>())
        } else {
            (words[star].range.start, self.scope.starred(text, words, self.block, self.tables)?)
        };
        let detail =
            if columns.len() == 1 { "1 column".into() } else { format!("{} columns", columns.len()) };
        let laid_out = in_lines(&text[..start], &columns);
        let item = Suggestion::new(laid_out, SuggestionKind::Column, detail);
        Some((start..end, Suggestion { shown: Some(columns.join(", ")), ..item }))
    }

    /// The names that the SELECT gives its items (`sum(total) as spent`), where one can come here:
    /// in ORDER BY, GROUP BY and HAVING, as far as the database takes them there. The word that's
    /// being typed ends at `end`.
    pub fn given(&self, typed: &Typed, end: usize) -> Vec<Found> {
        self.names_given(typed, end).unwrap_or_default()
    }

    fn names_given(&self, typed: &Typed, end: usize) -> Option<Vec<Found>> {
        let (text, before) = (self.text, self.before);
        let blocks = &self.scope.blocks;
        let query = blocks.query_of(text, self.words, self.block)?;
        // The words of the query itself, or of all those a UNION puts together, in no brackets.
        let last = (0..before.len()).rev().find(|i| blocks.at(*i) == query)?;
        let open = innermost_open(text, &before[..last]);
        let first = open.map_or(0, |open| open + 1);
        let mut depth = 0;
        let level: Vec<usize> = (first..before.len())
            .filter(|i| {
                depth -= i32::from(is(text, before.get(*i), ")"));
                let own = depth == 0;
                depth += i32::from(is(text, before.get(*i), "("));
                own && before[*i].kind == Kind::Keyword
            })
            .collect();
        let part = level.iter().rev().find_map(|i| {
            let by = is(text, before.get(i + 1), "BY");
            match text[before[*i].range.clone()].to_ascii_uppercase().as_str() {
                "ORDER" if by => Some(Some(Part::OrderBy)),
                "GROUP" if by => Some(Some(Part::GroupBy)),
                "HAVING" => Some(Some(Part::Having)),
                "SELECT" | "FROM" | "WHERE" | "LIMIT" | "OFFSET" | "WINDOW" | "UNION" | "FETCH" | "FOR" => {
                    Some(None)
                }
                _ => None,
            }
        })??;
        // Alone, it's all that's sorted or grouped by.
        let next = self.words.iter().find(|t| t.range.start >= end);
        let ends =
            next.is_none_or(|t| t.kind == Kind::Keyword || matches!(&text[t.range.clone()], "," | ")"));
        let alone = ends && self.block == query && is_any(text, before.last(), &["BY", ","]);
        let mut selects = level.iter().filter(|i| is(text, before.get(**i), "SELECT"));
        // What a UNION gives is called as its first query says, and sorted as a whole. ClickHouse
        // sorts only the last.
        let whole = part == Part::OrderBy && self.dialect != Dialect::Clickhouse;
        let select = if whole { selects.next() } else { selects.next_back() }?;
        let items = select_items(text, &before[*select..])?;
        let names = items.iter().filter_map(|item| {
            let (name, _) = item_name(text, item).filter(|(_, given)| *given)?;
            let of_many = (0..item.len()).any(|i| {
                is(text, item.get(i + 1), "(")
                    && !functions::is_of_a_row(&text[item[i].range.clone()], self.dialect)
            });
            if !takes_a_given_name(self.dialect, part, alone, of_many) {
                return None;
            }
            // As it's written there: PostgreSQL makes `Spent` small unless it's in quotes.
            let written = &text[name.range.clone()];
            let how = typed.how(&unquote(written))?;
            Some(Found { how, item: Suggestion::new(written.to_owned(), SuggestionKind::Column, "alias") })
        });
        Some(names.collect())
    }

    /// Whether the name of a table to read or change comes next, right after the word that says so:
    /// FROM, JOIN, UPDATE, INSERT INTO, or a comma in FROM. Not a new table's name, nor a FROM that's
    /// about something else (`revoke select on orders from`, `extract(year from`).
    pub fn table_is_due(&self) -> bool {
        let (text, before) = (self.text, self.before);
        let blocks = &self.scope.blocks;
        let Some(last) = before.len().checked_sub(1) else { return false };
        let has = |words: &[&str], end: usize| {
            (0..end).any(|i| blocks.at(i) == self.block && is_any(text, before.get(i), words))
        };
        let reads = |from: usize| {
            let begins = from == 0 || is(text, before.get(from - 1), "(");
            blocks.names_a_table(text, before, from)
                && (begins || has(&["SELECT", "DELETE", "UPDATE"], from) && !has(&["REVOKE"], from))
        };
        let previous = last.checked_sub(1).and_then(|i| before.get(i));
        if is(text, before.get(last), ",") {
            let from = blocks.keyword_before(text, before, last);
            return from.is_some_and(|from| {
                blocks.at(from) == self.block && is(text, before.get(from), "FROM") && reads(from)
            });
        }
        if before[last].kind != Kind::Keyword || blocks.at(last) != self.block {
            return false;
        }
        match text[before[last].range.clone()].to_ascii_uppercase().as_str() {
            "FROM" => reads(last),
            // ClickHouse's ARRAY JOIN is of a column.
            "JOIN" => !is(text, previous, "ARRAY"),
            "INTO" => has(&["INSERT", "REPLACE", "MERGE"], last) && !has(&["SELECT"], last),
            "UPDATE" => {
                let begins = [")", "EXPLAIN", "ANALYZE", "VERBOSE"];
                blocks.names_a_table(text, before, last) && (last == 0 || is_any(text, previous, &begins))
            }
            _ => false,
        }
    }
}

/// Whether a name the SELECT gives can be used there: `alone`, or in a larger expression. `of_many`:
/// it's of what's worked out from many rows, `count(*) as n`. Tests ask each database.
fn takes_a_given_name(dialect: Dialect, part: Part, alone: bool, of_many: bool) -> bool {
    match (part, dialect) {
        // Nothing can be grouped by what's worked out from the groups.
        (Part::GroupBy, _) => alone && !of_many,
        (Part::OrderBy | Part::Having, Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse) => true,
        // MariaDB doesn't take one of many rows in an expression.
        (Part::OrderBy, Dialect::Mysql) => alone || !of_many,
        (Part::Having, Dialect::Mysql) => true,
        (Part::OrderBy, Dialect::Postgres) => alone,
        (Part::Having, Dialect::Postgres) => false,
    }
}

/// `columns` with commas between, to go in after `before`: on lines that aren't too long, each
/// begun where the first column is.
fn in_lines(before: &str, columns: &[String]) -> String {
    let line = &before[before.rfind('\n').map_or(0, |at| at + 1)..];
    let blank = |c: char| if c == '\t' { '\t' } else { ' ' };
    let mut indent: String = line.chars().map(blank).collect();
    if indent.chars().count() > LINE / 2 {
        indent = line.chars().take_while(|c| c.is_whitespace()).chain("    ".chars()).collect();
    }
    let mut out = String::new();
    let mut length = line.chars().count();
    for (i, column) in columns.iter().enumerate() {
        let wide = column.chars().count();
        if i > 0 {
            out.push(',');
            length += 1;
            if length + 1 + wide > LINE {
                out.push('\n');
                out.push_str(&indent);
                length = indent.chars().count();
            } else {
                out.push(' ');
                length += 1;
            }
        }
        out.push_str(column);
        length += wide;
    }
    out
}

#[cfg(test)]
mod tests;
