//! What's new: `CHANGELOG.md`, read into versions, their dates and their lines.
//! OttoSQL carries its own copy, for what it was just updated to; a release's
//! signed file carries the newer one, for what it would be updated to.

use semver::Version;

/// The changelog this copy of OttoSQL was built with.
pub const BUILT_WITH: &str = include_str!("../../CHANGELOG.md");

/// One version's changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Changes {
    pub version: Version,
    /// The day it came out, in words: "12 January 2027". None for one not out yet.
    pub day: Option<String>,
    pub lines: Vec<String>,
}

/// Every version in `changelog`, in its order: a `## 0.2.0 (2027-01-12)` heading,
/// and a `- ` line for each change, which may run over several lines. Anything
/// else, such as the introduction, is left out.
pub fn read(changelog: &str) -> Vec<Changes> {
    let mut all: Vec<Changes> = Vec::new();
    // Whether the last line was a change, which an indented one goes on with.
    let mut going = false;
    for line in changelog.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            going = false;
            let (version, day) = match heading.split_once('(') {
                Some((version, day)) => (version.trim(), day.trim_end().trim_end_matches(')')),
                None => (heading.trim(), ""),
            };
            // A heading that's no version ends the one before it all the same.
            let Ok(version) = Version::parse(version) else {
                all.push(Changes { version: Version::new(0, 0, 0), day: None, lines: Vec::new() });
                continue;
            };
            let day = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok();
            let day = day.map(|day| day.format("%-d %B %Y").to_string());
            all.push(Changes { version, day, lines: Vec::new() });
        } else if let Some(change) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            going = all.last_mut().map(|last| last.lines.push(plain(change))).is_some();
        } else if going && line.starts_with(' ') && !line.trim().is_empty() {
            if let Some(change) = all.last_mut().and_then(|last| last.lines.last_mut()) {
                change.push(' ');
                change.push_str(&plain(line));
            }
        } else {
            going = false;
        }
    }
    all.retain(|changes| changes.version != Version::new(0, 0, 0));
    all
}

/// Markdown's marks for code and bold, which the window has no use for.
fn plain(text: &str) -> String {
    text.trim().replace("**", "").replace('`', "")
}

/// The versions after `from`, up to `to`, the newest first: each one an update skips.
pub fn between(changelog: &str, from: &Version, to: &Version) -> Vec<Changes> {
    let mut skipped = read(changelog);
    skipped.retain(|changes| changes.version > *from && changes.version <= *to);
    skipped.sort_by(|a, b| b.version.cmp(&a.version));
    skipped
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANGELOG: &str = "# What's new in OttoSQL\n\nThe newest first.\n- not under a version\n\n\
        ## 0.3.0 (unreleased)\n\n- To come.\n\n\
        ## 0.2.0 (2027-01-12)\n\n- Open and save `.sql` files\n  from a **query tab**.\n- Another.\n\nA note.\n\n\
        ## Older\n\n- lost\n\n\
        ## 0.1.1 (2027-01-06)\n* Fixed: importing a CSV file.\n\n\
        ## 0.1.0 (2027-01-02)\n\n- The first version.\n";

    fn version(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn a_changelog_is_read_into_versions_days_and_lines() {
        let read = read(CHANGELOG);
        let said: Vec<_> = read
            .iter()
            .map(|c| {
                (
                    c.version.to_string(),
                    c.day.as_deref(),
                    c.lines.iter().map(String::as_str).collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            said,
            [
                ("0.3.0".to_owned(), None, vec!["To come."]),
                (
                    "0.2.0".to_owned(),
                    Some("12 January 2027"),
                    vec!["Open and save .sql files from a query tab.", "Another."]
                ),
                ("0.1.1".to_owned(), Some("6 January 2027"), vec!["Fixed: importing a CSV file."]),
                ("0.1.0".to_owned(), Some("2 January 2027"), vec!["The first version."]),
            ]
        );
    }

    #[test]
    fn an_update_lists_each_version_it_skips() {
        let of = |from: &str, to: &str| -> Vec<String> {
            between(CHANGELOG, &version(from), &version(to)).iter().map(|c| c.version.to_string()).collect()
        };
        assert_eq!(of("0.1.0", "0.2.0"), ["0.2.0", "0.1.1"]);
        assert_eq!(of("0.1.1", "0.2.0"), ["0.2.0"]);
        assert_eq!(of("0.2.0", "0.2.0"), [""; 0]);
        assert_eq!(of("0.2.0", "0.1.0"), [""; 0]);
    }

    /// The one that ships: it has the version being built, with something to say.
    #[test]
    fn the_changelog_has_this_version() {
        let this = version(env!("CARGO_PKG_VERSION"));
        let ours = read(BUILT_WITH);
        let ours = ours
            .iter()
            .find(|c| c.version == this)
            .expect("CHANGELOG.md has no section for Cargo.toml's version");
        assert!(!ours.lines.is_empty(), "CHANGELOG.md says nothing of {this}");
    }
}
