//! How many statements DuckDB finds in SQL. Given several to prepare, its library runs all
//! but the last there and then, so there must never be more than one; and only its own count
//! is sure to be what it'll do. The app's reading of SQL agrees with it on all but a few
//! texts nobody would write, where a space from a web page beside a `$$` hides a `;`.

use std::ffi::{CString, c_char};
use std::sync::{Mutex, PoisonError};

use duckdb::ffi;

/// An engine with nothing in it, only to read SQL with. None could be made of a person's
/// file: the library keeps its connections' own handles to itself.
struct Reader {
    database: ffi::duckdb_database,
    connection: ffi::duckdb_connection,
}

// SAFETY: DuckDB lets any thread use a connection, one at a time, which the lock on
// `READER` sees to.
unsafe impl Send for Reader {}

static READER: Mutex<Option<Reader>> = Mutex::new(None);

impl Reader {
    fn new() -> Option<Self> {
        let (mut config, mut database, mut connection) =
            (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        let null = std::ptr::null_mut();
        // SAFETY: each call fills in the pointer the next is given, and the names are C
        // strings that outlive them. What's been made is let go of on the way out.
        unsafe {
            ffi::duckdb_create_config(&mut config);
            // It does nothing in the background.
            ffi::duckdb_set_config(config, c"threads".as_ptr(), c"1".as_ptr());
            let opened = ffi::duckdb_open_ext(c":memory:".as_ptr(), &mut database, config, null);
            ffi::duckdb_destroy_config(&mut config);
            if opened != ffi::DuckDBSuccess {
                return None;
            }
            if ffi::duckdb_connect(database, &mut connection) != ffi::DuckDBSuccess {
                ffi::duckdb_close(&mut database);
                return None;
            }
        }
        Some(Self { database, connection })
    }

    fn count(&self, sql: &CString) -> u64 {
        let mut found = std::ptr::null_mut();
        // SAFETY: the connection is open, `sql` outlives the call, and what's found is let go
        // of here, as it has to be even when there's none.
        unsafe {
            let sql: *const c_char = sql.as_ptr();
            let count = ffi::duckdb_extract_statements(self.connection, sql, &mut found);
            ffi::duckdb_destroy_extracted(&mut found);
            count
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // SAFETY: made in `new`, and nothing uses them after.
        unsafe {
            ffi::duckdb_disconnect(&mut self.connection);
            ffi::duckdb_close(&mut self.database);
        }
    }
}

/// How many statements DuckDB finds in `sql`: none when it can't make it out, which it says
/// when it's run. `None` when it couldn't be asked, and then nothing should run.
pub(super) fn statements(sql: &str) -> Option<u64> {
    // One with a zero byte in it can't be handed over, here or to run it.
    let Ok(sql) = CString::new(sql) else { return Some(0) };
    let mut reader = READER.lock().unwrap_or_else(PoisonError::into_inner);
    if reader.is_none() {
        *reader = Reader::new();
    }
    reader.as_ref().map(|r| r.count(&sql))
}
