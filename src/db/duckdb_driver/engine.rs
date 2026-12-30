//! One DuckDB engine for each file, whatever has it open: a window's pages, its
//! query tabs, another window. Everything here is about never harming the file.
//!
//! - **One engine.** DuckDB doesn't notice a file opened twice in one program: two
//!   engines each write their own idea of it, and rows committed in one are gone
//!   (100,000 of them, tried 23 Dec 2026). So files are known by what they are,
//!   not by their path, and a second opening gets the engine that's there.
//! - **Nobody else touches it.** On a Mac and Linux, DuckDB's lock on the file goes
//!   the moment this program closes the file by any other way, even one only read
//!   (tried 24 Dec 2026): another program could then change it under us. So its
//!   first bytes are read before an engine opens it, never while one has it. SQLite's
//!   locks go the same way, so a file it has open isn't looked at from here either.
//! - **Shut in.** Before any SQL runs, an engine is told to read no other file, go
//!   online for nothing and fetch no extension, and then to let nobody change that.
//! - **Nothing left beside it.** A sort too big for memory spills to a folder of
//!   ours, not to DuckDB's own choice, `<file>.tmp`.

use std::ffi::c_void;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use duckdb::{AccessMode, Config, Connection};

use crate::db::Failure;

/// The engines open now. Its lock is held while one opens or closes, so a file
/// closing isn't opened again beside itself.
static OPEN: Mutex<Vec<Open>> = Mutex::new(Vec::new());

struct Open {
    file: FileId,
    /// How many [`Held`] there are. The last closes it.
    holders: usize,
    engine: Arc<Engine>,
}

struct Engine {
    /// Opened so the file can be changed.
    change: bool,
    /// What DuckDB calls the file in SQL, made from its name: `sales` for `sales.duckdb`.
    catalog: String,
    /// Only to make others from ([`Held::connect`]).
    root: Mutex<Connection>,
    spill: PathBuf,
}

/// An engine, kept open as long as this or a clone of it is. What's running keeps
/// one of its own.
pub(super) struct Held(Option<Arc<Engine>>);

/// A connection of its own on an engine, with its own transaction and settings.
pub(super) struct Conn {
    /// Before `engine`, so it's closed first.
    connection: Connection,
    engine: Held,
}

/// What a file is, however it's reached: by a link, another case, a relative path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::db) struct FileId {
    #[cfg(unix)]
    device_and_inode: (u64, u64),
    #[cfg(not(unix))]
    path: PathBuf,
}

impl FileId {
    /// Asks about the file without opening it, which would cost an engine its lock.
    fn of(path: &Path) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let about = std::fs::metadata(path)?;
            Ok(Self { device_and_inode: (about.dev(), about.ino()) })
        }
        // Windows itself refuses a second opening, so a path is enough to say why.
        #[cfg(not(unix))]
        Ok(Self { path: std::fs::canonicalize(path)? })
    }
}

fn open_now() -> MutexGuard<'static, Vec<Open>> {
    OPEN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether an engine has this file, so nothing else here may open it.
pub(super) fn has(path: &Path) -> bool {
    FileId::of(path).is_ok_and(|file| open_now().iter().any(|o| o.file == file))
}

/// Whether it's a DuckDB file, for one SQLite has turned away.
pub(in crate::db) fn is_one(path: &Path) -> bool {
    // Held until the look is over, so no engine opens it meanwhile.
    let open = open_now();
    let Ok(file) = FileId::of(path) else { return false };
    open.iter().any(|o| o.file == file) || first_bytes(path).is_ok_and(|start| is_duck(&start))
}

/// The files open as SQLite's, each until the last of what [`sqlite_opens`] gave goes.
static SQLITE: Mutex<Vec<Weak<FileId>>> = Mutex::new(Vec::new());

/// Says a file is open as SQLite's, for as long as what's returned is kept.
pub(in crate::db) fn sqlite_opens(path: &Path) -> Option<Arc<FileId>> {
    let file = Arc::new(FileId::of(path).ok()?);
    let mut files = SQLITE.lock().unwrap_or_else(PoisonError::into_inner);
    files.retain(|f| f.strong_count() > 0);
    files.push(Arc::downgrade(&file));
    Some(file)
}

/// Whether a window here has this file open as SQLite's: then it isn't to be looked at.
pub(in crate::db) fn sqlite_has(path: &Path) -> bool {
    let files = SQLITE.lock().unwrap_or_else(PoisonError::into_inner);
    FileId::of(path).is_ok_and(|file| files.iter().filter_map(Weak::upgrade).any(|f| *f == file))
}

/// How long an engine open the other way is given to close: a window just closed, or turned
/// back to its connection to untick Read-only, may still be letting go of it.
const LETTING_GO: Duration = Duration::from_millis(500);

/// The engine for a file, opened if none is. `change`: so it can be changed.
pub(super) fn open(path: &Path, change: bool) -> Result<Held, Failure> {
    register_pieces()?;
    let until = Instant::now() + LETTING_GO;
    loop {
        let mut open = open_now();
        let file =
            FileId::of(path).map_err(|e| Failure::plain(format!("Couldn't open {}: {e}", name(path))))?;
        let Some(there) = open.iter_mut().find(|o| o.file == file) else {
            // Only now, when no engine of ours has it: see the top.
            look_first(path)?;
            let engine = Arc::new(Engine::start(path, change)?);
            open.push(Open { file, holders: 1, engine: engine.clone() });
            return Ok(Held(Some(engine)));
        };
        if there.engine.change == change {
            there.holders += 1;
            return Ok(Held(Some(there.engine.clone())));
        }
        if Instant::now() >= until {
            return Err(open_the_other_way(path, there.engine.change));
        }
        // It needs the list to close.
        drop(open);
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn connect(path: &Path, change: bool) -> Result<Connection, duckdb::Error> {
    let mode = if change { AccessMode::ReadWrite } else { AccessMode::ReadOnly };
    Config::default()
        .access_mode(mode)
        .and_then(|c| c.enable_autoload_extension(false))
        .and_then(|c| c.with("autoinstall_known_extensions", "false"))
        .and_then(|c| Connection::open_with_flags(path, c))
}

impl Engine {
    fn start(path: &Path, change: bool) -> Result<Self, Failure> {
        let connection = connect(path, change).map_err(|e| wont_open(&e.to_string(), path, change))?;
        let spill =
            spill_folder().map_err(|e| Failure::plain(format!("Couldn't make a folder to work in: {e}")))?;
        let catalog = connection
            .query_row("SELECT current_database()", [], |row| row.get(0))
            .map_err(|e| Failure::plain(e.to_string()))?;
        let engine = Self { change, catalog, root: Mutex::new(connection), spill };
        engine.shut_in().map_err(|e| Failure::plain(format!("DuckDB couldn't be shut in: {e}")))?;
        Ok(engine)
    }

    /// In this order: the folder can't be set once other files are out of reach, nor
    /// anything once it's locked. What may still be set is each connection's own way of
    /// showing and sorting, and nothing that reaches outside.
    fn shut_in(&self) -> Result<(), duckdb::Error> {
        let spill = self.spill.to_string_lossy().replace('\'', "''");
        self.root.lock().unwrap_or_else(PoisonError::into_inner).execute_batch(&format!(
            "SET temp_directory = '{spill}'; \
             SET allow_community_extensions = false; \
             SET allowed_configs = ['TimeZone', 'Calendar', 'default_order', 'default_null_order', \
                                    'errors_as_json']; \
             SET enable_external_access = false; \
             SET lock_configuration = true"
        ))
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.spill);
    }
}

impl Held {
    fn engine(&self) -> &Arc<Engine> {
        self.0.as_ref().expect("only taken as it's dropped")
    }

    pub(super) fn catalog(&self) -> &str {
        &self.engine().catalog
    }

    pub(super) fn can_change(&self) -> bool {
        self.engine().change
    }

    /// Another connection on it, which says what's wrong in a form that can be read
    /// ([`super::read::Said`]), not only in words.
    pub(super) fn connect(&self) -> Result<Conn, duckdb::Error> {
        let connection = self.engine().root.lock().unwrap_or_else(PoisonError::into_inner).try_clone()?;
        connection.execute_batch("SET errors_as_json = true")?;
        Ok(Conn { connection, engine: self.clone() })
    }
}

impl Clone for Held {
    fn clone(&self) -> Self {
        let engine = self.engine().clone();
        if let Some(there) = open_now().iter_mut().find(|o| Arc::ptr_eq(&o.engine, &engine)) {
            there.holders += 1;
        }
        Held(Some(engine))
    }
}

impl Drop for Held {
    /// The last one closes the engine, and its file, before the list's lock goes: whoever
    /// opens the file next has it to themselves.
    fn drop(&mut self) {
        let mut open = open_now();
        let Some(engine) = self.0.take() else { return };
        let Some(at) = open.iter().position(|o| Arc::ptr_eq(&o.engine, &engine)) else { return };
        open[at].holders -= 1;
        let last = (open[at].holders == 0).then(|| open.remove(at));
        drop((engine, last));
    }
}

impl Conn {
    pub(super) fn raw(&self) -> &Connection {
        &self.connection
    }

    pub(super) fn engine(&self) -> &Held {
        &self.engine
    }
}

/// A folder of this run's own for what doesn't fit in memory, which is the user's
/// data: only they can read it.
fn spill_folder() -> std::io::Result<PathBuf> {
    static MADE: AtomicU64 = AtomicU64::new(0);
    let own = format!("ottosql-duckdb-{}-{}", std::process::id(), MADE.fetch_add(1, Ordering::Relaxed));
    let folder = std::env::temp_dir().join(own);
    let mut make = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
    // One left by a run that had this number before and didn't end well.
    let _ = std::fs::remove_dir_all(&folder);
    make.create(&folder)?;
    Ok(folder)
}

// ---- What's linked beside DuckDB --------------------------------------------------

type Describe = unsafe extern "C" fn(*mut c_void) -> i32;

unsafe extern "C" {
    fn duckdb_register_static_extension(describe: Describe) -> i32;
    fn duckdb_extension_core_functions_describe(descriptor: *mut c_void) -> i32;
    fn duckdb_extension_json_describe(descriptor: *mut c_void) -> i32;
    fn duckdb_extension_icu_describe(descriptor: *mut c_void) -> i32;
}

/// Tells DuckDB of the pieces build.rs links, once: every engine after has them.
pub(super) fn register_pieces() -> Result<(), Failure> {
    static DONE: OnceLock<bool> = OnceLock::new();
    let done = *DONE.get_or_init(|| {
        [
            duckdb_extension_core_functions_describe as Describe,
            duckdb_extension_json_describe,
            duckdb_extension_icu_describe,
        ]
        .into_iter()
        // SAFETY: each is an extension's own describe function, from the same build of DuckDB
        // as the library (scripts/duckdb.sh), which is what this is for. Nothing of ours is
        // passed, and calling it again would do nothing.
        .all(|describe| unsafe { duckdb_register_static_extension(describe) } == 0)
    });
    if done { Ok(()) } else { Err(Failure::plain("DuckDB couldn't start: a part of it is missing.")) }
}

// ---- When it won't open -----------------------------------------------------------

pub(in crate::db) fn name(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

fn first_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut start = Vec::new();
    std::fs::File::open(path)?.take(16).read_to_end(&mut start)?;
    Ok(start)
}

fn is_duck(start: &[u8]) -> bool {
    start.get(8..12) == Some(b"DUCK")
}

fn isnt_one(path: &Path, hint: &str) -> Failure {
    Failure::new(format!("{} isn't a DuckDB file", name(path)), hint)
}

pub(in crate::db) fn is_sqlite(path: &Path) -> Failure {
    isnt_one(path, "It's a SQLite database: pick SQLite at the top right.")
}

/// Its first bytes: another kind of file is said to be one, and an empty one is never
/// opened, as DuckDB would make it a database.
fn look_first(path: &Path) -> Result<(), Failure> {
    let start = first_bytes(path).map_err(|e| {
        if cfg!(windows) && e.raw_os_error() == Some(IN_USE) {
            // What another program has open to change can't even be looked at. DuckDB finds out
            // whose it is; should it be let go just then, reading changes nothing.
            let said = connect(path, false).err().map(|e| e.to_string()).unwrap_or_default();
            return told(&said, &name(path), false, Some(IN_USE));
        }
        Failure::plain(format!("Couldn't read {}: {e}", name(path)))
    })?;
    if start.starts_with(b"SQLite format 3\0") {
        return Err(is_sqlite(path));
    }
    if !is_duck(&start) {
        let hint = if start.is_empty() { "It's empty." } else { "Check that it's the file you meant." };
        return Err(isnt_one(path, hint));
    }
    Ok(())
}

/// A file is open one way at a time: DuckDB has no engine that's both.
fn open_the_other_way(path: &Path, changing: bool) -> Failure {
    let file = name(path);
    if changing {
        Failure::new(
            format!("{file} is open for changes in another window"),
            "Untick Read-only to open it the same way, or close that window first.",
        )
    } else {
        Failure::new(
            format!("{file} is open read-only in another window"),
            "Close that window first to open it for changes.",
        )
    }
}

/// Windows' numbers for a file that's in use and for one this account may not open so: its
/// words for them are in the computer's language.
pub(super) const IN_USE: i32 = 32;
pub(super) const DENIED: i32 = 5;

fn wont_open(said: &str, path: &Path, change: bool) -> Failure {
    // Never asked on a Mac and Linux: see the top.
    let number = cfg!(windows)
        .then(|| std::fs::OpenOptions::new().read(true).write(change).open(path).err()?.raw_os_error())
        .flatten();
    told(said, &name(path), change, number)
}

/// DuckDB's reason, said plainly where it's one we know (design/duckdb-form.html), and with
/// it the `number` Windows has for it.
pub(super) fn told(said: &str, file: &str, change: bool, number: Option<i32>) -> Failure {
    let holder = holder(said);
    if holder.is_some() || number == Some(IN_USE) {
        let who = holder.map_or("Another program has it open".to_owned(), |(program, process)| {
            format!("{program} (process {process}) has it open")
        });
        // It's only reading, or DuckDB wouldn't offer to let us read too. On Windows, whose way
        // of naming it the second is, we've just had a look at the file, so it lets others read.
        if change && ["read-only mode", "File is already open in"].iter().any(|way| said.contains(way)) {
            return Failure::new(
                format!("Another program is reading {file}"),
                format!(
                    "{who}, so it can't be opened to change. Tick Read-only to read it too, or close it there."
                ),
            );
        }
        return Failure::new(
            format!("{file} is open in another program"),
            format!("{who} to change, so nothing else can open it. Close it there, then connect again."),
        );
    }
    if let Some((version, oldest)) = versions(said) {
        return if version < oldest {
            Failure::new(
                format!("{file} is from a DuckDB too old to read"),
                "It was made before version 0.9. Open it with that one, and export it for a newer.",
            )
        } else {
            Failure::new(
                format!("{file} needs a newer DuckDB"),
                "It was made by a later version than OttoSQL has (2.0.1). A newer OttoSQL may open it.",
            )
        };
    }
    // It has been read already ([`look_first`]).
    if change && (said.contains("Permission denied") || number == Some(DENIED)) {
        return Failure::new(
            format!("You may read {file}, but not change it"),
            "Tick Read-only to open it, or change its permissions.",
        );
    }
    Failure::plain(said.lines().next().unwrap_or(said).trim())
}

/// The file's version and the oldest DuckDB reads, from "Trying to read a database file with
/// storage version number 70, but we can only read storage versions between 64 and 69."
fn versions(said: &str) -> Option<(u64, u64)> {
    let mut numbers = said
        .split_once("Trying to read a database file")?
        .1
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|n| n.parse().ok());
    Some((numbers.next()?, numbers.next()?))
}

/// Who holds the file, from "Conflicting lock is held in /opt/homebrew/bin/duckdb (PID 4312)".
fn holder(said: &str) -> Option<(String, String)> {
    let at = said.find(" (PID ")?;
    let process: String = said[at + " (PID ".len()..].chars().take_while(char::is_ascii_digit).collect();
    let line = said[..at].lines().last()?;
    let program = line
        .rsplit_once(" is held in ")
        .or_else(|| line.rsplit_once(" is already open in "))
        .map_or(line, |(_, p)| p);
    let program = program.trim().rsplit(['/', '\\']).next()?;
    (!process.is_empty() && !program.is_empty()).then(|| (program.to_owned(), process))
}
