//! Small UTF-8 SQLite adapter using the system SQLite library.

use std::{
    ffi::{CStr, CString, c_char, c_int, c_uchar, c_void},
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr::{self, NonNull},
};

use anyhow::{Context, Result, bail, ensure};

#[repr(C)]
struct Sqlite {
    _opaque: [u8; 0],
}
#[repr(C)]
struct RawStatement {
    _opaque: [u8; 0],
}

#[link(name = "sqlite3")]
unsafe extern "C" {
    fn sqlite3_open_v2(
        name: *const c_char,
        db: *mut *mut Sqlite,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close_v2(db: *mut Sqlite) -> c_int;
    fn sqlite3_errmsg(db: *mut Sqlite) -> *const c_char;
    fn sqlite3_busy_timeout(db: *mut Sqlite, milliseconds: c_int) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut Sqlite,
        sql: *const c_char,
        bytes: c_int,
        statement: *mut *mut RawStatement,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_finalize(statement: *mut RawStatement) -> c_int;
    fn sqlite3_bind_parameter_count(statement: *mut RawStatement) -> c_int;
    fn sqlite3_bind_text(
        statement: *mut RawStatement,
        index: c_int,
        text: *const c_char,
        bytes: c_int,
        release: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> c_int;
    fn sqlite3_step(statement: *mut RawStatement) -> c_int;
    fn sqlite3_column_count(statement: *mut RawStatement) -> c_int;
    fn sqlite3_column_text(statement: *mut RawStatement, column: c_int) -> *const c_uchar;
    fn sqlite3_column_bytes(statement: *mut RawStatement, column: c_int) -> c_int;
    fn sqlite3_changes(db: *mut Sqlite) -> c_int;
}

pub struct Db(NonNull<Sqlite>);

// Connections are opened with FULLMUTEX. All statements stay within one call and
// callers serialize access to transactions with a Mutex.
unsafe impl Send for Db {}

struct Statement(NonNull<RawStatement>);

impl Drop for Statement {
    fn drop(&mut self) {
        // This is the unique owner of the prepared statement.
        unsafe {
            sqlite3_finalize(self.0.as_ptr());
        }
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        // The connection outlives every statement.
        unsafe {
            sqlite3_close_v2(self.0.as_ptr());
        }
    }
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        let mut handle = ptr::null_mut();
        // READWRITE | CREATE | FULLMUTEX.
        let status =
            unsafe { sqlite3_open_v2(path.as_ptr(), &mut handle, 0x0001_0006, ptr::null()) };
        let db = Self(NonNull::new(handle).context("could not allocate SQLite connection")?);
        db.check(status)?;
        db.check(unsafe { sqlite3_busy_timeout(db.0.as_ptr(), 5_000) })?;
        db.query("PRAGMA journal_mode = WAL", &[])?;
        Ok(db)
    }

    fn check(&self, code: c_int) -> Result<()> {
        if code != 0 {
            // SQLite owns the NUL-terminated error string until its next call.
            let error =
                unsafe { CStr::from_ptr(sqlite3_errmsg(self.0.as_ptr())) }.to_string_lossy();
            bail!("SQLite error {code}: {error}");
        }
        Ok(())
    }

    /// Run one parameterized statement. Bound text remains borrowed until finalization.
    pub fn query(&self, sql: &str, values: &[&str]) -> Result<Vec<Vec<String>>> {
        let sql = CString::new(sql)?;
        let mut handle = ptr::null_mut();
        self.check(unsafe {
            sqlite3_prepare_v2(
                self.0.as_ptr(),
                sql.as_ptr(),
                -1,
                &mut handle,
                ptr::null_mut(),
            )
        })?;
        let statement = Statement(NonNull::new(handle).context("empty SQLite statement")?);
        let stmt = statement.0.as_ptr();
        ensure!(
            unsafe { sqlite3_bind_parameter_count(stmt) } as usize == values.len(),
            "wrong SQLite parameter count"
        );
        for (index, value) in values.iter().enumerate() {
            self.check(unsafe {
                sqlite3_bind_text(
                    stmt,
                    (index + 1) as c_int,
                    value.as_ptr().cast(),
                    value.len().try_into()?,
                    None,
                )
            })?;
        }
        let mut rows = Vec::new();
        loop {
            match unsafe { sqlite3_step(stmt) } {
                100 => {
                    let mut row = Vec::new();
                    for i in 0..unsafe { sqlite3_column_count(stmt) } {
                        let data = unsafe { sqlite3_column_text(stmt, i) };
                        let size = unsafe { sqlite3_column_bytes(stmt, i) };
                        // SQLite owns column memory until the next step. Copy before advancing.
                        let text = if data.is_null() || size == 0 {
                            ""
                        } else {
                            std::str::from_utf8(unsafe {
                                std::slice::from_raw_parts(data, size as usize)
                            })?
                        };
                        row.push(text.to_owned());
                    }
                    rows.push(row);
                }
                101 => return Ok(rows),
                error => {
                    self.check(error)?;
                    unreachable!();
                }
            }
        }
    }

    pub fn run(&self, sql: &str, values: &[&str]) -> Result<usize> {
        self.query(sql, values)?;
        Ok(unsafe { sqlite3_changes(self.0.as_ptr()) } as usize)
    }

    /// Commit all changes together, including error cases during commit.
    pub fn transaction<T>(&self, work: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        self.run("BEGIN IMMEDIATE", &[])?;
        let result = work(self).and_then(|value| {
            self.run("COMMIT", &[])?;
            Ok(value)
        });
        if result.is_err() {
            let _ = self.run("ROLLBACK", &[]);
        }
        result
    }
}
