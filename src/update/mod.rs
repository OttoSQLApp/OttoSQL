//! Updating OttoSQL from inside it (XP-10; design/auto-update.html, 2026-12-31).
//!
//! Once a day it reads the newest release's signed file (`signed`, `fetch`). If
//! that's a newer version, signed with OttoSQL's key, its package is downloaded,
//! by itself or once Download is pressed, checked against the signed file, and
//! put in as OttoSQL quits (`package`). The windows on a database say so in their
//! toolbars (`notice`), and Settings → Updates says it all (`status`).
//!
//! One `Updates` serves every window, kept in the egui context as the AI's
//! service is. Windows only ask (`Updates::ask`); the app does the work on its
//! next tick (`Updates::tick`), so there's one place where any of it starts.

pub mod changes;
pub mod fetch;
pub mod package;
pub mod saved;
pub mod signed;
pub mod views;
mod words;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use egui::ViewportId;
use semver::Version;
use tokio::runtime::Handle;

use crate::settings::Updating;
use changes::Changes;
use fetch::{Failed, Source};
use package::{Installer, Stuck, Velopack};
use saved::Saved;
use signed::{Keys, Package, Release, Wrong};
pub use words::{Notice, Status, Tone};

/// Once a day at most.
const EVERY: i64 = 24 * 60 * 60;
/// How often the time is looked at while the app stays open: a timer set for
/// tomorrow doesn't count the hours a laptop sleeps.
const LOOK: Duration = Duration::from_secs(60 * 60);

/// What a window can ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    /// Check now, whatever the setting says.
    Check,
    /// Download the version that's out, and put it in as OttoSQL quits.
    Download,
    /// Quit, put it in, and open again.
    Restart,
}

/// What a notice, or Settings, offers to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    WhatsNew,
    Download,
    Restart,
    /// The page where problems are reported.
    Report,
    /// The releases page, for a copy that can't replace itself.
    Releases,
}

/// Where the newest version there is has got to.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Stage {
    /// None is known that's newer than this one.
    Newest,
    /// One's out.
    Out,
    /// It's coming.
    Downloading { got: u64 },
    /// It's here, and what was signed.
    Ready,
    /// Something wasn't signed by OttoSQL: a version's package, or GitHub's answer.
    Refused(Option<Version>),
}

/// What the last check that was asked for came to, said in Settings.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Said {
    Newest,
    Failed(Failed),
}

struct State {
    saved: Saved,
    /// The newest version, while it's newer than this one.
    release: Option<Release>,
    stage: Stage,
    checking: bool,
    /// Something was asked for in this launch, so it's shown whatever Settings says.
    asked: bool,
    /// Hidden with ×, until OttoSQL is next opened.
    hidden: bool,
    said: Option<Said>,
    /// Why the last download failed; by itself, it isn't tried again before the next check.
    failed: Option<Failed>,
    /// The version that ran before this one, if this is its first launch.
    before: Option<Version>,
    /// Waiting for the app to see to them.
    asks: Vec<Ask>,
    /// Restart now was pressed: once OttoSQL has quit, it opens again.
    restarting: bool,
    /// What keeps this copy from being replaced, as of the last check.
    stuck: Option<Stuck>,
    /// Whether what an earlier launch downloaded has been looked for, or is being now.
    looked: Looked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Looked {
    NotYet,
    Now,
    Done,
}

/// This copy of OttoSQL's updates.
pub struct Updates {
    current: Version,
    installer: Arc<dyn Installer>,
    /// The installer's channel: None for a copy built from source.
    channel: Option<String>,
    source: Arc<Source>,
    keys: Keys,
    file: Option<PathBuf>,
    state: Mutex<State>,
    /// Goes up with every change that's to be seen.
    version: AtomicU64,
    /// OttoSQL is quitting: a download under way stops.
    leaving: AtomicBool,
}

/// Velopack's part of starting the app: its installer's steps on Windows, which
/// may end the process. Call before anything else. It doesn't put in an update
/// that's waiting, as it would by itself: only what's been checked goes in.
pub fn start() {
    let mut app = velopack::VelopackApp::build().set_auto_apply_on_startup(false);
    if cfg!(target_os = "linux")
        && let Some(paths) = package::locate()
    {
        app = app.set_locator(paths);
    }
    app.run();
}

fn id() -> egui::Id {
    egui::Id::unique("ottosql-updates")
}

pub fn install(ctx: &egui::Context, updates: Arc<Updates>) {
    ctx.data_mut(|d| d.insert_temp(id(), updates));
}

/// The app's updates; when none were installed (tests), a copy that has none.
pub fn get(ctx: &egui::Context) -> Arc<Updates> {
    ctx.data_mut(|d| d.get_temp_mut_or_insert_with(id(), || Arc::new(Updates::none())).clone())
}

fn seconds(now: SystemTime) -> i64 {
    now.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64)
}

/// The version this program was built as.
fn built_as() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo.toml's version is one")
}

impl Updates {
    /// `updates.json` in the same folder as the connection library.
    pub fn beside(library: &Path) -> PathBuf {
        library.with_file_name("updates.json")
    }

    /// The app's own: from GitHub, with OttoSQL's keys, for this copy.
    pub fn open(file: PathBuf) -> Self {
        let installer = Velopack::here();
        let current = installer.version().unwrap_or_else(built_as);
        Self::new(current, Arc::new(installer), Source::github(), Keys::built_in(), Some(file))
    }

    /// A copy with no updates of its own, as one built from source.
    pub fn none() -> Self {
        Self::new(built_as(), Arc::new(Velopack::at(None)), Source::github(), Keys::of(&[]), None)
    }

    pub fn new(
        current: Version,
        installer: Arc<dyn Installer>,
        source: Source,
        keys: Keys,
        file: Option<PathBuf>,
    ) -> Self {
        let mut saved = file.as_deref().map(Saved::read).unwrap_or_default();
        let before = saved.ran.as_deref().and_then(|ran| Version::parse(ran).ok());
        let before = before.filter(|before| *before < current);
        let ran = Some(current.to_string());
        // The first launch ever doesn't check: what was just downloaded is the newest, and it
        // leaves a day to find the setting before GitHub is asked anything.
        let first = saved.ran.is_none() && saved.asked.is_none();
        let mut changed = saved.ran != ran;
        saved.ran = ran;
        if first {
            saved.asked = Some(seconds(SystemTime::now()));
        }
        let release = saved.release.as_deref().and_then(|file| signed::open(file, &keys).ok());
        let release = release.filter(|release| release.version > current);
        if release.is_none() && (saved.release.is_some() || saved.approved.is_some()) {
            (saved.release, saved.approved) = (None, None);
            changed = true;
        }
        if let Some(file) = &file
            && changed
        {
            saved.write(file);
        }
        // Updates need both: a package to replace this copy with, and a key to know it by.
        let channel = installer.channel().filter(|_| !keys.is_empty());
        let stage = if release.is_some() { Stage::Out } else { Stage::Newest };
        let state = State {
            saved,
            release,
            stage,
            checking: false,
            asked: false,
            hidden: false,
            said: None,
            failed: None,
            before,
            asks: Vec::new(),
            restarting: false,
            stuck: channel.as_ref().and_then(|_| installer.stuck()),
            looked: Looked::NotYet,
        };
        Self {
            current,
            installer,
            channel,
            source: Arc::new(source),
            keys,
            file,
            state: Mutex::new(state),
            version: AtomicU64::new(0),
            leaving: AtomicBool::new(false),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("updates")
    }

    /// Goes up with every change there is to show; the app redraws its windows then.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    fn changed(&self, ctx: &egui::Context) {
        self.version.fetch_add(1, Ordering::Relaxed);
        ctx.request_repaint_of(ViewportId::ROOT);
    }

    fn save(&self, saved: &Saved) {
        if let Some(file) = &self.file {
            saved.write(file);
        }
    }

    /// Asks for something; the app sees to it on its next tick.
    pub fn ask(&self, ask: Ask, ctx: &egui::Context) {
        self.state().asks.push(ask);
        ctx.request_repaint_of(ViewportId::ROOT);
    }

    /// Hides the notice in every window, until OttoSQL is next opened.
    pub fn hide(&self, ctx: &egui::Context) {
        self.state().hidden = true;
        self.changed(ctx);
    }

    /// The version that's running.
    pub fn current(&self) -> &Version {
        &self.current
    }

    /// Whether this copy updates itself at all.
    pub fn works(&self) -> bool {
        self.channel.is_some()
    }

    /// What the toolbar says now, if anything.
    pub fn notice(&self, how: Updating) -> Option<Notice> {
        let state = self.state();
        words::notice(&state, &self.seen(&state, how), how, &self.current)
    }

    /// What Settings → Updates says under the version.
    pub fn status(&self, how: Updating, now: SystemTime) -> Status {
        let state = self.state();
        words::status(&state, &self.seen(&state, how), how, self.works(), now)
    }

    /// What's new: every version an update would skip, or did, the newest first.
    pub fn whats_new(&self) -> Vec<Changes> {
        let state = self.state();
        match (&state.release, &state.before) {
            (Some(release), _) => changes::between(&release.changes, &self.current, &release.version),
            (None, Some(before)) => changes::between(changes::BUILT_WITH, before, &self.current),
            (None, None) => Vec::new(),
        }
    }

    /// What What's new offers: Download, or Restart now.
    pub fn next(&self, how: Updating) -> Option<Act> {
        let state = self.state();
        match self.seen(&state, how) {
            Seen::Out { stuck: None, .. } => Some(Act::Download),
            Seen::Ready { .. } => Some(Act::Restart),
            _ => None,
        }
    }

    /// This copy's package in the newest release.
    fn package(&self, state: &State) -> Option<(Version, Package)> {
        let release = state.release.as_ref()?;
        let package = release.packages.get(self.channel.as_deref()?)?;
        Some((release.version.clone(), package.clone()))
    }

    /// Whether the version that's out may go in as OttoSQL quits: its Download
    /// was pressed, or Settings says to.
    fn may_go_in(state: &State, how: Updating) -> bool {
        let version = state.release.as_ref().map(|release| release.version.to_string());
        (how.check && how.automatic) || (version.is_some() && version == state.saved.approved)
    }

    /// The stage, as it's to be seen.
    fn seen(&self, state: &State, how: Updating) -> Seen {
        let Some((version, package)) = self.package(state) else {
            return match (&state.stage, &state.before) {
                (Stage::Refused(version), _) => Seen::Refused(version.clone()),
                (_, Some(_)) => Seen::Updated,
                (_, None) => Seen::Newest,
            };
        };
        let size = package.size;
        match &state.stage {
            Stage::Downloading { got } => Seen::Downloading { version, got: *got, size },
            Stage::Ready if Self::may_go_in(state, how) => Seen::Ready { version },
            Stage::Refused(version) => Seen::Refused(version.clone()),
            // One that came by itself, before Settings was set to ask first, is still to be asked about.
            Stage::Ready | Stage::Out | Stage::Newest => {
                Seen::Out { version, size, stuck: state.stuck.clone(), failed: state.failed.clone() }
            }
        }
    }

    /// Whether Restart now was pressed since this was last asked, with a version ready to go in.
    pub fn take_restart(&self) -> bool {
        let mut state = self.state();
        let asked = state.asks.contains(&Ask::Restart) && state.stage == Stage::Ready;
        state.asks.retain(|ask| *ask != Ask::Restart);
        state.restarting |= asked;
        asked
    }

    /// Cancel, in a window with staged edits: OttoSQL goes on, and what's ready waits.
    pub fn stay(&self) {
        self.state().restarting = false;
    }

    /// Sees to what's been asked for, and to the day's check. The app calls it on every tick.
    pub fn tick(self: &Arc<Self>, how: Updating, now: SystemTime, runtime: &Handle, ctx: &egui::Context) {
        if !self.works() {
            self.state().asks.clear();
            return;
        }
        let now = seconds(now);
        if how.check {
            ctx.request_repaint_after_for(LOOK, ViewportId::ROOT);
        }
        let mut state = self.state();
        if state.looked == Looked::NotYet {
            state.looked = if state.release.is_some() { Looked::Now } else { Looked::Done };
            if state.looked == Looked::Now {
                // A thread of its own, as it may read a whole package.
                let (updates, ctx) = (Arc::clone(self), ctx.clone());
                std::thread::spawn(move || {
                    updates.look();
                    updates.state().looked = Looked::Done;
                    updates.changed(&ctx);
                });
            }
        }
        // One thing at a time: what's asked for meanwhile waits for its end, which wakes the app.
        if state.checking || state.looked == Looked::Now {
            return;
        }
        let asks: Vec<Ask> = state.asks.extract_if(.., |ask| *ask != Ask::Restart).collect();
        if asks.contains(&Ask::Download) {
            self.download(&mut state, true, runtime, ctx);
        }
        if asks.contains(&Ask::Check) {
            self.check(&mut state, true, how, now, runtime, ctx);
        } else if how.check && due(state.saved.asked, now) {
            self.check(&mut state, false, how, now, runtime, ctx);
        }
        // By itself, once a check: a download that failed waits for the next.
        if how.check && how.automatic && !state.checking && state.failed.is_none() {
            self.download(&mut state, false, runtime, ctx);
        }
    }

    /// Finds out whether the newest version's package is here already.
    fn look(&self) {
        let Some((_, package)) = self.package(&self.state()) else { return };
        let here = self.installer.holds(&package);
        let mut state = self.state();
        if state.stage == Stage::Out && here {
            state.stage = Stage::Ready;
        }
    }

    /// Asks GitHub for the newest release's signed file.
    fn check(
        self: &Arc<Self>,
        state: &mut State,
        asked: bool,
        how: Updating,
        now: i64,
        runtime: &Handle,
        ctx: &egui::Context,
    ) {
        if state.checking || matches!(state.stage, Stage::Downloading { .. }) {
            return;
        }
        state.checking = true;
        state.said = None;
        state.stuck = self.installer.stuck();
        state.saved.asked = Some(now);
        self.save(&state.saved);
        self.changed(ctx);
        let (updates, ctx) = (Arc::clone(self), ctx.clone());
        runtime.spawn(async move {
            let answer = updates.source.latest().await;
            // Off this thread, as it may read a whole package.
            let done = tokio::task::spawn_blocking(move || {
                updates.answered(answer, asked, how, now);
                updates.look();
                updates.state().checking = false;
                updates.changed(&ctx);
            });
            let _ = done.await;
        });
    }

    /// What a check came to.
    fn answered(&self, answer: Result<String, Failed>, asked: bool, how: Updating, now: i64) {
        let read = answer.and_then(|file| match signed::open(&file, &self.keys) {
            Ok(release) => Ok(Some((file, release))),
            Err(Wrong::Signature) => Ok(None),
            Err(Wrong::Form) => Err(Failed::Unreadable),
        });
        let mut state = self.state();
        let (file, release) = match read {
            Ok(Some(read)) => read,
            Ok(None) => {
                self.refuse(&mut state, None);
                return;
            }
            Err(why) => {
                // Only one that was asked for says it couldn't: the next day's tries again.
                state.said = asked.then_some(Said::Failed(why));
                return;
            }
        };
        state.saved.answered = Some(now);
        state.failed = None;
        let ours = self.channel.as_ref().is_some_and(|channel| release.packages.contains_key(channel));
        if release.version > self.current && ours {
            // Whatever GitHub has now, so that a version taken back there isn't put in here.
            if state.release.as_ref() != Some(&release) || state.stage != Stage::Ready {
                state.stage = Stage::Out;
            }
            (state.release, state.saved.release) = (Some(release), Some(file));
        } else {
            (state.release, state.saved.release) = (None, None);
            state.stage = Stage::Newest;
            state.said = asked.then_some(Said::Newest);
        }
        if asked && state.release.is_some() {
            state.hidden = false;
            // What comes by itself needs no card; the rest was asked for.
            state.asked |= !(how.check && how.automatic);
        }
        self.save(&state.saved);
    }

    /// Something wasn't signed by OttoSQL: what's known of it goes.
    fn refuse(&self, state: &mut State, version: Option<Version>) {
        state.stage = Stage::Refused(version);
        state.release = None;
        (state.saved.release, state.saved.approved) = (None, None);
        state.hidden = false;
        state.said = None;
        self.save(&state.saved);
    }

    /// Downloads the version that's out.
    fn download(self: &Arc<Self>, state: &mut State, asked: bool, runtime: &Handle, ctx: &egui::Context) {
        let Some((version, package)) = self.package(state) else { return };
        if state.stuck.is_some() {
            return;
        }
        if asked {
            // Yes to downloading it and to putting it in.
            state.saved.approved = Some(version.to_string());
            self.save(&state.saved);
            (state.asked, state.hidden) = (true, false);
            self.changed(ctx);
        }
        if state.stage != Stage::Out {
            return;
        }
        state.stage = Stage::Downloading { got: 0 };
        state.failed = None;
        self.changed(ctx);
        let (updates, runtime, ctx) = (Arc::clone(self), runtime.clone(), ctx.clone());
        // A thread of its own: the app's runtime waits for its own threads as OttoSQL quits.
        std::thread::spawn(move || {
            let result = updates.fetch(&version, &package, runtime);
            let mut state = updates.state();
            match result {
                Ok(()) => state.stage = Stage::Ready,
                Err(Failed::NotWhatWasSigned) => updates.refuse(&mut state, Some(version)),
                Err(why) => {
                    state.stage = Stage::Out;
                    state.failed = Some(why);
                }
            }
            drop(state);
            updates.changed(&ctx);
        });
    }

    fn fetch(self: &Arc<Self>, version: &Version, package: &Package, runtime: Handle) -> Result<(), Failed> {
        let (updates, wanted, which) = (Arc::clone(self), package.clone(), version.clone());
        let download = move |to: &Path| {
            let got = |bytes| {
                // Windows showing it ask for it as they draw.
                if let Stage::Downloading { got } = &mut updates.state().stage {
                    *got = bytes;
                }
            };
            let go_on = || !updates.leaving.load(Ordering::Relaxed);
            runtime.block_on(updates.source.package(&which, &wanted, to, &got, &go_on))
        };
        self.installer.keep(version, package, Arc::new(download))
    }

    /// OttoSQL is quitting: puts in what's ready, if it may go in, once the
    /// process has ended; and opens OttoSQL again after Restart now. The package
    /// is checked against the signed file once more, as it's been lying there.
    pub fn leave(&self, how: Updating) -> Result<Option<Version>, String> {
        self.leaving.store(true, Ordering::Relaxed);
        let state = self.state();
        if state.stage != Stage::Ready || !(state.restarting || Self::may_go_in(&state, how)) {
            return Ok(None);
        }
        let Some((version, package)) = self.package(&state) else { return Ok(None) };
        if !self.installer.holds(&package) {
            return Err(format!("the package of {version} has changed since it was downloaded"));
        }
        self.installer.put_in(&version, &package, state.restarting)?;
        Ok(Some(version))
    }
}

/// Whether a day has gone by since the last check, or the clock's been set back.
fn due(asked: Option<i64>, now: i64) -> bool {
    asked.is_none_or(|asked| now >= asked + EVERY || now < asked)
}

/// The newest version, as Settings lets it be seen.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Seen {
    Newest,
    /// This is the first launch of a new version.
    Updated,
    Out {
        version: Version,
        size: u64,
        stuck: Option<Stuck>,
        failed: Option<Failed>,
    },
    Downloading {
        version: Version,
        got: u64,
        size: u64,
    },
    Ready {
        version: Version,
    },
    Refused(Option<Version>),
}
