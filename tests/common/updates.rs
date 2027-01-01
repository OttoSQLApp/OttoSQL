//! For testing updates: keys made on the spot, releases signed with them, a
//! server on this computer that has them as GitHub would, and a stand-in for
//! the copy of OttoSQL that's updated.
#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use minisign::{KeyAlgorithm, KeyPair};
use ottosql::settings::Updating;
use ottosql::update::fetch::{Failed, Source};
use ottosql::update::package::{Download, Installer, Stuck, is_what_was_signed};
use ottosql::update::saved::Saved;
use ottosql::update::signed::{FILE, Keys, Package};
use ottosql::update::{Ask, Updates};
use semver::Version;
use sha2::{Digest, Sha256};

pub const AUTOMATIC: Updating = Updating { check: true, automatic: true };
pub const TELL_ME: Updating = Updating { check: true, automatic: false };
pub const OFF: Updating = Updating { check: false, automatic: true };

pub const DAY: Duration = Duration::from_secs(24 * 60 * 60);

pub fn version(text: &str) -> Version {
    Version::parse(text).unwrap()
}

/// A pair of keys, as minisign makes them.
pub struct Signer(KeyPair);

impl Signer {
    pub fn new() -> Self {
        Self(KeyPair::generate_unencrypted_keypair(KeyAlgorithm::Ed25519).unwrap())
    }

    /// The public half, as in minisign's `.pub` file.
    pub fn public(&self) -> String {
        self.0.pk.to_box().unwrap().into_string()
    }

    pub fn keys(&self) -> Keys {
        Keys::of(&[&self.public()])
    }

    pub fn signature(&self, text: &str) -> String {
        minisign::sign(None, &self.0.sk, text.as_bytes(), Some("OttoSQL"), None).unwrap().into_string()
    }

    /// The file a release carries, signed.
    pub fn sign(&self, release: &str) -> String {
        envelope(release, &self.signature(release))
    }
}

pub fn envelope(release: &str, signature: &str) -> String {
    serde_json::json!({ "release": release, "signature": signature }).to_string()
}

pub fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn package_name(version: &str) -> String {
    format!("OttoSQL-{version}-osx-full.nupkg")
}

/// What a release says of itself, before it's signed.
pub fn release(version: &str, package: &[u8]) -> String {
    let changes = format!(
        "# What's new in OttoSQL\n\n## {version} (2027-01-12)\n\n- Open and save .sql files from a query tab.\n\
         - Connect through the servers in your ~/.ssh/config.\n\n\
         ## 0.1.1 (2027-01-06)\n\n- Fixed: importing a CSV file with an empty last column.\n\n\
         ## 0.1.0 (2027-01-02)\n\n- The first version.\n"
    );
    serde_json::json!({
        "app": "OttoSQL",
        "version": version,
        "packages": { "osx": { "file": package_name(version), "size": package.len(), "sha256": sha256(package) } },
        "changes": changes,
    })
    .to_string()
}

/// An answer of the server's.
#[derive(Clone)]
pub struct Answer {
    pub status: u16,
    pub location: Option<String>,
    pub body: Vec<u8>,
    /// The length it says it has, if that isn't the truth.
    pub says: Option<usize>,
    /// How much it sends before it waits for `Server::go_on`.
    pub holds_at: Option<usize>,
}

impl Answer {
    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self { status: 200, location: None, body: body.into(), says: None, holds_at: None }
    }

    pub fn to(address: &str) -> Self {
        Self { status: 302, location: Some(address.into()), ..Self::ok("") }
    }
}

/// OttoSQL's releases on this computer, laid out as GitHub has them.
pub struct Server {
    pub base: String,
    answers: Arc<Mutex<HashMap<String, Answer>>>,
    seen: Arc<Mutex<Vec<String>>>,
    gate: Arc<(Mutex<bool>, Condvar)>,
}

impl Server {
    pub fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Self {
            base: format!("http://{}", listener.local_addr().unwrap()),
            answers: Arc::default(),
            seen: Arc::default(),
            gate: Arc::default(),
        };
        let (answers, seen, gate) = (server.answers.clone(), server.seen.clone(), server.gate.clone());
        std::thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                let (answers, seen, gate) = (answers.clone(), seen.clone(), gate.clone());
                std::thread::spawn(move || answer(socket, &answers, &seen, &gate));
            }
        });
        server
    }

    pub fn put(&self, path: &str, answer: Answer) {
        self.answers.lock().unwrap().insert(path.to_owned(), answer);
    }

    pub fn put_latest(&self, file: impl Into<Vec<u8>>) {
        self.put(&format!("/releases/latest/download/{FILE}"), Answer::ok(file));
    }

    /// A release, signed by `signer`, with its package.
    pub fn publish(&self, signer: &Signer, version: &str, package: &[u8]) {
        self.put_latest(signer.sign(&release(version, package)));
        self.put(&package_path(version), Answer::ok(package));
    }

    /// Every request's text so far, headers and all.
    pub fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    /// How many asked for the signed file, and how many for a package.
    pub fn asked(&self) -> (usize, usize) {
        let seen = self.seen();
        let packages = seen.iter().filter(|r| r.contains(".nupkg ")).count();
        (seen.len() - packages, packages)
    }

    /// Lets answers that hold go on to their end.
    pub fn go_on(&self) {
        *self.gate.0.lock().unwrap() = true;
        self.gate.1.notify_all();
    }
}

pub fn package_path(version: &str) -> String {
    format!("/releases/download/v{version}/{}", package_name(version))
}

fn answer(
    mut socket: TcpStream,
    answers: &Mutex<HashMap<String, Answer>>,
    seen: &Mutex<Vec<String>>,
    gate: &(Mutex<bool>, Condvar),
) {
    let mut request = Vec::new();
    let mut piece = [0; 4096];
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        match socket.read(&mut piece) {
            Ok(0) | Err(_) => return,
            Ok(n) => request.extend_from_slice(&piece[..n]),
        }
    }
    let request = String::from_utf8_lossy(&request).into_owned();
    let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
    seen.lock().unwrap().push(request);
    let missing = Answer { status: 404, ..Answer::ok("Not Found") };
    let answer = answers.lock().unwrap().get(&path).cloned().unwrap_or(missing);
    let location = answer.location.map(|to| format!("location: {to}\r\n")).unwrap_or_default();
    let length = answer.says.unwrap_or(answer.body.len());
    let head = format!(
        "HTTP/1.1 {} X\r\nconnection: close\r\n{location}content-length: {length}\r\n\r\n",
        answer.status
    );
    let _ = socket.write_all(head.as_bytes());
    let first = answer.holds_at.unwrap_or(answer.body.len());
    let _ = socket.write_all(&answer.body[..first]);
    let _ = socket.flush();
    if first < answer.body.len() {
        let mut open = gate.0.lock().unwrap();
        while !*open {
            open = gate.1.wait(open).unwrap();
        }
        let _ = socket.write_all(&answer.body[first..]);
    }
}

/// A copy of OttoSQL to update: it keeps packages in a folder, and notes what it's told to put in.
pub struct Copy {
    pub channel: Option<String>,
    pub stuck: Mutex<Option<Stuck>>,
    pub folder: PathBuf,
    /// Each version put in, and whether OttoSQL opens again after it.
    pub put_in: Mutex<Vec<(String, bool)>>,
}

impl Copy {
    pub fn at(folder: &Path) -> Self {
        Self {
            channel: Some("osx".into()),
            stuck: Mutex::default(),
            folder: folder.to_path_buf(),
            put_in: Mutex::default(),
        }
    }

    pub fn put_in(&self) -> Vec<(String, bool)> {
        self.put_in.lock().unwrap().clone()
    }
}

impl Installer for Copy {
    fn channel(&self) -> Option<String> {
        self.channel.clone()
    }

    fn version(&self) -> Option<Version> {
        None
    }

    fn stuck(&self) -> Option<Stuck> {
        self.stuck.lock().unwrap().clone()
    }

    fn holds(&self, package: &Package) -> bool {
        is_what_was_signed(&self.folder.join(&package.file), package)
    }

    fn keep(&self, _: &Version, package: &Package, download: Download) -> Result<(), Failed> {
        let path = self.folder.join(&package.file);
        if is_what_was_signed(&path, package) {
            return Ok(());
        }
        let result = download(&path).and_then(|()| {
            if is_what_was_signed(&path, package) { Ok(()) } else { Err(Failed::NotWhatWasSigned) }
        });
        if result.is_err() {
            let _ = std::fs::remove_file(&path);
        }
        result
    }

    fn put_in(&self, version: &Version, _: &Package, reopen: bool) -> Result<(), String> {
        self.put_in.lock().unwrap().push((version.to_string(), reopen));
        Ok(())
    }
}

/// OttoSQL 0.1.0 on this computer, a release server, and the key it knows.
pub struct Kit {
    pub folder: tempfile::TempDir,
    pub server: Server,
    pub signer: Signer,
    pub copy: Arc<Copy>,
    pub runtime: tokio::runtime::Runtime,
    pub ctx: egui::Context,
    pub now: SystemTime,
}

impl Kit {
    pub fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let copy = Arc::new(Copy::at(folder.path()));
        let runtime =
            tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let (server, signer) = (Server::new(), Signer::new());
        // A little ahead of the real clock, which a launch reads for itself: were a launch later than
        // this, by a second ticking over in between, the clock would seem to have been set back.
        let now = SystemTime::now() + Duration::from_secs(60);
        Self { folder, server, signer, copy, runtime, ctx: egui::Context::default(), now }
    }

    pub fn file(&self) -> PathBuf {
        self.folder.path().join("updates.json")
    }

    /// Opens OttoSQL, of that version.
    pub fn launch(&self, current: &str) -> Arc<Updates> {
        let source = Source::at(&self.server.base);
        let keys = self.signer.keys();
        Arc::new(Updates::new(version(current), self.copy.clone(), source, keys, Some(self.file())))
    }

    /// Opens it for the app, by the real clock: its day's check is due.
    pub fn launch_due(&self, current: &str) -> Arc<Updates> {
        let two_days_ago = SystemTime::now() - 2 * DAY;
        let asked = two_days_ago.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() as i64;
        let saved = Saved { ran: Some(current.into()), asked: Some(asked), ..Saved::default() };
        saved.write(&self.file());
        self.launch(current)
    }

    /// The same, a day after it last checked.
    pub fn launch_a_day_later(&mut self, current: &str) -> Arc<Updates> {
        let updates = self.launch(current);
        self.now += DAY + Duration::from_secs(1);
        updates
    }

    pub fn tick(&self, updates: &Arc<Updates>, how: Updating) {
        updates.tick(how, self.now, self.runtime.handle(), &self.ctx);
    }

    /// Runs the app's ticks until `there`, or says what it's at instead.
    #[track_caller]
    pub fn until(&self, updates: &Arc<Updates>, how: Updating, mut there: impl FnMut(&Updates) -> bool) {
        let began = Instant::now();
        loop {
            self.tick(updates, how);
            if there(updates) {
                return;
            }
            let (notice, status) = (updates.notice(how), updates.status(how, self.now));
            assert!(began.elapsed() < Duration::from_secs(20), "never got there: {notice:?}, {status:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Runs them until nothing's going on, which is what's seen after a while.
    pub fn settle(&self, updates: &Arc<Updates>, how: Updating) {
        for _ in 0..3 {
            self.until(updates, how, |u| {
                let text = u.status(how, self.now).text;
                text != "Checking…" && !text.starts_with("Downloading")
            });
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    pub fn ask(&self, updates: &Arc<Updates>, ask: Ask, how: Updating) {
        updates.ask(ask, &self.ctx);
        self.settle(updates, how);
    }

    /// The toolbar's word, if it has one.
    pub fn word(&self, updates: &Updates, how: Updating) -> Option<String> {
        updates.notice(how).map(|notice| notice.word)
    }

    pub fn status(&self, updates: &Updates, how: Updating) -> String {
        updates.status(how, self.now).text
    }
}
