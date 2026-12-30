//! How a column's values are made of a file's text, and whether they'd be what's written.
//!
//! ClickHouse changes what doesn't fit and says nothing: 300 in an `Int8` is 44, 31 February is
//! 2 March, 1.145 in a `Decimal(9, 2)` is 1.14, and a list with 300 in it has 44 there. Its
//! strict casts only refuse the first (all tried on 26.3 and 26.12, 29 Dec 2026). So before an
//! import, each value that isn't sure to stay as it is goes to the server in a SELECT that makes
//! it just as the INSERT will, and what comes back is held against what was written.
//!
//! Lists, maps and tuples are sent as JSON. No cast from text can be asked about one that may
//! not fit, as it fails the whole question, and 26.3 reads the numbers in one a step off.
//! `JSONExtract` does neither.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr};

use serde::de::IgnoredAny;

use crate::db::Failure;
use crate::db::dialect::{Dialect, unwrapped};
use crate::db::driver::Driver;
use crate::export::lists::{Lists, quoted};
use crate::export::{json_number, json_string};
use crate::import;

const D: Dialect = Dialect::Clickhouse;
/// How much of the values goes in one question, in bytes: past 256 KB of SQL the server wants a
/// setting for it.
const QUESTION: usize = 200_000;
/// How deep lists can be in one another.
const DEEPEST: usize = 64;

/// A column's type, as what makes its values.
pub(super) struct Made {
    /// Without what's round it: `String` for a `LowCardinality(Nullable(String))`.
    bare: String,
    pub(super) nullable: bool,
    lists: Option<Lists>,
}

/// What a list, a map or a tuple has in it, as it's written.
#[derive(Clone, Debug, PartialEq)]
enum Tree {
    Null,
    /// With quotes round it, or without.
    Word(String),
    Many(Vec<Tree>),
    /// A map, or a tuple whose parts are named.
    Pairs(Vec<(String, Tree)>),
}

impl Made {
    pub(super) fn of(type_name: &str) -> Self {
        let (whole, bare) = (type_name.trim(), unwrapped(type_name));
        let round = whole.find(bare).map_or("", |at| &whole[..at]);
        Made { nullable: round.contains("Nullable("), lists: Lists::of(whole), bare: bare.to_owned() }
    }

    /// What's sent for a value. `None` for one that can't be read as what the column holds.
    pub(super) fn sent(&self, text: &str) -> Option<String> {
        match &self.lists {
            Some(lists) => json(lists, &Tree::read(text)?, by_pairs(lists), 0),
            None => Some(scalar(&self.bare, text)),
        }
    }

    /// The SQL that makes it of `from`, a `Nullable(String)`.
    pub(super) fn sql(&self, from: &str) -> String {
        let t = D.text_literal(&self.bare);
        match &self.lists {
            Some(lists) if self.nullable => {
                format!("if({from} IS NULL, NULL, {})", self.of_json(lists, from))
            }
            Some(lists) => self.of_json(lists, &format!("assumeNotNull({from})")),
            // Told not to fail, where it's to be NULL when there's nothing.
            None if self.nullable => format!("accurateCastOrNull({from}, {t})"),
            None => format!("CAST({from}, {t})"),
        }
    }

    /// The SQL of a value for its column, that's read the same whatever is set. Below 26.12 a
    /// change goes on after the statement's over with none of the settings it was sent with, and
    /// `2026-12-01T10:00:00Z` held up the table's changes for good (29 Dec 2026).
    pub(super) fn literal(&self, text: &str) -> Option<String> {
        if let Some(lists) = &self.lists {
            return Some(self.of_json(lists, &D.text_literal(&self.sent(text)?)));
        }
        let Some(moment) = self.is_moment().then(|| Moment::read(text)).flatten() else {
            return Some(D.text_literal(&scalar(&self.bare, text)));
        };
        if !moment.zoned {
            return Some(D.text_literal(&moment.plain()));
        }
        let utc = D.text_literal(&moment.utc());
        Some(match moment.fraction.len() {
            0 => format!("parseDateTimeBestEffort({utc})"),
            digits => format!("parseDateTime64BestEffort({utc}, {})", digits.min(9)),
        })
    }

    fn of_json(&self, lists: &Lists, from: &str) -> String {
        if !by_pairs(lists) {
            return format!("JSONExtract({from}, {})", D.text_literal(&self.bare));
        }
        // It only knows maps by words. Others are made of a list of their pairs.
        let pairs = D.text_literal(&with_pairs(lists));
        format!("CAST(JSONExtract({from}, {pairs}), {})", D.text_literal(&self.bare))
    }

    /// Which of `values`, as they're sent, are to be asked about, and in which question.
    fn questions<'v>(&self, values: &[(usize, &'v str)]) -> Vec<Vec<(usize, &'v str)>> {
        let mut all: Vec<Vec<(usize, &str)>> = Vec::new();
        let mut size = 0;
        for &(at, value) in values {
            if all.is_empty() || size + value.len() > QUESTION {
                all.push(Vec::new());
                size = 0;
            }
            // As much again for what may be escaped would be more than there ever is.
            size += value.len() + 2;
            if let Some(last) = all.last_mut() {
                last.push((at, value));
            }
        }
        all
    }

    /// Asks, for each of `values`, whether there's a value at all, and it as text: in the
    /// column's own time zone, and in UTC where it's a time.
    fn question(&self, values: &[(usize, &str)]) -> String {
        let made = match &self.lists {
            Some(lists) => self.of_json(lists, "v"),
            None => format!("accurateCastOrNull(v, {})", D.text_literal(&self.bare)),
        };
        let utc = if self.is_moment() { ", 'UTC'" } else { "" };
        // One long text, as thousands of them in a list are slow to take apart.
        let all: Vec<&str> = values.iter().map(|(_, value)| *value).collect();
        format!(
            "SELECT r.1, r.2, r.3 FROM (SELECT arrayJoin(arrayMap(v -> ({made} IS NOT NULL, \
             toString({made}), toString({made}{utc})), splitByChar('\\0', {}))) AS r)",
            D.text_literal(&all.join("\0"))
        )
    }

    /// Whether it's a list, a map or a tuple.
    #[cfg(test)]
    pub(super) fn lists(&self) -> bool {
        self.lists.is_some()
    }

    pub(super) fn is_moment(&self) -> bool {
        self.lists.is_none() && self.bare.starts_with("DateTime")
    }

    /// Whether `stored`, as the server gives it, is what's `written`; `utc`, the same in UTC.
    pub(super) fn same(&self, written: &str, stored: &str, utc: &str) -> bool {
        match &self.lists {
            Some(lists) => {
                let both = Tree::read(written).zip(Tree::read(stored));
                both.is_some_and(|(written, stored)| same_lists(lists, &written, &stored, 0))
            }
            None if self.is_moment() => match Moment::read(written) {
                Some(moment) if moment.zoned => Moment::read(utc).is_some_and(|there| moment.at(&there)),
                Some(moment) => Moment::read(stored).is_some_and(|there| moment.at(&there)),
                None => false,
            },
            None => same_scalar(&self.bare, written, stored),
        }
    }
}

/// Which of `values` a column of this type wouldn't hold as they're written. The server is asked
/// in lookups, which only read.
pub(crate) async fn changed(
    server: &dyn Driver,
    type_name: &str,
    values: &[&str],
) -> Result<HashSet<usize>, Failure> {
    let made = Made::of(type_name);
    let unsure = |value: &str| made.lists.is_some() || !stays(&made.bare, value);
    let unsure: Vec<(usize, &str)> =
        values.iter().copied().enumerate().filter(|(_, value)| unsure(value)).collect();
    changed_there(server, &made, &unsure).await
}

/// The same of those that aren't sure to stay, each with its place among the rest.
pub(super) async fn changed_there(
    server: &dyn Driver,
    made: &Made,
    values: &[(usize, &str)],
) -> Result<HashSet<usize>, Failure> {
    let written: HashMap<usize, &str> = values.iter().copied().collect();
    let (mut changed, mut sent) = (HashSet::new(), Vec::new());
    for &(at, value) in values {
        match made.sent(value) {
            // It's what's between them in a question. No type but text could have one.
            Some(value) if !value.contains('\0') => sent.push((at, value)),
            _ => {
                changed.insert(at);
            }
        }
    }
    let sent: Vec<(usize, &str)> = sent.iter().map(|(at, value)| (*at, value.as_str())).collect();
    for question in made.questions(&sent) {
        let answers = server.lookup(made.question(&question)).await?;
        for (n, (at, _)) in question.iter().enumerate() {
            let there = answers.get(n).map(Vec::as_slice);
            let kept =
                matches!(there, Some([is, stored, utc]) if is == "1" && made.same(written[at], stored, utc));
            if !kept {
                changed.insert(*at);
            }
        }
    }
    Ok(changed)
}

/// Why a value can't go in the column `name`, where that can be told without asking: a number
/// that's too big or has too many digits, a day there isn't. `None` when it can, and when only the
/// server knows ([`changed`]).
pub(crate) fn misfit(name: &str, type_name: &str, value: &str) -> Option<String> {
    let (t, v) = (unwrapped(type_name), value.trim());
    if stays(t, value) || Lists::of(type_name).is_some() {
        return None;
    }
    let (kind, inside) = t.split_once('(').map_or((t, ""), |(name, rest)| (name, rest.trim_end_matches(')')));
    let label = D.type_label(type_name);
    let shown = short(value);
    let not = |what: &str| Some(format!("{shown} isn't {what}, which is what {name} ({label}) holds."));
    let becomes = |there: String| {
        Some(format!("{shown} doesn't fit in {name} ({label}): ClickHouse would store {there}."))
    };
    let bits = |prefix: &str| kind.strip_prefix(prefix)?.parse::<u32>().ok().filter(|bits| *bits <= 64);
    if let Some((bits, signed)) = bits("UInt").map(|b| (b, false)).or(bits("Int").map(|b| (b, true))) {
        if !import::whole(v) {
            return not("a whole number");
        }
        // Its last bits, as many as the column has.
        let last = v.parse::<i128>().ok()?.rem_euclid(1 << bits);
        let there = if signed && last >= 1 << (bits - 1) { last - (1 << bits) } else { last };
        return becomes(there.to_string());
    }
    match kind {
        "Decimal" => {
            if !import::number(v) {
                return not("a number");
            }
            let (_, scale) = inside.split_once(',')?;
            let scale: usize = scale.trim().parse().ok()?;
            let (whole, fraction) = v.split_once('.')?;
            if v.contains(['e', 'E']) || fraction.trim_end_matches('0').len() <= scale {
                return None;
            }
            let kept = fraction.get(..scale)?.trim_end_matches('0');
            becomes(match (kept, whole) {
                ("", "-0" | "") => "0".to_owned(),
                ("", _) => whole.to_owned(),
                _ => format!("{whole}.{kept}"),
            })
        }
        "Date" | "Date32" => {
            if a_day(v).is_some() {
                return None;
            }
            let there =
                days_past(v).map(|(y, m, d)| format!(": ClickHouse would store {y:04}-{m:02}-{d:02}"));
            Some(format!("{shown} isn't a date{}.", there.unwrap_or_default()))
        }
        _ => None,
    }
}

/// What a day past the end of its month is taken for: 31 February for 3 March.
fn days_past(v: &str) -> Option<(i64, i64, i64)> {
    let first = a_day(&format!("{}-01", v.get(..7)?))?;
    let past: i64 =
        v.get(7..)?.strip_prefix('-').filter(|d| d.len() == 2 && import::digits(d))?.parse().ok()?;
    (29..=31).contains(&past).then(|| day(days(first.0, first.1, 1) + past - 1))
}

/// A value in a message: as much of it as fits in one.
pub(super) fn short(value: &str) -> String {
    const MOST: usize = 60;
    let line = value.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(MOST) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None if line.is_empty() => "Empty text".to_owned(),
        None => line,
    }
}

/// Whether a value is sure to be stored as it's written, without asking: most are, and a large
/// file has millions of them.
pub(super) fn stays(t: &str, value: &str) -> bool {
    let v = value.trim();
    let (name, inside) = t.split_once('(').map_or((t, ""), |(name, rest)| (name, rest.trim_end_matches(')')));
    let bits = |prefix: &str| t.strip_prefix(prefix)?.parse::<u32>().ok().filter(|bits| *bits <= 128);
    if t == "String" {
        return true;
    }
    if let Some(bits) = bits("UInt") {
        return import::whole(v)
            && !v.starts_with('-')
            && v.parse::<u128>().is_ok_and(|n| n <= u128::MAX >> (128 - bits));
    }
    if let Some(bits) = bits("Int") {
        let most = i128::MAX >> (128 - bits);
        return import::whole(v) && v.parse::<i128>().is_ok_and(|n| (-most - 1..=most).contains(&n));
    }
    let double = |least: f64, most: f64| {
        import::number(v)
            && v.parse::<f64>().is_ok_and(|n| {
                (least..most).contains(&n.abs()) || (n == 0.0 && import::significant(v).0.is_empty())
            })
    };
    match name {
        "Float64" => double(1e-300, 1e300),
        "Float32" => double(1e-37, 1e38),
        "Decimal" => {
            let digits = inside.split_once(',').map(|(p, s)| (p.trim().parse(), s.trim().parse()));
            let Some((Ok(precision), Ok(scale))) = digits else { return false };
            let (precision, scale): (usize, usize) = (precision, scale);
            let (int, fraction) = v
                .trim_start_matches(['-', '+'])
                .split_once('.')
                .unwrap_or((v.trim_start_matches(['-', '+']), ""));
            import::number(v)
                && !v.contains(['e', 'E'])
                && fraction.len() <= scale
                && int.trim_start_matches('0').len() <= precision.saturating_sub(scale)
        }
        "Bool" => matches!(v, "true" | "false" | "1" | "0"),
        // Its words were looked at with the rest of what's told without asking.
        "Enum8" | "Enum16" => import::words(t, D).iter().any(|word| word == value),
        "Date" => a_day(v).is_some_and(|(year, ..)| (1971..=2148).contains(&year)),
        "Date32" => a_day(v).is_some_and(|(year, ..)| (1901..=2298).contains(&year)),
        "UUID" => import::uuid(v),
        _ => false,
    }
}

/// What's sent for a value of a type that's no list.
fn scalar(t: &str, text: &str) -> String {
    match t.split('(').next().unwrap_or(t) {
        // Spaces are theirs.
        "String" | "FixedString" | "Enum8" | "Enum16" | "JSON" => text.to_owned(),
        // In UTC, as an offset is written in more ways than it reads.
        "DateTime" | "DateTime64" => match Moment::read(text) {
            Some(moment) if moment.zoned => moment.utc(),
            _ => text.trim().to_owned(),
        },
        _ => text.trim().to_owned(),
    }
}

fn same_scalar(t: &str, written: &str, stored: &str) -> bool {
    let (w, s) = (written.trim(), stored.trim());
    let name = t.split('(').next().unwrap_or(t);
    let float = |v: &str| {
        v.parse::<f64>().ok().filter(|n| n.is_finite() || !v.contains(|c: char| c.is_ascii_digit()))
    };
    // As near as the numbers of its size are to one another.
    let near = |step: f64| match (float(w), float(s)) {
        (Some(a), Some(b)) => a == b || (a.is_nan() && b.is_nan()) || (a - b).abs() <= a.abs() * step,
        _ => false,
    };
    match name {
        "String" | "Enum8" | "Enum16" => written == stored,
        // Filled up with these.
        "FixedString" => written.trim_end_matches('\0') == stored.trim_end_matches('\0'),
        "Float64" => near(f64::EPSILON * 2.0),
        "Float32" => near(f64::from(f32::EPSILON)),
        "BFloat16" => near(1.0 / 128.0),
        _ if name.starts_with("Int") || name.starts_with("UInt") || name.starts_with("Decimal") => {
            let zero = |v: &str| import::significant(v).0.is_empty();
            import::number(w)
                && import::number(s)
                && import::significant(w) == import::significant(s)
                && (zero(w) || w.starts_with('-') == s.starts_with('-'))
        }
        "Bool" => import::boolean(D, w).is_some_and(|b| Some(b) == import::boolean(D, s)),
        "DateTime" | "DateTime64" => match (Moment::read(w), Moment::read(s)) {
            // In a list there's only the one text to go by: its own zone, which has to be said.
            (Some(moment), Some(there)) => (!moment.zoned || t.ends_with("'UTC')")) && moment.at(&there),
            _ => false,
        },
        "Time" | "Time64" => ends_alike(w, s),
        "UUID" => w.replace('-', "").eq_ignore_ascii_case(&s.replace('-', "")),
        "IPv4" => w.parse::<Ipv4Addr>().is_ok_and(|w| s.parse() == Ok(w)),
        "IPv6" => {
            let v6 = |v: &str| {
                v.parse::<Ipv6Addr>().ok().or_else(|| v.parse::<Ipv4Addr>().ok().map(|v| v.to_ipv6_mapped()))
            };
            v6(w).is_some_and(|w| v6(s) == Some(w))
        }
        // Its times are written another way, and what's null is left out. That it's an object
        // is all there is to ask.
        "JSON" => true,
        _ => w == s,
    }
}

/// The same but for zeros at the end of a fraction.
fn ends_alike(a: &str, b: &str) -> bool {
    let bare = |v: &str| match v.split_once('.') {
        Some((clock, fraction)) => (clock.to_owned(), fraction.trim_end_matches('0').to_owned()),
        None => (v.to_owned(), String::new()),
    };
    bare(a) == bare(b)
}

/// `2026-02-28`, if there's such a day.
fn a_day(v: &str) -> Option<(i64, i64, i64)> {
    let digits =
        |s: &str, len: usize| (s.len() == len && import::digits(s)).then(|| s.parse::<i64>().ok())?;
    let mut parts = v.split('-');
    let (y, m, d) = (digits(parts.next()?, 4)?, digits(parts.next()?, 2)?, digits(parts.next()?, 2)?);
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let long = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    (parts.next().is_none() && (1..=long).contains(&d)).then_some((y, m, d))
}

/// A date and time as it's written, to the last digit of its fraction.
#[derive(Clone, Debug, PartialEq)]
struct Moment {
    /// Seconds since 1970, in its own zone, or in UTC when it says how far that is.
    seconds: i64,
    fraction: String,
    zoned: bool,
}

impl Moment {
    fn read(text: &str) -> Option<Self> {
        let text = text.trim();
        let (day, clock) = text.split_once([' ', 'T']).unwrap_or((text, "00:00:00"));
        let (y, m, d) = a_day(day)?;
        // How far from UTC it is: Z, +02, +02:00 or -0530.
        let clock = clock.trim();
        let (clock, offset) = match (clock.strip_suffix('Z'), clock.find(['+', '-'])) {
            (Some(clock), _) => (clock, Some(0)),
            (None, Some(at)) => (&clock[..at], Some(offset(&clock[at..])?)),
            (None, None) => (clock, None),
        };
        let (clock, fraction) = clock.trim().split_once('.').unwrap_or((clock.trim(), ""));
        let mut parts = clock.split(':');
        let mut part = |most: i64| {
            let digits = parts.next().filter(|p| p.len() == 2 && import::digits(p))?;
            digits.parse::<i64>().ok().filter(|n| *n <= most)
        };
        let (hours, minutes) = (part(23)?, part(59)?);
        let seconds = if clock.len() > 5 { part(59)? } else { 0 };
        if parts.next().is_some() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(Moment {
            seconds: days(y, m, d) * 86_400 + hours * 3600 + minutes * 60 + seconds - offset.unwrap_or(0),
            fraction: fraction.trim_end_matches('0').to_owned(),
            zoned: offset.is_some(),
        })
    }

    fn at(&self, there: &Moment) -> bool {
        self.seconds == there.seconds && self.fraction == there.fraction
    }

    fn utc(&self) -> String {
        format!("{}Z", self.plain())
    }

    fn plain(&self) -> String {
        let (y, m, d) = day(self.seconds.div_euclid(86_400));
        let clock = self.seconds.rem_euclid(86_400);
        let point = if self.fraction.is_empty() { "" } else { "." };
        format!(
            "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}{point}{}",
            clock / 3600,
            clock / 60 % 60,
            clock % 60,
            self.fraction
        )
    }
}

/// `+02`, `+02:00` or `-0530` in seconds.
fn offset(text: &str) -> Option<i64> {
    let (sign, rest) = (if text.starts_with('-') { -1 } else { 1 }, text.get(1..)?.replace(':', ""));
    let digits = matches!(rest.len(), 2 | 4) && import::digits(&rest);
    let (hours, minutes) = digits.then(|| rest.split_at(2))?;
    let minutes = if minutes.is_empty() { 0 } else { minutes.parse::<i64>().ok()? };
    Some(sign * (hours.parse::<i64>().ok()? * 3600 + minutes * 60))
}

/// Days since 1970, and back. By way of years that start in March, whose last day is the one
/// that comes and goes.
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let (era, month) = (y.div_euclid(400), (m + 9) % 12);
    let year = y.rem_euclid(400);
    era * 146_097 + year * 365 + year / 4 - year / 100 + (153 * month + 2) / 5 + d - 1 - 719_468
}

fn day(days: i64) -> (i64, i64, i64) {
    let since = days + 719_468;
    let (era, of_era) = (since.div_euclid(146_097), since.rem_euclid(146_097));
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let month = (5 * of_year + 2) / 153;
    let m = if month < 10 { month + 3 } else { month - 9 };
    (year + era * 400 + i64::from(m <= 2), m, of_year - (153 * month + 2) / 5 + 1)
}

/// Whether a map somewhere in it has keys that aren't text.
fn by_pairs(lists: &Lists) -> bool {
    match lists {
        Lists::Plain(_) | Lists::Json => false,
        Lists::List(of) => by_pairs(of),
        Lists::Map(key, of) => unwrapped(key) != "String" || by_pairs(of),
        Lists::Tuple(parts) => parts.iter().any(|(_, of)| by_pairs(of)),
    }
}

/// Its type, with each map in it a list of pairs.
fn with_pairs(lists: &Lists) -> String {
    match lists {
        Lists::Plain(t) => t.clone(),
        Lists::Json => "JSON".to_owned(),
        Lists::List(of) => format!("Array({})", with_pairs(of)),
        Lists::Map(key, of) => format!("Array(Tuple({key}, {}))", with_pairs(of)),
        Lists::Tuple(parts) => {
            let part = |(name, of): &(Option<String>, Lists)| match name {
                Some(name) => format!("{} {}", D.quote(name), with_pairs(of)),
                None => with_pairs(of),
            };
            format!("Tuple({})", parts.iter().map(part).collect::<Vec<_>>().join(", "))
        }
    }
}

/// As JSON for the server; with `pairs`, each map is a list of its keys and values.
fn json(lists: &Lists, tree: &Tree, pairs: bool, depth: usize) -> Option<String> {
    if depth > DEEPEST {
        return None;
    }
    let many = |all: Vec<String>| format!("[{}]", all.join(","));
    match (lists, tree) {
        (Lists::Plain(_) | Lists::Json, Tree::Null) => Some("null".to_owned()),
        (Lists::Plain(t), Tree::Word(word)) => {
            let (t, sent) = (unwrapped(t), scalar(unwrapped(t), word));
            // Digits past what a double has are only kept in words.
            let bare = (t.starts_with("Float") || t == "BFloat16") && json_number(&sent)
                || t == "Bool" && matches!(sent.as_str(), "true" | "false");
            Some(if bare { sent } else { json_string(&sent) })
        }
        (Lists::Json, Tree::Word(word)) => {
            serde_json::from_str::<IgnoredAny>(word).is_ok().then(|| word.clone())
        }
        (Lists::List(of), Tree::Many(all)) => {
            all.iter().map(|one| json(of, one, pairs, depth + 1)).collect::<Option<_>>().map(many)
        }
        (Lists::Map(key, of), Tree::Pairs(all)) => {
            let one = |(k, v): &(String, Tree)| {
                let (k, v) = (json_string(&scalar(unwrapped(key), k)), json(of, v, pairs, depth + 1)?);
                Some(if pairs { format!("[{k},{v}]") } else { format!("{k}:{v}") })
            };
            let all: Vec<String> = all.iter().map(one).collect::<Option<_>>()?;
            Some(if pairs { many(all) } else { format!("{{{}}}", all.join(",")) })
        }
        (Lists::Tuple(parts), tree) => {
            let all = in_order(parts, tree)?;
            let one = |((_, of), tree): (&(Option<String>, Lists), &Tree)| json(of, tree, pairs, depth + 1);
            parts.iter().zip(all).map(one).collect::<Option<_>>().map(many)
        }
        _ => None,
    }
}

/// A tuple's values in the order of its parts, which may be written by their names.
fn in_order<'t>(parts: &[(Option<String>, Lists)], tree: &'t Tree) -> Option<Vec<&'t Tree>> {
    match tree {
        Tree::Many(all) if all.len() == parts.len() => Some(all.iter().collect()),
        Tree::Pairs(all) if all.len() == parts.len() => parts
            .iter()
            .map(|(name, _)| all.iter().find(|(n, _)| Some(n) == name.as_ref()).map(|(_, value)| value))
            .collect(),
        _ => None,
    }
}

fn same_lists(lists: &Lists, written: &Tree, stored: &Tree, depth: usize) -> bool {
    if depth > DEEPEST {
        return false;
    }
    match (lists, written, stored) {
        (Lists::Plain(_) | Lists::Json, Tree::Null, Tree::Null) => true,
        (Lists::Plain(t), Tree::Word(w), Tree::Word(s)) => same_scalar(unwrapped(t), w, s),
        (Lists::Json, Tree::Word(_), Tree::Word(_)) => true,
        (Lists::List(of), Tree::Many(w), Tree::Many(s)) => {
            w.len() == s.len() && w.iter().zip(s).all(|(w, s)| same_lists(of, w, s, depth + 1))
        }
        (Lists::Map(key, of), Tree::Pairs(w), Tree::Pairs(s)) => {
            let one = |((wk, w), (sk, s)): (&(String, Tree), &(String, Tree))| {
                same_scalar(unwrapped(key), wk, sk) && same_lists(of, w, s, depth + 1)
            };
            w.len() == s.len() && w.iter().zip(s).all(one)
        }
        (Lists::Tuple(parts), w, s) => match in_order(parts, w).zip(in_order(parts, s)) {
            Some((w, s)) => parts
                .iter()
                .zip(w.into_iter().zip(s))
                .all(|((_, of), (w, s))| same_lists(of, w, s, depth + 1)),
            None => false,
        },
        _ => false,
    }
}

impl Tree {
    /// Of a list as ClickHouse writes it, `['a',NULL]`, `{'k':1}` or `(1,'a')`, or as JSON, with
    /// or without spaces between.
    fn read(text: &str) -> Option<Tree> {
        let (tree, rest) = Self::value(text.trim_start(), 0)?;
        rest.trim().is_empty().then_some(tree)
    }

    fn value(text: &str, depth: usize) -> Option<(Tree, &str)> {
        if depth > DEEPEST {
            return None;
        }
        match text.chars().next()? {
            '\'' | '"' => {
                let (word, rest) = in_quotes(text)?;
                Some((Tree::Word(word), rest))
            }
            open @ ('[' | '(') => {
                let close = if open == '[' { ']' } else { ')' };
                let mut all = Vec::new();
                let rest = each(&text[1..], close, |rest| {
                    let (one, rest) = Self::value(rest, depth + 1)?;
                    all.push(one);
                    Some(rest)
                })?;
                Some((Tree::Many(all), rest))
            }
            '{' => {
                let mut all = Vec::new();
                let rest = each(&text[1..], '}', |rest| {
                    let (key, rest) = if rest.starts_with(['\'', '"']) {
                        in_quotes(rest)?
                    } else {
                        let (key, rest) = rest.split_at(rest.find(':')?);
                        (key.trim().to_owned(), rest)
                    };
                    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
                    let (value, rest) = Self::value(rest, depth + 1)?;
                    all.push((key, value));
                    Some(rest)
                })?;
                Some((Tree::Pairs(all), rest))
            }
            _ => {
                let ends = |c: char| matches!(c, ',' | ']' | '}' | ')') || c.is_whitespace();
                let (bare, rest) = text.split_at(text.find(ends).unwrap_or(text.len()));
                let odd = |c: char| !c.is_ascii_alphanumeric() && !['+', '-', '.', '_'].contains(&c);
                match bare {
                    _ if bare.is_empty() || bare.contains(odd) => None,
                    "NULL" | "null" => Some((Tree::Null, rest)),
                    _ => Some((Tree::Word(bare.to_owned()), rest)),
                }
            }
        }
    }
}

/// Has `one` read each value up to the closing mark, and gives what's after that.
fn each<'t>(text: &'t str, close: char, mut one: impl FnMut(&'t str) -> Option<&'t str>) -> Option<&'t str> {
    let mut rest = text.trim_start();
    if let Some(rest) = rest.strip_prefix(close) {
        return Some(rest);
    }
    loop {
        rest = one(rest)?.trim_start();
        if let Some(rest) = rest.strip_prefix(close) {
            return Some(rest);
        }
        rest = rest.strip_prefix(',')?.trim_start();
    }
}

/// The words in quotes `text` starts with, ClickHouse's or JSON's, and what's after them.
fn in_quotes(text: &str) -> Option<(String, &str)> {
    if text.starts_with('\'') {
        return quoted(text);
    }
    let mut words = serde_json::Deserializer::from_str(text).into_iter::<String>();
    let word = words.next()?.ok()?;
    let end = words.byte_offset();
    Some((word, &text[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moment_is_the_same_however_it_s_written() {
        let read = |text: &str| Moment::read(text).unwrap_or_else(|| panic!("{text}"));
        for same in ["2026-03-01T01:30:00+02:00", "2026-03-01 01:30:00+02", "2026-02-28T18:00:00-0530"] {
            assert_eq!(read(same).utc(), "2026-02-28 23:30:00Z", "{same}");
        }
        assert_eq!(read("2024-02-29T00:00:00.1200Z").utc(), "2024-02-29 00:00:00.12Z");
        assert_eq!(read("1969-12-31 23:59:59Z").seconds, -1);
        assert_eq!(read("2026-01-02").seconds, read("2026-01-02 00:00").seconds);
        assert!(!read("2026-01-02 03:04:05").zoned);
        for not in
            ["2026-02-29", "2026-13-01", "2026-01-02 24:00:00", "2026-01-02 03:04:60", "02/01/2026", "x"]
        {
            assert_eq!(Moment::read(not), None, "{not}");
        }
        // Every day there and back, over a few centuries.
        for n in -80_000..140_000 {
            let (y, m, d) = day(n);
            assert_eq!(days(y, m, d), n);
            assert_eq!(a_day(&format!("{y:04}-{m:02}-{d:02}")), Some((y, m, d)));
        }
    }

    #[test]
    fn lists_are_sent_as_json() {
        for (t, text, sent) in [
            ("Array(Int8)", "[1,2]", r#"["1","2"]"#),
            ("Array(Int8)", " [1, 2 ] ", r#"["1","2"]"#),
            ("Array(Float64)", "[1.14, nan]", r#"[1.14,"nan"]"#),
            ("Array(Nullable(String))", r#"['it\'s',NULL,"b\"c"]"#, r#"["it's",null,"b\"c"]"#),
            ("Array(Bool)", "[true,false]", "[true,false]"),
            ("Map(String, UInt8)", "{'a':1, \"b\": 2}", r#"{"a":"1","b":"2"}"#),
            ("Map(UInt8, String)", "{1:'x'}", r#"[["1","x"]]"#),
            ("Tuple(a Int8, b String)", "(1,'x')", r#"["1","x"]"#),
            ("Tuple(a Int8, b String)", r#"{"b": "x", "a": 1}"#, r#"["1","x"]"#),
            ("Array(Tuple(a Int8, b Array(Int8)))", "[(1,[2])]", r#"[["1",["2"]]]"#),
            ("Point", "(1.5,2)", "[1.5,2]"),
            ("Array(DateTime)", "['2026-01-02T03:04:05+02:00']", r#"["2026-01-02 01:04:05Z"]"#),
            ("Array(JSON)", r#"['{"a":1}']"#, r#"[{"a":1}]"#),
        ] {
            assert_eq!(Made::of(t).sent(text).as_deref(), Some(sent), "{t} {text}");
        }
        for (t, text) in [
            ("Array(Int8)", "1"),
            ("Array(Int8)", ""),
            ("Array(Int8)", "[1"),
            ("Array(Int8)", "[1,]"),
            ("Array(Int8)", "[1]x"),
            ("Array(Int8)", "{'a':1}"),
            ("Array(Int8)", "[[1]]"),
            ("Map(String, UInt8)", "['a']"),
            ("Tuple(Int8, Int8)", "(1)"),
            ("Tuple(a Int8, b Int8)", "{'a':1,'c':2}"),
            ("Array(JSON)", "['{']"),
        ] {
            assert_eq!(Made::of(t).sent(text), None, "{t} {text}");
        }
        let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
        assert_eq!(Made::of("Array(Int8)").sent(&deep), None);
    }

    #[test]
    fn a_column_s_values_are_made_by_its_type() {
        for (t, sql) in [
            ("Int8", "CAST(c1, 'Int8')"),
            ("Nullable(Int8)", "accurateCastOrNull(c1, 'Int8')"),
            ("LowCardinality(String)", "CAST(c1, 'String')"),
            ("LowCardinality(Nullable(String))", "accurateCastOrNull(c1, 'String')"),
            (r"Enum8('it\'s' = 1)", r"CAST(c1, 'Enum8(''it\\''s'' = 1)')"),
            ("Array(Int8)", "JSONExtract(assumeNotNull(c1), 'Array(Int8)')"),
            (
                "Map(LowCardinality(String), Int8)",
                "JSONExtract(assumeNotNull(c1), 'Map(LowCardinality(String), Int8)')",
            ),
            (
                "Map(Date, Int8)",
                "CAST(JSONExtract(assumeNotNull(c1), 'Array(Tuple(Date, Int8))'), 'Map(Date, Int8)')",
            ),
            ("Nullable(Tuple(Int8))", "if(c1 IS NULL, NULL, JSONExtract(c1, 'Tuple(Int8)'))"),
        ] {
            assert_eq!(Made::of(t).sql("c1"), sql, "{t}");
        }
    }
}
