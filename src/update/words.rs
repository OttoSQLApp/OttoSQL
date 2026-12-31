//! What updates say: the toolbar's notice and Settings → Updates' line, from
//! where the newest version has got to (design/auto-update.html).

use std::time::SystemTime;

use chrono::{DateTime, Local};
use semver::Version;

use super::package::Stuck;
use super::{Act, Said, Seen, State};
use crate::settings::Updating;

/// The toolbar's word, and the card it opens.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub word: String,
    pub title: String,
    /// Empty when the title says it all.
    pub text: String,
    /// How much of a download has come, from 0 to 1.
    pub progress: Option<f32>,
    /// Something's wrong: in red, not amber.
    pub bad: bool,
    pub acts: Vec<Act>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Good,
    Bad,
}

/// The line under the version in Settings.
#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub text: String,
    pub tone: Tone,
    pub progress: Option<f32>,
    pub acts: Vec<Act>,
    /// Whether Check now can be pressed.
    pub can_check: bool,
}

/// Megabytes, as downloads are counted, to a whole number.
fn megabytes(bytes: u64) -> u64 {
    (bytes + 500_000) / 1_000_000
}

fn size(bytes: u64) -> String {
    format!("{} MB", megabytes(bytes).max(1))
}

fn share(got: u64, size: u64) -> f32 {
    (got as f64 / size.max(1) as f64).clamp(0.0, 1.0) as f32
}

/// Why this copy can't be replaced, and what to do instead.
fn stuck_because(stuck: &Stuck) -> String {
    match stuck {
        Stuck::DiskImage => {
            "running from the disk image. Drag OttoSQL to Applications and open it from there.".into()
        }
        Stuck::NotMoved => {
            "not in Applications yet. Drag OttoSQL to Applications and open it from there.".into()
        }
        Stuck::Folder(folder) => {
            format!(
                "in a folder you can't change, {}. Download the new version from GitHub.",
                folder.display()
            )
        }
    }
}

fn stuck_acts(stuck: &Stuck) -> Vec<Act> {
    match stuck {
        Stuck::DiskImage | Stuck::NotMoved => vec![Act::WhatsNew],
        Stuck::Folder(_) => vec![Act::WhatsNew, Act::Releases],
    }
}

pub(super) fn notice(state: &State, seen: &Seen, how: Updating, current: &Version) -> Option<Notice> {
    if state.hidden {
        return None;
    }
    // Off, only what's been asked for is said; the first launch of a new version always is.
    let wanted = how.check || state.asked;
    let notice = |word: &str, title: String, text: String, acts: &[Act]| Notice {
        word: word.into(),
        title,
        text,
        progress: None,
        bad: false,
        acts: acts.to_vec(),
    };
    Some(match seen {
        Seen::Newest => return None,
        Seen::Updated => notice(
            &format!("Updated to {current}"),
            format!("Updated to OttoSQL {current}"),
            String::new(),
            &[Act::WhatsNew],
        ),
        Seen::Out { version, stuck: Some(stuck), .. } if wanted => notice(
            "Update available",
            format!("OttoSQL {version} is out"),
            format!("It can't replace this copy, which is {}", stuck_because(stuck)),
            &stuck_acts(stuck),
        ),
        // By itself, it's downloaded with nothing said, and one that failed is tried again tomorrow.
        Seen::Out { version, size: bytes, failed, stuck: None }
            if state.asked || (how.check && !how.automatic) =>
        {
            let text = match failed {
                Some(why) => why.to_string(),
                None => format!("{} to download. It then goes in when you quit.", size(*bytes)),
            };
            let title = format!("OttoSQL {version} is out");
            notice("Update available", title, text, &[Act::WhatsNew, Act::Download])
        }
        Seen::Out { .. } => return None,
        Seen::Downloading { version, got, size: bytes } if state.asked => Notice {
            progress: Some(share(*got, *bytes)),
            ..notice(
                "Downloading",
                format!("Downloading {version}"),
                format!("{} of {}", megabytes(*got), size(*bytes)),
                &[],
            )
        },
        Seen::Downloading { .. } => return None,
        Seen::Ready { version } => notice(
            "Update ready",
            format!("OttoSQL {version} is ready"),
            "It goes in when you quit.".into(),
            &[Act::WhatsNew, Act::Restart],
        ),
        Seen::Refused(version) => {
            let what = match version {
                Some(_) => "It didn't carry OttoSQL's signature, so it was deleted.",
                None => "GitHub's answer didn't carry OttoSQL's signature, so it was ignored.",
            };
            let next = if how.check { ", and it checks again tomorrow" } else { "" };
            Notice {
                bad: true,
                ..notice(
                    "Update refused",
                    "An update was refused".into(),
                    format!("{what} You still have {current}{next}."),
                    &[Act::Report],
                )
            }
        }
    })
}

pub(super) fn status(state: &State, seen: &Seen, how: Updating, works: bool, now: SystemTime) -> Status {
    let line = |text: String, tone: Tone, acts: &[Act]| Status {
        text,
        tone,
        progress: None,
        acts: acts.to_vec(),
        can_check: true,
    };
    if !works {
        let text = "This copy was built from source, so it doesn't update itself.";
        return Status { can_check: false, ..line(text.into(), Tone::Plain, &[Act::Releases]) };
    }
    if state.checking {
        return Status { can_check: false, ..line("Checking…".into(), Tone::Plain, &[]) };
    }
    if let Some(Said::Failed(why)) = &state.said {
        return line(why.to_string(), Tone::Bad, &[]);
    }
    match seen {
        Seen::Newest | Seen::Updated => {
            let acts: &[Act] = if *seen == Seen::Updated { &[Act::WhatsNew] } else { &[] };
            if state.said == Some(Said::Newest) {
                return line("✓ You have the newest version.".into(), Tone::Good, acts);
            }
            let text = match (how.check, state.saved.answered) {
                (true, Some(at)) => format!("You have the newest version. Checked {}.", when(at, now, true)),
                (true, None) => "Not checked yet.".into(),
                (false, Some(at)) => {
                    format!("Checks only when you press Check now. Last checked {}.", when(at, now, false))
                }
                (false, None) => "Checks only when you press Check now.".into(),
            };
            line(text, Tone::Plain, acts)
        }
        Seen::Out { version, stuck: Some(stuck), .. } => {
            let text =
                format!("{version} is out, but can't replace this copy: it's {}", stuck_because(stuck));
            line(text, Tone::Bad, &stuck_acts(stuck))
        }
        Seen::Out { version, failed: Some(why), .. } => {
            line(format!("{version} is out. {why}"), Tone::Bad, &[Act::WhatsNew, Act::Download])
        }
        Seen::Out { version, size: bytes, .. } => {
            let text = format!("{version} is out, {}.", size(*bytes));
            line(text, Tone::Plain, &[Act::WhatsNew, Act::Download])
        }
        Seen::Downloading { version, got, size: bytes } => Status {
            progress: Some(share(*got, *bytes)),
            can_check: false,
            ..line(
                format!("Downloading {version}: {} of {}", megabytes(*got), size(*bytes)),
                Tone::Plain,
                &[],
            )
        },
        Seen::Ready { version } => {
            let text = format!("{version} is ready, and goes in when you quit.");
            line(text, Tone::Plain, &[Act::WhatsNew, Act::Restart])
        }
        Seen::Refused(Some(version)) => {
            let text =
                format!("The download of {version} didn't carry OttoSQL's signature, so it was deleted.");
            line(text, Tone::Bad, &[Act::Report])
        }
        Seen::Refused(None) => {
            let text = "GitHub's answer didn't carry OttoSQL's signature, so it was ignored.";
            line(text.into(), Tone::Bad, &[Act::Report])
        }
    }
}

/// When something was, by this computer's clock: "today at 09:12", "yesterday",
/// "on 28 December", and the year too once it's another.
fn when(at: i64, now: SystemTime, time: bool) -> String {
    let now: DateTime<Local> = now.into();
    let Some(at) = DateTime::from_timestamp(at, 0).map(|at| at.with_timezone(&Local)) else {
        return "at a time unknown".into();
    };
    in_words(at.naive_local(), now.naive_local(), time)
}

fn in_words(at: chrono::NaiveDateTime, now: chrono::NaiveDateTime, time: bool) -> String {
    use chrono::Datelike;
    let days = (now.date() - at.date()).num_days();
    match days {
        0 if time => format!("today at {}", at.format("%H:%M")),
        0 => "today".into(),
        1 => "yesterday".into(),
        _ if at.year() == now.year() => format!("on {}", at.format("%-d %B")),
        _ => format!("on {}", at.format("%-d %B %Y")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_said_as_people_say_it() {
        let at = |text: &str| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap();
        let now = at("2026-12-31 11:30");
        let said = |then: &str, time| in_words(at(then), now, time);
        assert_eq!(said("2026-12-31 09:12", true), "today at 09:12");
        assert_eq!(said("2026-12-31 00:05", false), "today");
        assert_eq!(said("2026-12-30 23:59", true), "yesterday");
        assert_eq!(said("2026-12-28 09:12", false), "on 28 December");
        assert_eq!(said("2025-12-28 09:12", false), "on 28 December 2025");
        // A clock set back since.
        assert_eq!(said("2027-01-03 09:12", true), "on 3 January 2027");
    }

    #[test]
    fn sizes_are_whole_megabytes_and_never_none() {
        assert_eq!([size(84_600_000), size(1_499_999), size(12)], ["85 MB", "1 MB", "1 MB"]);
        assert_eq!((share(0, 0), share(50, 100), share(200, 100)), (0.0, 0.5, 1.0));
    }
}
