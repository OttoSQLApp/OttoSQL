//! Updating OttoSQL from inside it (src/update): what's asked of GitHub, what's
//! accepted, when it goes in, and what the windows and Settings say of it. The
//! releases here are signed with keys made for each test, and come from a server
//! on this computer; nothing asks GitHub, and no copy of OttoSQL is replaced.

mod common;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::updates::{
    AUTOMATIC, Answer, Copy, Kit, OFF, Server, Signer, TELL_ME, envelope, package_name, package_path,
    release, sha256, version,
};
use common::*;
use egui::accesskit::Toggled;
use egui::{Key, Role, Theme, ViewportId, vec2};
use egui_kittest::kittest::{NodeT, Queryable};
use ottosql::menu::Command;
use ottosql::settings::{Settings, Updating};
use ottosql::update::fetch::{Failed, Source};
use ottosql::update::package::{Installer, Stuck, Velopack};
use ottosql::update::saved::Saved;
use ottosql::update::signed::{self, Keys, Package, Wrong};
use ottosql::update::{Act, Ask, Tone, Updates};

const PACKAGE: &[u8] = b"OttoSQL 0.2.0, as a package";

// The signed file.

#[test]
fn a_release_signed_with_either_of_the_keys_is_read() {
    let (main, spare) = (Signer::new(), Signer::new());
    let keys = Keys::of(&[&main.public(), &spare.public()]);
    assert_eq!(keys.len(), 2);
    for signer in [&main, &spare] {
        let release = signed::open(&signer.sign(&release("0.2.0", PACKAGE)), &keys).unwrap();
        assert_eq!(release.version, version("0.2.0"));
        let package = &release.packages["osx"];
        assert_eq!((package.file.as_str(), package.size), ("OttoSQL-0.2.0-osx-full.nupkg", 27));
        assert_eq!(package.sha256, sha256(PACKAGE));
        assert!(release.changes.contains("## 0.2.0"));
    }
}

#[test]
fn a_release_nobody_here_signed_is_refused() {
    let (ours, other) = (Signer::new(), Signer::new());
    let keys = ours.keys();
    let text = release("0.2.0", PACKAGE);
    let fine = ours.signature(&text);
    let refused = |what: &str, file: String| {
        assert_eq!(signed::open(&file, &keys), Err(Wrong::Signature), "{what}");
    };
    refused("another key's", other.sign(&text));
    refused("the version changed", envelope(&text.replace("0.2.0", "0.2.1"), &fine));
    refused("a space more", envelope(&format!("{text} "), &fine));
    refused("another release's signature", envelope(&text, &ours.signature(&release("0.1.9", PACKAGE))));
    refused("no signature", envelope(&text, ""));
    refused("a signature that isn't one", envelope(&text, "untrusted comment: x\nAAAA\n"));
    refused(
        "its comment changed",
        envelope(&text, &fine.replace("trusted comment: OttoSQL", "trusted comment: x")),
    );
    // Not even read, so what's in it can't matter.
    refused("not even a release", envelope("{", &fine));
    // A copy built with no keys takes nothing at all.
    assert_eq!(signed::open(&ours.sign(&text), &Keys::of(&[])), Err(Wrong::Signature));
    assert!(signed::open(&ours.sign(&text), &keys).is_ok());
}

/// Signed, but nothing OttoSQL should act on: most of all, a file name that leads elsewhere.
#[test]
fn a_signed_release_it_cannot_use_is_refused() {
    let signer = Signer::new();
    let keys = signer.keys();
    let fine = release("0.2.0", PACKAGE);
    let name = package_name("0.2.0");
    let changed = |from: &str, to: &str| {
        let text = fine.replace(from, to);
        assert_ne!(text, fine, "{from}");
        signer.sign(&text)
    };
    let mut files = vec![
        ("another app's", changed("\"app\":\"OttoSQL\"", "\"app\":\"Other\"")),
        ("no version", changed("\"version\":\"0.2.0\"", "\"version\":\"newest\"")),
        ("no bytes", changed("\"size\":27", "\"size\":0")),
        ("too many", changed("\"size\":27", "\"size\":99999999999")),
        ("no hash", changed(&sha256(PACKAGE), "")),
        ("half a hash", changed(&sha256(PACKAGE), &sha256(PACKAGE)[..32])),
        ("no release", signer.sign("{}")),
    ];
    for elsewhere in
        ["../x.nupkg", "/tmp/x.nupkg", "a/b.nupkg", "a\\\\b.nupkg", "C:x.nupkg", ".nupkg", "x.exe", ""]
    {
        files.push((elsewhere, changed(&name, elsewhere)));
    }
    for (what, file) in files {
        assert_eq!(signed::open(&file, &keys), Err(Wrong::Form), "{what}");
    }
    for page in ["", "<!DOCTYPE html><title>GitHub</title>", "[]", "{\"release\": 1}"] {
        assert_eq!(signed::open(page, &keys), Err(Wrong::Form), "{page}");
    }
}

/// As releases really are: signed by the minisign program, through publish/sign-update.py, with a
/// key that was made for this file and thrown away.
#[test]
fn what_the_minisign_program_signs_is_accepted() {
    let file = include_str!("common/signed-by-minisign.json");
    let keys = Keys::of(&[include_str!("common/signed-by-minisign.pub")]);
    let release = signed::open(file, &keys).unwrap();
    assert_eq!(release.version, version("0.1.0"));
    let packages: Vec<_> = release.packages.keys().map(String::as_str).collect();
    assert_eq!(packages, ["linux-arm64", "linux-x64", "osx", "win"]);
    assert_eq!(release.packages["win"].file, "OttoSQL-0.1.0-full.nupkg");
    assert!(release.changes.contains("- The first “version”."), "{}", release.changes);
    let changed = file.replacen("0.1.0", "0.1.1", 1);
    assert_eq!(signed::open(&changed, &keys), Err(Wrong::Signature));
}

/// The keys OttoSQL ships with: none before they're made; then both, and two different ones.
#[test]
fn the_built_in_keys_are_both_there_or_neither() {
    let keys =
        ["main", "spare"].map(|which| fs::read_to_string(format!("assets/update-keys/{which}.pub")).unwrap());
    let made = keys.each_ref().map(|key| !Keys::of(&[key]).is_empty());
    assert_eq!(made[0], made[1], "one key is made and the other isn't: publish/update-keys.sh makes both");
    if made[0] {
        assert_ne!(keys[0], keys[1], "the spare key is the main one");
        assert_eq!(Keys::built_in().len(), 2);
    }
}

// What's asked of GitHub.

/// "Nothing about you": no version, no ID, no cookie, nothing after a question mark.
#[test]
fn a_check_says_nothing_about_who_asks() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_a_day_later("0.1.0");
    kit.until(&updates, AUTOMATIC, |u| kit.word(u, AUTOMATIC).as_deref() == Some("Update ready"));
    let seen = kit.server.seen();
    let paths = ["/releases/latest/download/OttoSQL-update.json".to_owned(), package_path("0.2.0")];
    assert_eq!(seen.len(), 2);
    for (request, path) in seen.iter().zip(paths) {
        let mut lines = request.trim_end().lines();
        assert_eq!(lines.next(), Some(format!("GET {path} HTTP/1.1").as_str()));
        let mut headers: Vec<String> = lines.map(str::to_lowercase).collect();
        headers.retain(|header| !header.starts_with("host: 127.0.0.1"));
        headers.sort();
        assert_eq!(headers, ["accept: */*", "user-agent: ottosql"]);
    }
}

#[test]
fn a_download_is_no_bigger_and_no_smaller_than_was_signed() {
    let server = Server::new();
    let folder = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let source = Source::at(&server.base);
    let package = Package { file: package_name("0.2.0"), size: 27, sha256: sha256(PACKAGE) };
    let fetch = |answer: Option<Answer>, go_on: bool| {
        if let Some(answer) = answer {
            server.put(&package_path("0.2.0"), answer);
        }
        let to = folder.path().join("package");
        runtime.block_on(source.package(&version("0.2.0"), &package, &to, &|_| {}, &|| go_on))
    };
    assert_eq!(fetch(None, true), Err(Failed::NotThere));
    assert_eq!(fetch(Some(Answer::ok(PACKAGE)), true), Ok(()));
    assert_eq!(fs::read(folder.path().join("package")).unwrap(), PACKAGE);
    assert_eq!(fetch(Some(Answer::ok([PACKAGE, b"!"].concat())), true), Err(Failed::NotWhatWasSigned));
    assert_eq!(fetch(Some(Answer::ok(&PACKAGE[1..])), true), Err(Failed::CutShort));
    assert_eq!(fetch(Some(Answer { says: Some(40), ..Answer::ok(PACKAGE) }), true), Err(Failed::CutShort));
    assert_eq!(fetch(Some(Answer { status: 500, ..Answer::ok("") }), true), Err(Failed::Answered(500)));
    assert_eq!(fetch(Some(Answer::ok(PACKAGE)), false), Err(Failed::CutShort), "OttoSQL is quitting");
}

#[test]
fn only_a_known_server_is_followed_to() {
    let (server, elsewhere) = (Server::new(), Server::new());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let source = Source::at(&server.base);
    let latest = "/releases/latest/download/OttoSQL-update.json";
    server.put(latest, Answer::to("/moved"));
    server.put("/moved", Answer::ok("here"));
    assert_eq!(runtime.block_on(source.latest()), Ok("here".to_owned()));
    // Named another way, it's another server.
    server.put(latest, Answer::to(&elsewhere.base.replace("127.0.0.1", "localhost")));
    assert_eq!(runtime.block_on(source.latest()), Err(Failed::Answered(302)));
    assert!(elsewhere.seen().is_empty());
}

#[test]
fn an_endless_answer_is_not_read_to_its_end() {
    let server = Server::new();
    server.put_latest(vec![b' '; 1_000_001]);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    assert_eq!(runtime.block_on(Source::at(&server.base).latest()), Err(Failed::Unreadable));
}

// Downloading and installing automatically.

#[test]
fn by_itself_a_new_version_is_downloaded_and_goes_in_at_quit() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_a_day_later("0.1.0");
    // The windows say nothing until it's ready; Settings says what's going on.
    let mut words = Vec::new();
    kit.until(&updates, AUTOMATIC, |u| {
        words.extend(kit.word(u, AUTOMATIC));
        !words.is_empty()
    });
    assert_eq!(words, ["Update ready"]);
    let notice = updates.notice(AUTOMATIC).unwrap();
    assert_eq!(
        (notice.title.as_str(), notice.text.as_str()),
        ("OttoSQL 0.2.0 is ready", "It goes in when you quit.")
    );
    assert_eq!(notice.acts, [Act::WhatsNew, Act::Restart]);
    assert_eq!(kit.status(&updates, AUTOMATIC), "0.2.0 is ready, and goes in when you quit.");
    assert_eq!(updates.leave(AUTOMATIC), Ok(Some(version("0.2.0"))));
    assert_eq!(kit.copy.put_in(), [("0.2.0".to_owned(), false)], "put in, and not opened again");
}

#[test]
fn a_check_is_made_once_a_day_and_not_at_the_very_first_launch() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.1.0", PACKAGE);
    let first = kit.launch("0.1.0");
    kit.settle(&first, AUTOMATIC);
    assert_eq!(kit.server.asked(), (0, 0), "just downloaded, so the newest");
    assert_eq!(kit.status(&first, AUTOMATIC), "Not checked yet.");

    // Left open, it checks a day later, and once.
    kit.now += Duration::from_secs(24 * 60 * 60 + 1);
    kit.settle(&first, AUTOMATIC);
    assert_eq!(kit.server.asked(), (1, 0));
    assert!(kit.status(&first, AUTOMATIC).starts_with("You have the newest version. Checked today at "));

    // Opened again the same day, it doesn't; nor just short of a day later.
    let again = kit.launch("0.1.0");
    kit.settle(&again, AUTOMATIC);
    kit.now += Duration::from_secs(24 * 60 * 60 - 60);
    kit.settle(&again, AUTOMATIC);
    assert_eq!(kit.server.asked(), (1, 0));
    kit.now += Duration::from_secs(61);
    kit.settle(&again, AUTOMATIC);
    assert_eq!(kit.server.asked(), (2, 0));

    // The clock set back a year doesn't stop it for one.
    kit.now -= Duration::from_secs(365 * 24 * 60 * 60);
    kit.settle(&again, AUTOMATIC);
    assert_eq!(kit.server.asked(), (3, 0));
}

#[test]
fn a_version_downloaded_before_is_found_again_and_not_downloaded_twice() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, AUTOMATIC);
    // The computer lost power: nothing went in.
    let again = kit.launch("0.1.0");
    kit.settle(&again, AUTOMATIC);
    assert_eq!(kit.word(&again, AUTOMATIC).as_deref(), Some("Update ready"));
    assert_eq!(kit.server.asked(), (1, 1));
    // The next day's check changes nothing.
    kit.now += Duration::from_secs(24 * 60 * 60 + 1);
    kit.settle(&again, AUTOMATIC);
    assert_eq!(kit.server.asked(), (2, 1));
    assert_eq!(again.leave(AUTOMATIC), Ok(Some(version("0.2.0"))));
}

#[test]
fn a_download_that_stopped_is_tried_again_at_the_next_check_and_says_nothing() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    kit.server.put(&package_path("0.2.0"), Answer { says: Some(27), ..Answer::ok(&PACKAGE[..9]) });
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, AUTOMATIC);
    assert_eq!(kit.server.asked(), (1, 1));
    assert_eq!(updates.notice(AUTOMATIC), None);
    let status = updates.status(AUTOMATIC, kit.now);
    assert_eq!(status.text, "0.2.0 is out. The download stopped before the end. Try again.");
    assert_eq!((status.tone, status.acts), (Tone::Bad, vec![Act::WhatsNew, Act::Download]));
    assert_eq!(updates.leave(AUTOMATIC), Ok(None));

    kit.server.put(&package_path("0.2.0"), Answer::ok(PACKAGE));
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, AUTOMATIC);
    assert_eq!(kit.word(&updates, AUTOMATIC).as_deref(), Some("Update ready"));
}

/// Quitting in the middle of a download: it stops, nothing goes in, and the next launch goes on.
#[test]
fn quitting_during_a_download_puts_nothing_in() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    kit.server.put(&package_path("0.2.0"), Answer { holds_at: Some(9), ..Answer::ok(PACKAGE) });
    let updates = kit.launch_a_day_later("0.1.0");
    kit.until(&updates, AUTOMATIC, |u| kit.status(u, AUTOMATIC).starts_with("Downloading"));
    assert_eq!(updates.leave(AUTOMATIC), Ok(None));
    kit.server.go_on();
    kit.settle(&updates, AUTOMATIC);
    assert!(kit.copy.put_in().is_empty());
    let again = kit.launch("0.1.0");
    kit.settle(&again, AUTOMATIC);
    assert_eq!(kit.word(&again, AUTOMATIC).as_deref(), Some("Update ready"));
}

// Asking first.

#[test]
fn told_to_ask_first_it_downloads_nothing_until_download_is_pressed() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    kit.server.put(&package_path("0.2.0"), Answer { holds_at: Some(9), ..Answer::ok(PACKAGE) });
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, TELL_ME);
    let notice = updates.notice(TELL_ME).unwrap();
    assert_eq!((notice.word.as_str(), notice.title.as_str()), ("Update available", "OttoSQL 0.2.0 is out"));
    assert_eq!(notice.text, "1 MB to download. It then goes in when you quit.");
    assert_eq!(notice.acts, [Act::WhatsNew, Act::Download]);
    assert_eq!(kit.status(&updates, TELL_ME), "0.2.0 is out, 1 MB.");
    assert_eq!(updates.next(TELL_ME), Some(Act::Download));
    assert_eq!(kit.server.asked(), (1, 0));
    assert_eq!(updates.leave(TELL_ME), Ok(None), "not asked for, so not put in");

    let updates = kit.launch("0.1.0");
    updates.ask(Ask::Download, &kit.ctx);
    kit.until(&updates, TELL_ME, |u| {
        u.notice(TELL_ME).is_some_and(|n| n.word == "Downloading" && n.progress > Some(0.3))
    });
    let notice = updates.notice(TELL_ME).unwrap();
    assert_eq!((notice.title.as_str(), notice.acts.len()), ("Downloading 0.2.0", 0));
    assert!(!updates.status(TELL_ME, kit.now).can_check);
    kit.server.go_on();
    kit.settle(&updates, TELL_ME);
    assert_eq!(kit.word(&updates, TELL_ME).as_deref(), Some("Update ready"));
    assert_eq!(updates.next(TELL_ME), Some(Act::Restart));
    // Pressing Download was a yes to both, so it's not asked again.
    assert_eq!(updates.leave(TELL_ME), Ok(Some(version("0.2.0"))));
}

/// Yes to 0.2.0 isn't yes to what comes after it.
#[test]
fn a_yes_is_for_one_version_and_lasts() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, TELL_ME);
    kit.ask(&updates, Ask::Download, TELL_ME);
    // It lasts to the next launch, and with checking turned off since.
    let again = kit.launch("0.1.0");
    kit.settle(&again, OFF);
    assert_eq!(kit.word(&again, OFF).as_deref(), Some("Update ready"));
    assert_eq!(again.leave(OFF), Ok(Some(version("0.2.0"))));

    kit.server.publish(&kit.signer, "0.3.0", b"OttoSQL 0.3.0");
    let later = kit.launch_a_day_later("0.1.0");
    kit.settle(&later, TELL_ME);
    assert_eq!(later.notice(TELL_ME).unwrap().title, "OttoSQL 0.3.0 is out");
    assert_eq!(later.leave(TELL_ME), Ok(None));
}

/// One that came by itself is asked about once Settings says to ask, and isn't downloaded again.
#[test]
fn asking_first_from_now_on_asks_about_the_one_that_came_already() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, AUTOMATIC);
    assert_eq!(kit.word(&updates, TELL_ME).as_deref(), Some("Update available"));
    assert_eq!(updates.leave(TELL_ME), Ok(None));
    assert_eq!(updates.leave(OFF), Ok(None));
    kit.ask(&updates, Ask::Download, TELL_ME);
    assert_eq!(kit.word(&updates, TELL_ME).as_deref(), Some("Update ready"));
    assert_eq!(kit.server.asked(), (1, 1));
}

/// And the other way round: what's out is downloaded as soon as Settings says to.
#[test]
fn downloading_by_itself_from_now_on_starts_with_the_one_thats_out() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, TELL_ME);
    kit.settle(&updates, AUTOMATIC);
    assert_eq!(kit.word(&updates, AUTOMATIC).as_deref(), Some("Update ready"));
    assert_eq!(kit.server.asked(), (1, 1));
}

#[test]
fn a_download_asked_for_that_fails_says_why_and_can_be_tried_again() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    kit.server.put(&package_path("0.2.0"), Answer { status: 503, ..Answer::ok("") });
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, TELL_ME);
    kit.ask(&updates, Ask::Download, TELL_ME);
    let notice = updates.notice(TELL_ME).unwrap();
    assert_eq!(notice.text, "GitHub answered with an error (503). Try again later.");
    assert_eq!(notice.acts, [Act::WhatsNew, Act::Download]);
    kit.server.put(&package_path("0.2.0"), Answer::ok(PACKAGE));
    kit.ask(&updates, Ask::Download, TELL_ME);
    assert_eq!(kit.word(&updates, TELL_ME).as_deref(), Some("Update ready"));
}

// Off.

#[test]
fn turned_off_it_asks_nothing_until_check_now_is_pressed() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, OFF);
    kit.now += Duration::from_secs(400 * 24 * 60 * 60);
    kit.settle(&updates, OFF);
    assert_eq!(kit.server.asked(), (0, 0));
    assert_eq!(kit.status(&updates, OFF), "Checks only when you press Check now.");
    assert_eq!(updates.notice(OFF), None);

    // Asked for, so the windows say what it found; downloading it is asked about.
    kit.ask(&updates, Ask::Check, OFF);
    assert_eq!(kit.word(&updates, OFF).as_deref(), Some("Update available"));
    assert_eq!(kit.server.asked(), (1, 0));
    kit.ask(&updates, Ask::Download, OFF);
    assert_eq!(updates.leave(OFF), Ok(Some(version("0.2.0"))));
}

// Check now.

#[test]
fn check_now_says_what_it_found_or_why_it_couldnt() {
    let kit = Kit::new();
    let updates = kit.launch("0.1.0");
    kit.ask(&updates, Ask::Check, AUTOMATIC);
    let status = updates.status(AUTOMATIC, kit.now);
    let none = "GitHub has no update file for the newest release. Try again later.";
    assert_eq!((status.text.as_str(), status.tone), (none, Tone::Bad));

    kit.server.publish(&kit.signer, "0.1.0", PACKAGE);
    kit.ask(&updates, Ask::Check, AUTOMATIC);
    let status = updates.status(AUTOMATIC, kit.now);
    assert_eq!((status.text.as_str(), status.tone), ("✓ You have the newest version.", Tone::Good));

    kit.server.put_latest("<!DOCTYPE html><title>Unicorn!</title>");
    kit.ask(&updates, Ask::Check, AUTOMATIC);
    let unread = "Couldn't read the newest release's update file. Try again later.";
    assert_eq!(kit.status(&updates, AUTOMATIC), unread);
    assert_eq!(updates.notice(AUTOMATIC), None, "a page of GitHub's own is no attack");
}

#[test]
fn without_internet_only_check_now_says_so() {
    let mut kit = Kit::new();
    // A server that was there and isn't any more.
    let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    kit.server.base = format!("http://{gone}");
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, AUTOMATIC);
    assert_eq!(
        (updates.notice(AUTOMATIC), kit.status(&updates, AUTOMATIC)),
        (None, "Not checked yet.".into())
    );
    kit.ask(&updates, Ask::Check, AUTOMATIC);
    let unreached = "Couldn't reach GitHub. Check your internet connection and try again.";
    assert_eq!(kit.status(&updates, AUTOMATIC), unreached);
    assert_eq!(updates.notice(AUTOMATIC), None);
}

// What isn't OttoSQL's.

#[test]
fn a_package_that_isnt_the_one_signed_is_deleted_and_never_put_in() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    // The same size, so only its SHA-256 tells.
    let mut other = PACKAGE.to_vec();
    other[0] = b'X';
    kit.server.put(&package_path("0.2.0"), Answer::ok(other));
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, AUTOMATIC);
    let notice = updates.notice(AUTOMATIC).unwrap();
    assert_eq!((notice.word.as_str(), notice.bad), ("Update refused", true));
    assert_eq!(notice.title, "An update was refused");
    assert_eq!(
        notice.text,
        "It didn't carry OttoSQL's signature, so it was deleted. You still have 0.1.0, and it checks again tomorrow."
    );
    assert_eq!(notice.acts, [Act::Report]);
    assert_eq!(
        kit.status(&updates, AUTOMATIC),
        "The download of 0.2.0 didn't carry OttoSQL's signature, so it was deleted."
    );
    assert!(!kit.folder.path().join(package_name("0.2.0")).exists());
    assert_eq!(updates.leave(AUTOMATIC), Ok(None));
    assert!(kit.copy.put_in().is_empty());

    // It isn't tried again the same day, here or in the next launch; the next day it is.
    kit.settle(&updates, AUTOMATIC);
    let again = kit.launch("0.1.0");
    kit.settle(&again, AUTOMATIC);
    assert_eq!(kit.server.asked(), (1, 1));
    kit.server.put(&package_path("0.2.0"), Answer::ok(PACKAGE));
    kit.now += Duration::from_secs(24 * 60 * 60 + 1);
    kit.settle(&again, AUTOMATIC);
    assert_eq!(kit.word(&again, AUTOMATIC).as_deref(), Some("Update ready"));
}

#[test]
fn a_release_signed_with_another_key_is_refused_and_not_downloaded() {
    let mut kit = Kit::new();
    kit.server.publish(&Signer::new(), "0.2.0", PACKAGE);
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, AUTOMATIC);
    let notice = updates.notice(AUTOMATIC).unwrap();
    assert_eq!((notice.word.as_str(), notice.bad), ("Update refused", true));
    assert!(notice.text.starts_with("GitHub's answer didn't carry OttoSQL's signature"), "{}", notice.text);
    assert_eq!(kit.server.asked(), (1, 0));
    assert_eq!(updates.leave(AUTOMATIC), Ok(None));
    assert_eq!(Saved::read(&kit.file()).release, None);
}

/// A download that was fine, changed on the disk since: seen as OttoSQL quits, and not put in.
#[test]
fn a_package_changed_after_it_was_downloaded_is_not_put_in() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, AUTOMATIC);
    let path = kit.folder.path().join(package_name("0.2.0"));
    let mut other = PACKAGE.to_vec();
    other[5] ^= 1;
    fs::write(&path, other).unwrap();
    assert!(updates.leave(AUTOMATIC).unwrap_err().contains("has changed"));
    assert!(kit.copy.put_in().is_empty());
    // The next launch sees it isn't what it was, and downloads it again.
    let again = kit.launch("0.1.0");
    kit.settle(&again, AUTOMATIC);
    assert_eq!(fs::read(&path).unwrap(), PACKAGE);
}

/// An old release, signed as it should be, isn't an update to it.
#[test]
fn an_older_or_the_same_version_never_goes_in() {
    for old in ["0.1.0", "0.0.9", "0.2.0-beta.1"] {
        let mut kit = Kit::new();
        kit.server.publish(&kit.signer, old, PACKAGE);
        let running = if old.contains("beta") { "0.2.0" } else { "0.1.0" };
        let updates = kit.launch_a_day_later(running);
        kit.settle(&updates, AUTOMATIC);
        assert_eq!((updates.notice(AUTOMATIC), kit.server.asked()), (None, (1, 0)), "{old}");
        assert_eq!(updates.leave(AUTOMATIC), Ok(None));
    }
}

/// What's kept beside the library is checked as what comes from GitHub is.
#[test]
fn a_release_written_into_the_saved_file_is_not_believed() {
    let kit = Kit::new();
    let forged = Signer::new().sign(&release("0.9.0", PACKAGE));
    let saved = Saved {
        ran: Some("0.1.0".into()),
        asked: Some(i64::MAX / 2),
        release: Some(forged),
        approved: Some("0.9.0".into()),
        ..Saved::default()
    };
    saved.write(&kit.file());
    fs::write(kit.folder.path().join(package_name("0.9.0")), PACKAGE).unwrap();
    let updates = kit.launch("0.1.0");
    assert_eq!((updates.notice(AUTOMATIC), updates.leave(AUTOMATIC)), (None, Ok(None)));
    assert_eq!(Saved::read(&kit.file()).release, None);

    // Nor does a file that can't be read stop anything.
    fs::write(kit.file(), "{ not json").unwrap();
    assert_eq!(kit.launch("0.1.0").notice(AUTOMATIC), None);
}

/// A release taken back on GitHub isn't put in by those who'd downloaded it already.
#[test]
fn a_version_taken_back_is_not_put_in() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, AUTOMATIC);
    assert_eq!(kit.word(&updates, AUTOMATIC).as_deref(), Some("Update ready"));
    kit.server.publish(&kit.signer, "0.1.0", b"OttoSQL 0.1.0");
    kit.ask(&updates, Ask::Check, AUTOMATIC);
    assert_eq!((updates.notice(AUTOMATIC), updates.leave(AUTOMATIC)), (None, Ok(None)));
}

#[test]
fn a_release_without_this_computers_package_is_no_update() {
    let mut kit = Kit::new();
    let text = release("0.2.0", PACKAGE).replace("\"osx\"", "\"win\"");
    kit.server.put_latest(kit.signer.sign(&text));
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, AUTOMATIC);
    assert_eq!(updates.notice(AUTOMATIC), None);
    assert!(kit.status(&updates, AUTOMATIC).starts_with("You have the newest version."));
}

// The notice.

#[test]
fn hidden_the_notice_stays_away_until_the_next_launch_or_until_something_is_asked_for() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, TELL_ME);
    updates.hide(&kit.ctx);
    assert_eq!(updates.notice(TELL_ME), None);
    assert_eq!(kit.status(&updates, TELL_ME), "0.2.0 is out, 1 MB.", "Settings still says it");
    kit.ask(&updates, Ask::Download, TELL_ME);
    assert_eq!(kit.word(&updates, TELL_ME).as_deref(), Some("Update ready"));
    updates.hide(&kit.ctx);
    assert_eq!(updates.leave(TELL_ME), Ok(Some(version("0.2.0"))), "hidden, it still goes in");
    let again = kit.launch("0.1.0");
    kit.settle(&again, TELL_ME);
    assert_eq!(kit.word(&again, TELL_ME).as_deref(), Some("Update ready"));
}

#[test]
fn a_copy_that_cant_be_replaced_says_what_to_do_and_downloads_nothing() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    *kit.copy.stuck.lock().unwrap() = Some(Stuck::DiskImage);
    let updates = kit.launch_a_day_later("0.1.0");
    kit.settle(&updates, AUTOMATIC);
    let notice = updates.notice(AUTOMATIC).unwrap();
    assert_eq!((notice.word.as_str(), notice.title.as_str()), ("Update available", "OttoSQL 0.2.0 is out"));
    assert_eq!(
        notice.text,
        "It can't replace this copy, which is running from the disk image. Drag OttoSQL to Applications and open it from there."
    );
    assert_eq!((notice.acts, updates.next(AUTOMATIC)), (vec![Act::WhatsNew], None));
    kit.ask(&updates, Ask::Download, AUTOMATIC);
    assert_eq!(kit.server.asked(), (1, 0));

    // Moved, and checked again.
    *kit.copy.stuck.lock().unwrap() = Some(Stuck::Folder("/opt/apps".into()));
    kit.ask(&updates, Ask::Check, AUTOMATIC);
    let status = updates.status(AUTOMATIC, kit.now);
    assert_eq!(
        status.text,
        "0.2.0 is out, but can't replace this copy: it's in a folder you can't change, /opt/apps. Download the new version from GitHub."
    );
    assert_eq!(status.acts, [Act::WhatsNew, Act::Releases]);
    *kit.copy.stuck.lock().unwrap() = None;
    kit.ask(&updates, Ask::Check, AUTOMATIC);
    assert_eq!(kit.status(&updates, AUTOMATIC), "0.2.0 is ready, and goes in when you quit.");
    assert_eq!(kit.word(&updates, AUTOMATIC).as_deref(), Some("Update ready"));
}

#[test]
fn after_an_update_its_first_launch_says_so_and_whats_new() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_a_day_later("0.0.9");
    kit.settle(&updates, AUTOMATIC);
    let versions = |updates: &Updates| -> Vec<String> {
        updates.whats_new().iter().map(|c| c.version.to_string()).collect()
    };
    assert_eq!(versions(&updates), ["0.2.0", "0.1.1", "0.1.0"], "every version it skips, from the release");
    assert_eq!(updates.whats_new()[0].day.as_deref(), Some("12 January 2027"));

    // To the version being built, as the changelog it was built with has that one.
    let this = env!("CARGO_PKG_VERSION");
    let kit = Kit::new();
    kit.launch("0.0.9");
    let updated = kit.launch(this);
    kit.settle(&updated, OFF);
    let notice = updated.notice(OFF).unwrap();
    assert_eq!(
        (notice.word, notice.title),
        (format!("Updated to {this}"), format!("Updated to OttoSQL {this}"))
    );
    assert_eq!((notice.text.as_str(), notice.acts), ("", vec![Act::WhatsNew]));
    assert_eq!(versions(&updated)[0], this, "from the changelog it was built with");
    // Once.
    assert_eq!(kit.launch(this).notice(OFF), None);
    // Going back to an older one by hand isn't an update.
    assert_eq!(kit.launch("0.0.9").notice(OFF), None);
}

// Restart now.

#[test]
fn restart_now_puts_it_in_and_opens_it_again_unless_a_window_says_cancel() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_a_day_later("0.1.0");
    updates.ask(Ask::Restart, &kit.ctx);
    assert!(!updates.take_restart(), "nothing's ready yet");
    kit.settle(&updates, AUTOMATIC);
    assert!(!updates.take_restart(), "and what was asked for then is forgotten");
    updates.ask(Ask::Restart, &kit.ctx);
    kit.tick(&updates, AUTOMATIC);
    assert!(updates.take_restart());
    assert!(!updates.take_restart());
    updates.stay();
    updates.leave(AUTOMATIC).unwrap();
    updates.ask(Ask::Restart, &kit.ctx);
    assert!(updates.take_restart());
    updates.leave(AUTOMATIC).unwrap();
    let told = [("0.2.0".to_owned(), false), ("0.2.0".to_owned(), true)];
    assert_eq!(kit.copy.put_in(), told);
}

// A copy built from source.

#[test]
fn a_copy_built_from_source_asks_nothing_and_says_so() {
    let mut kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    kit.copy = Arc::new(Copy { channel: None, ..Copy::at(kit.folder.path()) });
    let updates = kit.launch_a_day_later("0.1.0");
    kit.ask(&updates, Ask::Check, AUTOMATIC);
    assert!(!updates.works() && kit.server.seen().is_empty());
    let status = updates.status(AUTOMATIC, kit.now);
    assert_eq!(status.text, "This copy was built from source, so it doesn't update itself.");
    assert_eq!((status.can_check, status.acts), (false, vec![Act::Releases]));

    // Nor does one with no key to know an update by.
    let copy = Arc::new(Copy::at(kit.folder.path()));
    let keyless = Updates::new(version("0.1.0"), copy, Source::at(&kit.server.base), Keys::of(&[]), None);
    assert!(!keyless.works());
}

// Velopack's part, on a copy made up for the test.

/// A folder laid out as Velopack leaves an installed copy, whose updater only writes down what it's told.
fn installed(folder: &Path) -> Velopack {
    let programs = folder.join("current");
    fs::create_dir_all(&programs).unwrap();
    let manifest = programs.join("sq.version");
    fs::write(
        &manifest,
        r#"<?xml version="1.0"?><package><metadata><id>OttoSQL</id><version>0.1.0</version>
           <title>OttoSQL</title><mainExe>OttoSQL</mainExe><channel>osx</channel></metadata></package>"#,
    )
    .unwrap();
    let updater = folder.join("Update.exe");
    fs::write(&updater, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/told.new\"\nmv \"$(dirname \"$0\")/told.new\" \"$(dirname \"$0\")/told\"\n").unwrap();
    #[cfg(unix)]
    fs::set_permissions(&updater, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    Velopack::at(Some(velopack::locator::VelopackLocatorConfig {
        RootAppDir: folder.to_path_buf(),
        UpdateExePath: updater,
        PackagesDir: folder.join("packages"),
        ManifestPath: manifest,
        CurrentBinaryDir: programs,
        IsPortable: true,
    }))
}

#[test]
fn velopack_keeps_only_what_was_signed() {
    let folder = tempfile::tempdir().unwrap();
    let copy = installed(folder.path());
    assert_eq!((copy.channel().as_deref(), copy.version()), (Some("osx"), Some(version("0.1.0"))));
    let package = Package { file: package_name("0.2.0"), size: 27, sha256: sha256(PACKAGE) };
    let path = folder.path().join("packages").join(&package.file);
    let keep = |bytes: &'static [u8]| {
        let result = copy.keep(
            &version("0.2.0"),
            &package,
            Arc::new(move |to: &Path| fs::write(to, bytes).map_err(|e| Failed::Disk(e.to_string()))),
        );
        (result, path.exists(), copy.holds(&package))
    };
    assert!(!copy.holds(&package));
    assert_eq!(keep(b"Xttosql 0.2.0, as a package"), (Err(Failed::NotWhatWasSigned), false, false));
    assert_eq!(keep(b"short"), (Err(Failed::NotWhatWasSigned), false, false));
    // Velopack takes a file that's there by that name as it is; OttoSQL looks at it first.
    fs::write(&path, b"Xttosql 0.2.0, as a package").unwrap();
    assert_eq!(keep(PACKAGE), (Ok(()), true, true));
    // There and right, it isn't downloaded again.
    assert_eq!(keep(b"never written"), (Ok(()), true, true));
    let failed = copy.keep(
        &version("0.3.0"),
        &Package { file: package_name("0.3.0"), ..package.clone() },
        Arc::new(|_: &Path| Err(Failed::CutShort)),
    );
    assert_eq!(failed, Err(Failed::CutShort));
    let left: Vec<_> = fs::read_dir(folder.path().join("packages")).unwrap().flatten().collect();
    assert!(left.iter().all(|f| !f.file_name().to_string_lossy().contains("partial")), "{left:?}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(folder.path().join("packages")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "for this user alone");
    }
}

#[test]
#[cfg(unix)]
fn velopacks_updater_is_told_what_to_put_in_and_whether_to_open_it() {
    let folder = tempfile::tempdir().unwrap();
    let copy = installed(folder.path());
    let package = Package { file: package_name("0.2.0"), size: 27, sha256: sha256(PACKAGE) };
    let put_in = |reopen| copy.put_in(&version("0.2.0"), &package, reopen);
    assert!(put_in(false).is_err(), "there's no package yet");
    copy.keep(
        &version("0.2.0"),
        &package,
        Arc::new(|to: &Path| fs::write(to, PACKAGE).map_err(|e| Failed::Disk(e.to_string()))),
    )
    .unwrap();
    let told = folder.path().join("told");
    for reopen in [false, true] {
        put_in(reopen).unwrap();
        let began = std::time::Instant::now();
        while !told.exists() {
            assert!(began.elapsed() < Duration::from_secs(20), "the updater never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
        let args = fs::read_to_string(&told).unwrap();
        fs::remove_file(&told).unwrap();
        let args: Vec<&str> = args.lines().collect();
        let path = folder.path().join("packages").join(&package.file);
        assert_eq!(args[..2], ["apply", "--package"]);
        assert_eq!(args[2], path.to_str().unwrap());
        assert!(args.contains(&"--waitPid") && args.contains(&std::process::id().to_string().as_str()));
        assert_eq!(args.contains(&"--norestart"), !reopen);
        assert_eq!(args.contains(&"--silent"), !reopen);
    }
}

#[test]
#[cfg(unix)]
fn a_copy_in_a_folder_that_cant_be_changed_is_stuck() {
    use std::os::unix::fs::PermissionsExt;
    let outer = tempfile::tempdir().unwrap();
    let folder = outer.path().join("OttoSQL");
    fs::create_dir(&folder).unwrap();
    let copy = installed(&folder);
    assert_eq!(copy.stuck(), None);
    fs::set_permissions(outer.path(), fs::Permissions::from_mode(0o500)).unwrap();
    let stuck = copy.stuck();
    fs::set_permissions(outer.path(), fs::Permissions::from_mode(0o700)).unwrap();
    // The superuser may change any folder.
    if fs::metadata("/root").is_err() {
        assert_eq!(stuck, Some(Stuck::Folder(outer.path().to_path_buf())));
    }
    assert_eq!(Velopack::at(None).stuck(), None);
}

// The windows. Under the test harness egui draws each inside the first.

/// The app on a database, with `updates`, and its settings saying `how`.
fn app_on(updates: &Arc<Updates>, how: Updating, theme: Theme) -> (Fixture, App) {
    let fx = Fixture::new();
    let db = fx.dir.path().join("shop.sqlite3");
    shop_file(&db);
    fx.seed(&[sqlite_connection("shop", &db)]);
    let (mut settings, _) = Settings::load(fx.settings_path());
    settings.updates = how;
    settings.save().unwrap();
    let mut app = fx.harness_scaled(theme, if render_dir().is_some() { 2.0 } else { 1.0 });
    ottosql::update::install(&app.ctx, Arc::clone(updates));
    app.run_ok();
    (fx, app)
}

fn has(app: &App, role: Role, label: &str) -> bool {
    app.query_by_role_and_label(role, label).is_some()
}

fn press(app: &mut App, label: &str) {
    app.get_by_role_and_label(Role::Button, label).click();
    app.run_ok();
}

fn command(app: &mut App, command: Command) {
    let ctx = app.ctx.clone();
    app.state_mut().menu_command(command, ViewportId::ROOT, &ctx);
    app.run_ok();
}

fn updates_section(app: &mut App) {
    command(app, Command::Settings);
    app.get_by_role_and_label(Role::Tab, "Updates").click();
    app.run_ok();
}

fn ends(app: &mut App) {
    eframe::App::on_exit(app.state_mut());
}

#[test]
fn a_database_window_says_an_update_is_ready_and_connections_doesnt() {
    let kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_due("0.1.0");
    let (_fx, mut app) = app_on(&updates, AUTOMATIC, Theme::Light);
    wait_until(&mut app, "the download", |_| updates.notice(AUTOMATIC).is_some());
    assert!(!has(&app, Role::Button, "Update ready"), "not on Connections");
    connect(&mut app);
    press(&mut app, "Update ready");
    assert!(app.query_by_label("OttoSQL 0.2.0 is ready").is_some());
    assert!(app.query_by_label("It goes in when you quit.").is_some());

    // In every window on a database, and × hides it in all of them.
    app.key_press(Key::Escape);
    app.run_ok();
    assert!(app.query_by_label("OttoSQL 0.2.0 is ready").is_none());
    command(&mut app, Command::NewWindow);
    wait_until(&mut app, "a second window", |a| {
        a.query_all_by_role_and_label(Role::Button, "Update ready").count() == 2
    });
    app.get_all_by_role_and_label(Role::Button, "Update ready").next().unwrap().click_accesskit();
    app.run_ok();
    assert_eq!(app.query_all_by_label("OttoSQL 0.2.0 is ready").count(), 1, "the card is in one window");
    app.get_by_role_and_label(Role::Button, "Hide until OttoSQL is next opened").click_accesskit();
    app.run_ok();
    assert_eq!(app.query_all_by_role_and_label(Role::Button, "Update ready").count(), 0);
    assert!(kit.copy.put_in().is_empty());
    ends(&mut app);
    assert_eq!(kit.copy.put_in(), [("0.2.0".to_owned(), false)], "and it still goes in at quit");
}

#[test]
fn whats_new_has_download_which_shows_how_far_it_is() {
    let kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    kit.server.put(&package_path("0.2.0"), Answer { holds_at: Some(9), ..Answer::ok(PACKAGE) });
    let updates = kit.launch_due("0.1.0");
    let (_fx, mut app) = app_on(&updates, TELL_ME, Theme::Light);
    connect(&mut app);
    wait_until(&mut app, "the word", |a| has(a, Role::Button, "Update available"));
    press(&mut app, "Update available");
    press(&mut app, "What's new");
    assert!(app.query_by_label("12 January 2027").is_some());
    assert!(app.query_by_label("Open and save .sql files from a query tab.").is_some());
    assert!(app.query_by_label("Fixed: importing a CSV file with an empty last column.").is_some());
    assert!(app.query_by_label("The first version.").is_none(), "that's what's running");
    assert_eq!(kit.server.asked(), (1, 0));

    press(&mut app, "Download");
    assert!(app.query_by_label("12 January 2027").is_none(), "it closes");
    wait_until(&mut app, "the card", |a| a.query_by_label("Downloading 0.2.0").is_some());
    wait_until(&mut app, "a third of it", |a| {
        a.query_by_role(Role::ProgressIndicator)
            .is_some_and(|n| n.accesskit_node().numeric_value() == Some(33.0))
    });
    kit.server.go_on();
    // The card goes on to say it's ready.
    wait_until(&mut app, "the end", |a| a.query_by_label("OttoSQL 0.2.0 is ready").is_some());
    ends(&mut app);
    assert_eq!(kit.copy.put_in(), [("0.2.0".to_owned(), false)]);
}

#[test]
fn restart_now_asks_about_staged_edits_as_quit_does() {
    let kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_due("0.1.0");
    let (_fx, mut app) = app_on(&updates, AUTOMATIC, Theme::Light);
    connect(&mut app);
    double_click(&mut app, Role::ListBoxOption, "plans");
    wait_until(&mut app, "the first page", |a| a.state().window_stats()[0].cache.rows > 0);
    // Until the table's structure is in, Insert Row stages nothing.
    let began = std::time::Instant::now();
    while app.state().window_edits()[0] == 0 {
        assert!(began.elapsed() < Duration::from_secs(15), "the table's structure never came");
        command(&mut app, Command::AddRow);
        std::thread::sleep(Duration::from_millis(10));
    }
    let staged = app.state().window_edits();
    wait_until(&mut app, "the download", |a| has(a, Role::Button, "Update ready"));
    press(&mut app, "Update ready");
    press(&mut app, "Restart now");
    wait_until(&mut app, "the question", |a| a.query_by_label("Restart OttoSQL?").is_some());
    press(&mut app, "Cancel");
    assert_eq!((app.state().window_count(), app.state().window_edits()), (1, staged));

    // Quit is still Quit after that, and doesn't open it again.
    command(&mut app, Command::Exit);
    assert!(app.query_by_label("Quit OttoSQL?").is_some());
    press(&mut app, "Cancel");
    press(&mut app, "Update ready");
    press(&mut app, "Restart now");
    wait_until(&mut app, "the question", |a| a.query_by_label("Restart OttoSQL?").is_some());
    press(&mut app, "Discard and restart");
    wait_until(&mut app, "every window closed", |a| a.state().window_count() == 0);
    ends(&mut app);
    assert_eq!(kit.copy.put_in(), [("0.2.0".to_owned(), true)]);
}

#[test]
fn check_for_updates_in_the_menu_opens_settings_and_checks() {
    let kit = Kit::new();
    kit.server.publish(&kit.signer, "0.1.0", PACKAGE);
    let updates = kit.launch("0.1.0");
    let (_fx, mut app) = app_on(&updates, OFF, Theme::Light);
    command(&mut app, Command::CheckForUpdates);
    wait_until(&mut app, "the answer", |a| a.query_by_label("✓ You have the newest version.").is_some());
    assert_eq!(kit.server.asked(), (1, 0));
    // And from a database window, with Settings open already.
    connect(&mut app);
    command(&mut app, Command::CheckForUpdates);
    wait_until(&mut app, "another", |_| kit.server.asked() == (2, 0));
}

#[test]
fn the_setting_is_a_box_and_two_choices_under_it() {
    let kit = Kit::new();
    let updates = kit.launch("0.1.0");
    let (fx, mut app) = app_on(&updates, AUTOMATIC, Theme::Light);
    updates_section(&mut app);
    let (box_, tell, auto) = (
        "Check for new versions once a day",
        "Tell me, and download only when I say so",
        "Download and install automatically",
    );
    let at = |app: &App, role: Role, label: &str| {
        let node = app.get_by_role_and_label(role, label);
        let node = node.accesskit_node();
        (node.toggled() == Some(Toggled::True), !node.is_disabled())
    };
    let choices = |app: &App| (at(app, Role::RadioButton, tell), at(app, Role::RadioButton, auto));
    assert_eq!(at(&app, Role::CheckBox, box_), (true, true));
    assert_eq!(choices(&app), ((false, true), (true, true)));
    app.get_by_role_and_label(Role::RadioButton, tell).click();
    app.run_ok();
    assert_eq!(choices(&app), ((true, true), (false, true)));
    let saved = |fx: &Fixture| Settings::load(fx.settings_path()).0.updates;
    assert_eq!(saved(&fx), TELL_ME);
    // Off: the choice stays, greyed.
    app.get_by_role_and_label(Role::CheckBox, box_).click();
    app.run_ok();
    assert_eq!(choices(&app), ((true, false), (false, false)));
    assert_eq!(saved(&fx), Updating { check: false, automatic: false });
    assert!(app.query_by_label("Checks only when you press Check now.").is_some());
    app.get_by_role_and_label(Role::CheckBox, box_).click();
    app.run_ok();
    assert_eq!(saved(&fx), TELL_ME);
}

/// In a narrow window the word gives way to its dot, which still opens the card.
#[test]
fn in_a_narrow_window_the_word_is_a_dot() {
    let kit = Kit::new();
    kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
    let updates = kit.launch_due("0.1.0");
    let (_fx, mut app) = app_on(&updates, AUTOMATIC, Theme::Light);
    connect(&mut app);
    wait_until(&mut app, "the word", |a| has(a, Role::Button, "Update ready"));
    let width = |app: &App| app.get_by_role_and_label(Role::Button, "Update ready").rect().width();
    assert!(width(&app) > 80.0);
    app.set_size(vec2(420.0, 600.0));
    app.run_ok();
    assert!(width(&app) < 30.0, "{}", width(&app));
    let sql = app.get_by_role_and_label(Role::Button, "New query").rect();
    assert!(!sql.intersects(app.get_by_role_and_label(Role::Button, "Update ready").rect()));
    press(&mut app, "Update ready");
    assert!(app.query_by_label("OttoSQL 0.2.0 is ready").is_some());
}

/// Every look of it, for checking by eye: `OTTOSQL_RENDER_DIR=<folder> cargo test --test updates render`.
#[test]
fn render_updates() {
    let Some(dir) = render_dir() else { return };
    for theme in [Theme::Light, Theme::Dark] {
        let name =
            |what: &str| dir.join(format!("update-{what}-{}.png", format!("{theme:?}").to_lowercase()));
        let mut kit = Kit::new();
        // As big as a real one, but for the hash, which is of what's sent.
        let package = vec![7; 85_000_000];
        kit.server.publish(&kit.signer, "0.2.0", &package);
        let held = Answer { holds_at: Some(38_000_000), ..Answer::ok(package) };
        kit.server.put(&package_path("0.2.0"), held);
        let updates = kit.launch_due("0.1.0");
        let (_fx, mut app) = app_on(&updates, TELL_ME, theme);
        connect(&mut app);
        double_click(&mut app, Role::ListBoxOption, "customers");
        wait_until(&mut app, "the grid", |a| a.state().window_stats()[0].cache.rows > 0);
        wait_until(&mut app, "the word", |a| has(a, Role::Button, "Update available"));
        press(&mut app, "Update available");
        app.render().unwrap().save(name("out")).unwrap();
        press(&mut app, "What's new");
        app.render().unwrap().save(name("whats-new")).unwrap();
        press(&mut app, "Download");
        wait_until_within(&mut app, "38 MB", Duration::from_secs(60), |a| {
            a.query_by_label("38 of 85 MB").is_some()
        });
        app.render().unwrap().save(name("downloading")).unwrap();
        updates_section(&mut app);
        app.render().unwrap().save(name("settings-downloading")).unwrap();
        kit.server.go_on();
        wait_until_within(&mut app, "the end", Duration::from_secs(60), |a| {
            a.query_by_label("0.2.0 is ready, and goes in when you quit.").is_some()
        });
        app.render().unwrap().save(name("settings-ready")).unwrap();
        app.key_press_modifiers(egui::Modifiers::COMMAND, Key::W);
        app.run_ok();
        press(&mut app, "Update ready");
        app.render().unwrap().save(name("ready")).unwrap();

        // What isn't signed, one that can't go in, and the launch after.
        kit = Kit::new();
        kit.server.publish(&Signer::new(), "0.2.0", PACKAGE);
        let (_fx, mut app) = app_on(&kit.launch_due("0.1.0"), AUTOMATIC, theme);
        connect(&mut app);
        wait_until(&mut app, "the word", |a| has(a, Role::Button, "Update refused"));
        press(&mut app, "Update refused");
        app.render().unwrap().save(name("refused")).unwrap();
        kit = Kit::new();
        kit.server.publish(&kit.signer, "0.2.0", PACKAGE);
        *kit.copy.stuck.lock().unwrap() = Some(Stuck::DiskImage);
        let (_fx, mut app) = app_on(&kit.launch_due("0.1.0"), AUTOMATIC, theme);
        connect(&mut app);
        wait_until(&mut app, "the word", |a| has(a, Role::Button, "Update available"));
        press(&mut app, "Update available");
        app.render().unwrap().save(name("stuck")).unwrap();
        kit = Kit::new();
        kit.launch("0.0.9");
        let (_fx, mut app) = app_on(&kit.launch("0.1.0"), OFF, theme);
        connect(&mut app);
        press(&mut app, "Updated to 0.1.0");
        app.render().unwrap().save(name("updated")).unwrap();
        updates_section(&mut app);
        app.render().unwrap().save(name("settings-off")).unwrap();
    }
}
