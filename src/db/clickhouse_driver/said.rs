//! What a server says went wrong, and what's told of it.
//!
//! ClickHouse says it as `Code: 62. DB::Exception: Syntax error: … (SYNTAX_ERROR) (version
//! 26.12.10.4 (official build))`. People are given the middle of that.

use std::time::Duration;

use rustls::CertificateError;

use super::way::NoWay;
use super::{Address, Tls};
use crate::db::{Failure, UNREACHED, describe_io, timed_out};
use crate::model::is_clickhouse_cloud;

/// The most of what a server might have answered that a "wrong" is listed for: past this, what
/// it could have been is left out.
const FEW: usize = 6;

const CUT_OFF: &str = "The connection closed before the whole answer came.";

/// Why something didn't work.
#[derive(Debug)]
pub(super) enum Trouble {
    /// The server's own words.
    Said(Said),
    /// No connection could be made.
    NoWay(NoWay),
    /// The connection failed, with a question on it.
    Lost(String),
    /// It hung up without a word.
    HungUp,
    /// What answered isn't ClickHouse, or not the part of it that's spoken to over HTTP.
    Stranger {
        status: Option<u16>,
        text: String,
    },
    Ours(Failure),
}

impl From<Failure> for Trouble {
    fn from(f: Failure) -> Self {
        Trouble::Ours(f)
    }
}

/// A server's words, taken apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Said {
    /// `SYNTAX_ERROR`: what kind of error it is, or nothing when it doesn't say.
    pub name: String,
    pub message: String,
    /// Where in the SQL, in bytes.
    pub position: Option<usize>,
    /// The materialized view that failed on rows its table has taken by then.
    pub view: Option<String>,
}

impl Said {
    /// `None` when it's not something ClickHouse would say.
    pub(super) fn read(text: &str) -> Option<Self> {
        let (code, rest) = text.trim().strip_prefix("Code: ")?.split_once('.')?;
        code.parse::<u32>().ok()?;
        let rest = rest.trim_start();
        // What threw it: `DB::Exception: `, or `DB::NetException: `.
        let rest = match rest.split_once(": ") {
            Some((thrower, said)) if thrower.ends_with("Exception") && !thrower.contains(' ') => said,
            _ => rest,
        };
        // Then what's no use to anybody here: where in the server's own code, and its version.
        let rest = before(rest, rest.find(", Stack trace (when copying"));
        let rest = before(rest, rest.rfind(" (version ")).trim_end();
        let (message, name) = kind(rest);
        Some(Said {
            name: name.to_owned(),
            message: tidy(message),
            position: place(message),
            view: view(message),
        })
    }

    /// What a server says of an error that isn't in its usual form.
    pub(super) fn unread(text: &str) -> Self {
        Said { name: String::new(), message: text.trim().to_owned(), position: None, view: None }
    }

    /// Whether it ended because it was told to.
    pub(super) fn stopped(&self) -> bool {
        matches!(self.name.as_str(), "QUERY_WAS_CANCELLED" | "QUERY_WAS_CANCELLED_BY_CLIENT")
    }

    /// Whether a login that takes no settings turned one away.
    pub(super) fn takes_no_settings(&self) -> bool {
        matches!(self.name.as_str(), "READONLY" | "SETTING_CONSTRAINT_VIOLATION" | "UNKNOWN_SETTING")
    }

    /// Whether it's a setting sent along with the question that's refused, as they all are once
    /// someone has `SET readonly = 1`. Nothing has run then.
    pub(super) fn refuses(&self, settings: &[(&str, &str)]) -> bool {
        self.takes_no_settings()
            && settings.iter().any(|(name, _)| self.message.contains(&format!("'{name}'")))
    }

    /// Whether a change to the SQL can fix it: how it's written, a name that isn't there, a wrong
    /// type or value. Not a missing right, or something on the server.
    pub(super) fn fixable(&self) -> bool {
        const FIXABLE: &[&str] = &[
            "AMBIGUOUS_COLUMN_NAME",
            "AMBIGUOUS_IDENTIFIER",
            "BAD_ARGUMENTS",
            "BAD_GET",
            "CANNOT_CONVERT_TYPE",
            "CANNOT_PARSE_DATE",
            "CANNOT_PARSE_DATETIME",
            "CANNOT_PARSE_INPUT_ASSERTION_FAILED",
            "CANNOT_PARSE_NUMBER",
            "CANNOT_PARSE_TEXT",
            "CANNOT_PARSE_UUID",
            "EMPTY_LIST_OF_COLUMNS_QUERIED",
            "ILLEGAL_AGGREGATION",
            "ILLEGAL_COLUMN",
            "ILLEGAL_DIVISION",
            "ILLEGAL_TYPE_OF_ARGUMENT",
            "INCORRECT_QUERY",
            "INVALID_JOIN_ON_EXPRESSION",
            "MULTIPLE_EXPRESSIONS_FOR_ALIAS",
            "NOT_AN_AGGREGATE",
            "NOT_FOUND_COLUMN_IN_BLOCK",
            "NO_COMMON_TYPE",
            "NO_SUCH_COLUMN_IN_TABLE",
            "NUMBER_OF_ARGUMENTS_DOESNT_MATCH",
            "NUMBER_OF_COLUMNS_DOESNT_MATCH",
            "SYNTAX_ERROR",
            "THERE_IS_NO_COLUMN",
            "TOO_FEW_ARGUMENTS_FOR_FUNCTION",
            "TOO_MANY_ARGUMENTS_FOR_FUNCTION",
            "TYPE_MISMATCH",
            "UNION_ALL_RESULT_STRUCTURES_MISMATCH",
            "UNKNOWN_AGGREGATE_FUNCTION",
            "UNKNOWN_DATABASE",
            "UNKNOWN_FUNCTION",
            "UNKNOWN_IDENTIFIER",
            "UNKNOWN_SETTING",
            "UNKNOWN_TABLE",
            "UNKNOWN_TYPE",
        ];
        FIXABLE.contains(&self.name.as_str())
    }

    /// Whether it's about who's asking, or where, rather than what's asked.
    pub(super) fn about_the_login(&self) -> bool {
        self.turned_away() || self.name == "UNKNOWN_DATABASE"
    }

    /// Whether it's who's asking that the server doesn't take.
    fn turned_away(&self) -> bool {
        matches!(
            self.name.as_str(),
            "AUTHENTICATION_FAILED" | "REQUIRED_PASSWORD" | "WRONG_PASSWORD" | "UNKNOWN_USER"
        )
    }
}

fn before(text: &str, at: Option<usize>) -> &str {
    at.map_or(text, |at| &text[..at])
}

/// `… (SYNTAX_ERROR)`: the message, and what kind of error it is.
fn kind(said: &str) -> (&str, &str) {
    let found = said.strip_suffix(')').and_then(|s| s.rsplit_once(" (")).filter(|(_, name)| {
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    });
    found.unwrap_or((said, ""))
}

/// A message without what the server puts after it: the whole of the SQL again, or a list of
/// hundreds of words that could have come next.
fn tidy(message: &str) -> String {
    let small = message.to_ascii_lowercase();
    let after = [" in scope ", ". in query ", ": while executing 'function "];
    let message = before(message, after.iter().filter_map(|mark| small.find(mark)).min());
    let message = match message.split_once(" Expected one of: ") {
        Some((said, list)) if list.split(", ").count() > FEW => said,
        _ => message,
    };
    // What was cut leaves its comma or full stop behind, and the server often ends on two.
    let message = message.trim_end_matches([' ', '.', ':', ',']);
    let lines: Vec<_> = message.lines().map(str::trim_end).filter(|line| !line.is_empty()).collect();
    let end = if message.ends_with(['?', '!']) { "" } else { "." };
    format!("{}{end}", lines.join("\n"))
}

/// `… while pushing to view shop.by_day (1b4e…)`, which comes after what's no use to anybody.
fn view(message: &str) -> Option<String> {
    let (_, name) = message.split_once("while pushing to view ")?;
    let name = name.split_once(" (").map_or(name, |(name, _)| name);
    Some(name.trim_end_matches([' ', '.', ':', ',']).to_owned())
}

/// `failed at position 20 (t) (line 2, col 10)`: counted from 1, in bytes.
fn place(message: &str) -> Option<usize> {
    let (_, rest) = message.split_once("failed at position ")?;
    let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse::<usize>().ok()?.checked_sub(1)
}

impl Trouble {
    /// From what the HTTP library says as it sends a question or reads an answer.
    pub(super) fn from_http(err: &(dyn std::error::Error + 'static)) -> Self {
        let mut at = Some(err);
        while let Some(why) = at {
            if let Some(no) = why.downcast_ref::<NoWay>() {
                return Trouble::NoWay(match no {
                    NoWay::Net(io) => NoWay::Net(same(io)),
                    NoWay::Tls(io) => NoWay::Tls(same(io)),
                    NoWay::TimedOut(limit) => NoWay::TimedOut(*limit),
                });
            }
            if let Some(http) = why.downcast_ref::<hyper::Error>() {
                if http.is_parse() {
                    return Trouble::Stranger { status: None, text: String::new() };
                }
                if http.is_incomplete_message() {
                    return Trouble::HungUp;
                }
            }
            at = why.source();
        }
        let mut last = err;
        while let Some(under) = last.source() {
            last = under;
        }
        Trouble::Lost(last.to_string())
    }

    /// The same, once some of the answer has come. Always the connection's failure: how much
    /// was still to come isn't known.
    pub(super) fn part_way(err: &(dyn std::error::Error + 'static)) -> Self {
        let mut at = Some(err);
        while let Some(why) = at {
            let io = why.downcast_ref::<std::io::Error>();
            if io.is_some_and(|io| io.kind() == std::io::ErrorKind::UnexpectedEof) {
                return Trouble::Lost(CUT_OFF.to_owned());
            }
            at = why.source();
        }
        match Self::from_http(err) {
            Trouble::HungUp => Trouble::Lost(CUT_OFF.to_owned()),
            Trouble::Stranger { .. } => Trouble::Lost("The rest of the answer couldn't be read.".to_owned()),
            other => other,
        }
    }

    /// As a window tells it, connected already.
    pub(super) fn into_failure(self) -> Failure {
        let unreached = |why: String| Failure { broken: true, ..Failure::new(UNREACHED, why) };
        match self {
            Trouble::Said(said) => Failure::plain(said.message),
            Trouble::NoWay(why) => unreached(why.to_string()),
            Trouble::Lost(why) => unreached(why),
            Trouble::HungUp => unreached("It closed the connection before it answered.".to_owned()),
            Trouble::Stranger { status, text } => unreached(strangers_words(status, &text)),
            Trouble::Ours(f) => f,
        }
    }

    /// As the form tells it, of a connection that couldn't be made (design/clickhouse.html).
    pub(super) fn connecting(self, to: &Address) -> Failure {
        let at = to.shown();
        // Over SSH too, it's the server itself that hung up: whether it can be reached from
        // there was found out before this (`db::tunnel`).
        match self {
            // The two ports of its other protocol, which people know better than this one's.
            Trouble::Stranger { ref text, .. } if text.contains("is for clickhouse-client program") => {
                wrong_port(to.port)
            }
            Trouble::Stranger { .. } | Trouble::HungUp | Trouble::NoWay(NoWay::Tls(_))
                if matches!(to.port, 9000 | 9440) =>
            {
                wrong_port(to.port)
            }
            Trouble::Said(said) => {
                let hint = match said.name.as_str() {
                    _ if said.turned_away() => Some("Check the user name and password."),
                    "UNKNOWN_DATABASE" => {
                        Some("Check the database name, or leave it empty to use the server's default.")
                    }
                    _ => None,
                };
                Failure { hint: hint.map(str::to_owned), ..Failure::plain(said.message) }
            }
            Trouble::HungUp if to.tls == Tls::Off => Failure::new(
                // It says nothing at all, which is how one that does answers a question in the clear.
                format!("{at} needs TLS"),
                "Turn TLS on, or try port 8123.",
            ),
            Trouble::HungUp => Failure::plain(format!("{at} closed the connection without a word")),
            Trouble::Stranger { status: Some(status @ (502..=504)), text } => Failure::new(
                format!("{at} couldn't reach its ClickHouse server"),
                strangers_words(Some(status), &text),
            ),
            Trouble::Stranger { .. } => Failure::new(
                format!("{at} isn't a ClickHouse server"),
                "Something else answered. Is the port right?",
            ),
            Trouble::NoWay(why) => no_way(&why, to),
            Trouble::Lost(why) => Failure::plain(format!("Couldn't reach {at}: {why}")),
            Trouble::Ours(f) => f,
        }
    }
}

/// An error again, as it can't be copied: what's told of it goes by its kind and its words.
fn same(io: &std::io::Error) -> std::io::Error {
    match io.get_ref().and_then(|why| why.downcast_ref::<rustls::Error>()) {
        Some(tls) => std::io::Error::new(io.kind(), tls.clone()),
        None => std::io::Error::new(io.kind(), io.to_string()),
    }
}

fn wrong_port(port: u16) -> Failure {
    Failure::new(
        format!("OttoSQL doesn't connect on port {port}"),
        "ClickHouse's own programs use it. Try 8123, or 8443 with TLS.",
    )
}

/// What something that isn't ClickHouse answered, cut short: it may be a whole web page.
fn strangers_words(status: Option<u16>, text: &str) -> String {
    let status =
        status.map(|s| format!("It answered with HTTP {s}")).unwrap_or("Its answer isn't HTTP".into());
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).filter(|l| !l.starts_with('<'));
    match line {
        Some(line) => format!("{status}: {}", line.chars().take(200).collect::<String>()),
        None => format!("{status}."),
    }
}

/// Nothing came of signing in for as long as the form waits.
pub(super) fn took_too_long(to: &Address, limit: Duration) -> Failure {
    let slow = timed_out(&to.shown(), limit);
    if !is_clickhouse_cloud(&to.host) {
        return slow;
    }
    Failure::new(
        slow.message,
        "ClickHouse Cloud may be waking the service up. Try again in a moment, or give it longer under Timeout.",
    )
}

fn no_way(why: &NoWay, to: &Address) -> Failure {
    let at = to.shown();
    match why {
        NoWay::TimedOut(limit) => took_too_long(to, *limit),
        NoWay::Net(io) => describe_io(io, &at, &to.host, to.limit),
        NoWay::Tls(io) => {
            let host = &to.host;
            let yours = "If you know the server is yours, pick “On, certificate not checked”.";
            match why.tls() {
                Some(rustls::Error::InvalidMessage(_)) => {
                    Failure::new(format!("{at} doesn't use TLS"), "Turn TLS off, or try port 8443.")
                }
                Some(rustls::Error::InvalidCertificate(what)) => match what {
                    CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
                        Failure::new(format!("The certificate of {host} has run out"), yours)
                    }
                    CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
                        Failure::new(
                            format!("The certificate there is for another name than {host}"),
                            format!("Is the host right? {yours}"),
                        )
                    }
                    _ => Failure::new(format!("The certificate of {host} isn't trusted"), yours),
                },
                _ if matches!(
                    io.kind(),
                    std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                ) =>
                {
                    Failure::new(
                        format!("{at} closed the connection as TLS began"),
                        "Turn TLS off, or try port 8443.",
                    )
                }
                _ => Failure::plain(format!("TLS with {at} failed: {io}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> (String, String, Option<usize>) {
        let said = Said::read(text).unwrap_or_else(|| panic!("{text}"));
        (said.message, said.name, said.position)
    }

    /// As 26.3 and 26.12 said them, 29 Dec 2026.
    #[test]
    fn people_are_given_the_middle_of_what_a_server_says() {
        let version = "(version 26.12.10.4 (official build))";
        for (text, message, name, position) in [
            (
                "Unknown expression identifier `foo`. In scope SELECT foo FROM t. (UNKNOWN_IDENTIFIER)",
                "Unknown expression identifier `foo`.",
                "UNKNOWN_IDENTIFIER",
                None,
            ),
            (
                "Unknown expression identifier `foo` in scope SELECT foo. (UNKNOWN_IDENTIFIER)",
                "Unknown expression identifier `foo`.",
                "UNKNOWN_IDENTIFIER",
                None,
            ),
            (
                "Unknown table expression identifier 'nope'. Maybe you meant system.one? In scope SELECT * FROM nope. (UNKNOWN_TABLE)",
                "Unknown table expression identifier 'nope'. Maybe you meant system.one?",
                "UNKNOWN_TABLE",
                None,
            ),
            (
                "Illegal types UInt8 and String of arguments of function plus: In scope SELECT 1 + 'a'. (ILLEGAL_TYPE_OF_ARGUMENT)",
                "Illegal types UInt8 and String of arguments of function plus.",
                "ILLEGAL_TYPE_OF_ARGUMENT",
                None,
            ),
            (
                "Syntax error: failed at position 1 (SELEC): SELEC 1. Maybe you meant: SELECT. Expected one of: Query, a, b, c, d, e, f, g. (SYNTAX_ERROR)",
                "Syntax error: failed at position 1 (SELEC): SELEC 1. Maybe you meant: SELECT.",
                "SYNTAX_ERROR",
                Some(0),
            ),
            (
                "Syntax error: failed at position 23 (x) (line 2, col 10): x y. Expected one of: token, Comma. (SYNTAX_ERROR)",
                "Syntax error: failed at position 23 (x) (line 2, col 10): x y. Expected one of: token, Comma.",
                "SYNTAX_ERROR",
                Some(22),
            ),
            (
                "Syntax error (Multi-statements are not allowed): failed at position 9 (end of query): ; SELECT 2. . (SYNTAX_ERROR)",
                "Syntax error (Multi-statements are not allowed): failed at position 9 (end of query): ; SELECT 2.",
                "SYNTAX_ERROR",
                Some(8),
            ),
            ("Empty query. (SYNTAX_ERROR)", "Empty query.", "SYNTAX_ERROR", None),
            (
                "oh. no (X): while executing 'FUNCTION throwIf(…) UInt8 : 1'. (FUNCTION_THROW_IF_VALUE_IS_NON_ZERO)",
                "oh. no (X).",
                "FUNCTION_THROW_IF_VALUE_IS_NON_ZERO",
                None,
            ),
            // Not a kind of error, but words of its own.
            ("Something (else)", "Something (else).", "", None),
        ] {
            let expected = (message.to_owned(), name.to_owned(), position);
            assert_eq!(read(&format!("Code: 62. DB::Exception: {text} {version}")), expected);
            let trace = "Stack trace (when copying this message, always include the lines below):\n\n0. x (Y) (version 1)";
            assert_eq!(read(&format!("Code: 62. DB::Exception: {text}, {trace} {version}\n")), expected);
            // Signing in is refused without saying the version.
            assert_eq!(read(&format!("Code: 62. DB::Exception: {text}")), expected);
        }
        // One that another server said, passed on.
        let passed = "Code: 519. DB::NetException: All attempts failed. Log: \n\nCode: 279. DB::NetException: No way there\n\n. \
                      (ALL_CONNECTION_TRIES_FAILED) (version 26.12.10.4 (official build))\n\n. (NO_REMOTE_SHARD_AVAILABLE) (version 26.12.10.4 (official build))\n";
        let (message, name, _) = read(passed);
        assert_eq!(name, "NO_REMOTE_SHARD_AVAILABLE");
        assert!(
            message.starts_with("All attempts failed. Log:\nCode: 279.") && !message.contains("\n\n"),
            "{message}"
        );
        for other in [
            "",
            "Code: ",
            "Code: x. DB::Exception: y",
            "<html>",
            "Port 9000 is for clickhouse-client program",
        ] {
            assert_eq!(Said::read(other), None, "{other}");
        }
    }

    #[test]
    fn the_password_is_never_in_what_s_told() {
        let to = Address {
            host: "db.example".to_owned(),
            port: 8123,
            tls: Tls::Off,
            tunnel: None,
            user: "me".to_owned(),
            password: "hunter2".to_owned(),
            database: String::new(),
            limit: std::time::Duration::from_secs(1),
        };
        let io = |kind| std::io::Error::new(kind, "why");
        for trouble in [
            Trouble::HungUp,
            Trouble::Lost("why".to_owned()),
            Trouble::Stranger { status: None, text: String::new() },
            Trouble::Stranger { status: Some(503), text: "<html>".to_owned() },
            Trouble::NoWay(NoWay::Net(io(std::io::ErrorKind::ConnectionRefused))),
            Trouble::NoWay(NoWay::Tls(io(std::io::ErrorKind::UnexpectedEof))),
            Trouble::NoWay(NoWay::TimedOut(to.limit)),
        ] {
            let told = format!("{:?}", trouble.connecting(&to));
            assert!(told.contains("db.example:8123") && !told.contains("hunter2"), "{told}");
        }
    }
}
