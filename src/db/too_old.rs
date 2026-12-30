//! Servers too old for OttoSQL, told so as they're connected to rather than let in to fail
//! later: on these, Structure, Relations and an export as SQL ask for what isn't there.
//! What it would take to work with them is in TODO.md.

use super::{Failure, mysql_server_name};

/// The oldest OttoSQL works with: older ones have no `pg_attribute.attgenerated`, and no
/// `information_schema.check_constraints`. That came to two of MariaDB's series at once, and a
/// server is held to its own: the last here that's no newer than it, or else the first.
/// ClickHouse's is the oldest it still mends; before 25.11, an error that comes after some rows
/// can't be told from one (tried on 25.8, 29 Dec 2026).
const OLDEST: [(&str, &[[u32; 3]]); 4] = [
    ("PostgreSQL", &[[12, 0, 0]]),
    ("MySQL", &[[8, 0, 16]]),
    ("MariaDB", &[[10, 2, 22], [10, 3, 10]]),
    ("ClickHouse", &[[26, 3, 0]]),
];

/// What others say they are after the version of MySQL they answer as: "8.0.11-TiDB-v7.5.1".
/// That's how much of it they know, not how old they are.
const NOT_MYSQL: [&str; 2] = ["TiDB", "OceanBase"];

/// What a server is, when it's older than that: "MySQL 5.7.44".
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TooOld {
    name: &'static str,
    version: String,
    oldest: [u32; 3],
}

impl TooOld {
    /// `server` is its name and version, as in a [`super::Probe`]. One whose version can't be
    /// read isn't too old.
    pub(super) fn is(server: &str) -> Option<Self> {
        let (name, version) = server.split_once(' ')?;
        let (name, series) = OLDEST.into_iter().find(|(known, _)| *known == name)?;
        let leading = |part: &str| -> Option<u32> {
            let digits = part.find(|c: char| !c.is_ascii_digit()).unwrap_or(part.len());
            part[..digits].parse().ok()
        };
        // Aurora's is "5.7.mysql_aurora.2.11.4", and one not out yet "12beta1".
        let numbers: Vec<u32> = version.split('.').map_while(leading).collect();
        let oldest = *series.iter().rev().find(|of| numbers[..] >= of[..2]).or(series.first())?;
        // By the parts it gives: Aurora's 8.0 doesn't say which.
        let given = numbers.len().min(oldest.len());
        let version = numbers.iter().map(u32::to_string).collect::<Vec<_>>().join(".");
        (numbers[..given] < oldest[..given]).then_some(Self { name, version, oldest })
    }

    /// The same, from what a MySQL or MariaDB says its version is.
    pub(super) fn mysql(version: &str) -> Option<Self> {
        let other = NOT_MYSQL.iter().any(|name| version.contains(name));
        if other { None } else { Self::is(&mysql_server_name(version)) }
    }

    /// The failure to show, when that's what `err` is.
    pub(super) fn said_by(err: &sqlx::Error) -> Option<Failure> {
        match err {
            sqlx::Error::Configuration(why) => why.downcast_ref::<Self>().map(Self::failure),
            _ => None,
        }
    }

    pub(super) fn failure(&self) -> Failure {
        let oldest = match self.oldest {
            [major, 0, 0] => major.to_string(),
            [major, minor, 0] => format!("{major}.{minor}"),
            [major, minor, patch] => format!("{major}.{minor}.{patch}"),
        };
        let needs = format!("It needs {} {oldest} or newer.", self.name);
        Failure::new(
            self.to_string(),
            // What an older ClickHouse can't do is no use to anybody to read.
            if self.name == "ClickHouse" {
                needs
            } else {
                format!("{needs} Older ones can't tell it enough about your tables.")
            },
        )
    }
}

impl std::fmt::Display for TooOld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "This server is {} {}, which is too old for OttoSQL", self.name, self.version)
    }
}

impl std::error::Error for TooOld {}

impl From<TooOld> for sqlx::Error {
    fn from(old: TooOld) -> Self {
        Self::Configuration(Box::new(old))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn postgres(version: &str) -> Option<TooOld> {
        TooOld::is(&format!("PostgreSQL {version}"))
    }

    #[test]
    fn a_server_older_than_what_works_is_told_so() {
        let (my, pg) = (TooOld::mysql, postgres);
        for (old, what, needs) in [
            (my("5.7.44"), "MySQL 5.7.44", "MySQL 8.0.16"),
            (my("5.7.44-log"), "MySQL 5.7.44", "MySQL 8.0.16"),
            (my("5.7.mysql_aurora.2.11.4"), "MySQL 5.7", "MySQL 8.0.16"),
            (my("8.0.15"), "MySQL 8.0.15", "MySQL 8.0.16"),
            (my("8.0.4-rc-log"), "MySQL 8.0.4", "MySQL 8.0.16"),
            (my("5.6.51"), "MySQL 5.6.51", "MySQL 8.0.16"),
            (my("5.5.62-0ubuntu0.14.04.1"), "MySQL 5.5.62", "MySQL 8.0.16"),
            (my("10.1.48-MariaDB-1~bionic"), "MariaDB 10.1.48", "MariaDB 10.2.22"),
            (my("5.5.68-MariaDB"), "MariaDB 5.5.68", "MariaDB 10.2.22"),
            (my("10.2.21-MariaDB"), "MariaDB 10.2.21", "MariaDB 10.2.22"),
            (my("10.3.9-MariaDB"), "MariaDB 10.3.9", "MariaDB 10.3.10"),
            // How it greets clients of MySQL 5.5.
            (my("5.5.5-10.1.48-MariaDB-1~bionic"), "MariaDB 10.1.48", "MariaDB 10.2.22"),
            (pg("11.22"), "PostgreSQL 11.22", "PostgreSQL 12"),
            (pg("11beta4"), "PostgreSQL 11", "PostgreSQL 12"),
            (pg("10.23"), "PostgreSQL 10.23", "PostgreSQL 12"),
            (pg("9.6.24"), "PostgreSQL 9.6.24", "PostgreSQL 12"),
        ] {
            let err = sqlx::Error::from(old.unwrap_or_else(|| panic!("{what} was let in")));
            let failure = TooOld::said_by(&err).unwrap();
            assert_eq!(failure.message, format!("This server is {what}, which is too old for OttoSQL"));
            let hint = failure.hint.unwrap();
            assert!(hint.starts_with(&format!("It needs {needs} or newer.")), "{hint}");
            // Trying again won't help.
            assert!(!failure.broken && !super::super::connection_failed(&err), "{what}");
        }
    }

    #[test]
    fn a_clickhouse_older_than_what_works_is_told_so() {
        let of = |version: &str| TooOld::is(&format!("ClickHouse {version}"));
        for old in ["25.8.33", "25.12.1", "26.2.9", "24.8.4", "1.1.54388"] {
            let failure = of(old).unwrap_or_else(|| panic!("{old} was let in")).failure();
            assert_eq!(
                failure.message,
                format!("This server is ClickHouse {old}, which is too old for OttoSQL")
            );
            assert_eq!(failure.hint.as_deref(), Some("It needs ClickHouse 26.3 or newer."));
        }
        for version in ["26.3.1", "26.3.86", "26.12.10", "27.1.1", "", "unknown"] {
            assert_eq!(of(version), None, "{version}");
        }
    }

    #[test]
    fn the_others_are_let_in() {
        for version in [
            "8.0.16",
            "8.0.36-0ubuntu0.22.04.1",
            // It doesn't say which 8.0.
            "8.0.mysql_aurora.3.04.0",
            "8.4.2",
            "9.7.0",
            "26.10.0",
            // MariaDB's own numbers, and how it greets clients of MySQL 5.5.
            "10.2.22-MariaDB",
            "10.2.44-MariaDB-1:10.2.44+maria~bionic",
            "10.3.10-MariaDB",
            "10.4.32-MariaDB",
            "11.8.9-MariaDB-ubu2404",
            "5.5.5-10.11.6-MariaDB",
            "8.0.11-TiDB-v7.5.1",
            "5.7.25-OceanBase-v4.2.1.0",
            // Not known to be old.
            "",
            "next",
        ] {
            assert_eq!(TooOld::mysql(version), None, "{version}");
        }
        for version in ["12.22", "12beta1", "18.4", "19devel", "", "unknown"] {
            assert_eq!(postgres(version), None, "{version}");
        }
    }
}
