/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! An implementation of [`vedro_sql`] on top of OpenHarmony's relational
//! database (RDB), which uses the platform's own SQLite. It is only available
//! when building for OpenHarmony.
//!
//! RDB doesn't pass everything through to SQLite, and isn't used yet. It fails
//! these vedro-sql conformance checks:
//!
//! - `insert_returning` and `upsert_returning`: `RETURNING` doesn't work in
//!   transactions. RDB's transaction query API rejects writing statements, and
//!   its execute API doesn't return rows.
//! - `foreign_key_cascade`: transactions use their own connections, which
//!   don't inherit `PRAGMA foreign_keys` from the store. The setting must be
//!   enabled before a SQLite transaction starts, so RDB would need to pass it
//!   on, or let callers configure the transaction's connection. Until then,
//!   foreign keys and cascades aren't enforced. That includes statements
//!   outside of a transaction, as those that change rows run in one too.
//!
//! Other differences, which the checks allow or don't cover:
//!
//! - RDB has no prepare-only API, so invalid SQL is reported when the first
//!   row is read, not when vedro-sql's `prepare()` is called.
//! - Only the first statement of the SQL passed to execute runs, the rest is
//!   ignored silently.
//! - Execute only accepts statements starting with `CREATE`, `ALTER`, `DROP`,
//!   `INSERT`, `UPDATE`, `DELETE`, `REPLACE` or `PRAGMA`, so `WITH` and
//!   leading comments are rejected.
//! - A database can have four open transactions at the same time, counting all
//!   of its connections in the process. Starting another one fails.
//!
//! RDB's execute doesn't return the number of changed rows for every statement,
//! and fails if it can't allocate the result, even though the statement ran.
//! So this implementation doesn't ask for the result, and gets the number from
//! SQLite with another query. That can fail too, after the statement changed
//! rows. The caller sees a failed statement then, so its changes must not be
//! committed: a statement outside of a transaction runs in one of its own,
//! which is rolled back, and a transaction of the caller fails to commit.
//!
//! Queries use RDB's counted query API, as the uncounted one, added in API 23,
//! reported a generic error instead of a distinguishable end-of-results code
//! on the tested HarmonyOS device. Statements cannot currently be cached at
//! the RDB layer, and each result row is buffered to satisfy vedro-sql's
//! borrowed-value API. Text values containing NULs aren't supported.
//!
//! This needs API 20 or newer, where the size of a text counts the NUL at its
//! end. On API 18, it doesn't, and reading text fails.
//!
//! RDB [documents](https://developer.huawei.com/consumer/en/doc/harmonyos-references/arkts-apis-data-relationalstore-i)
//! that two stores in one process must not have the same name, or sync and key
//! backup may not work. The conformance checks show that plain SQL works, and
//! none of those features are used, but the provider should still give each
//! store a unique name before this is used for real storage.
//!
//! The backend is experimental.

#![cfg(target_env = "ohos")]
// Unsafe code is only allowed in `ffi`, which wraps the RDB C API.
#![deny(unsafe_code)]

#[allow(unsafe_code)]
mod ffi;

use std::cell::Cell;
use std::path::Path;

use vedro_sql::backend::{self, Transaction as _};
use vedro_sql::{Connection, Error, Provider, Result, Value, ValueRef};

/// Directory encryption area for RDB database files. It must match the
/// application's sandbox.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SecurityArea {
    El1,
    El2,
    El3,
    El4,
    El5,
}

/// Opens databases with OpenHarmony's RDB.
///
/// The application identity and directory security area come from the
/// embedder, this crate does not assume Servo's bundle name or the location
/// of its application data.
pub struct RdbProvider {
    bundle_name: String,
    module_name: String,
    area: SecurityArea,
}

impl RdbProvider {
    pub fn new(
        bundle_name: impl Into<String>,
        module_name: impl Into<String>,
        area: SecurityArea,
    ) -> Self {
        Self {
            bundle_name: bundle_name.into(),
            module_name: module_name.into(),
            area,
        }
    }
}

impl Provider for RdbProvider {
    /// Opens the database `path`, which must be absolute. RDB doesn't create
    /// the file at `path` itself, but in an `rdb` directory in the same
    /// directory: `dir/test.db` is stored as `dir/rdb/test.db`. Removing `dir`
    /// still removes all of the database's files.
    fn open(&self, path: &Path) -> Result<Connection> {
        // RDB needs a directory, and a relative one would depend on the
        // process's working directory.
        if !path.is_absolute() {
            return Err(Error::new("RDB needs an absolute database path"));
        }
        let dir = path
            .parent()
            .and_then(Path::to_str)
            .ok_or_else(|| Error::new("Invalid database directory"))?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| Error::new("Invalid database name"))?;
        let store = ffi::Store::open(dir, name, &self.bundle_name, &self.module_name, self.area)?;
        Ok(Connection::new(Box::new(RdbConnection(store))))
    }

    fn open_in_memory(&self) -> Result<Connection> {
        let store = ffi::Store::open_in_memory(&self.bundle_name, &self.module_name, self.area)?;
        Ok(Connection::new(Box::new(RdbConnection(store))))
    }
}

struct RdbConnection(ffi::Store);

impl RdbConnection {
    fn begin(&self) -> Result<Box<RdbTransaction<'_>>> {
        Ok(Box::new(RdbTransaction {
            transaction: self.0.transaction()?,
            uncounted: Cell::new(false),
        }))
    }
}

impl backend::Connection for RdbConnection {
    fn execute(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<usize> {
        if !modifies_rows(sql) {
            self.0.execute(sql, params)?;
            return Ok(0);
        }
        // Counting the changed rows can fail after the statement succeeded.
        // Dropping the transaction rolls the statement back then, so that a
        // caller can run it again.
        let transaction = self.begin()?;
        let changes = transaction.execute(sql, params)?;
        transaction.commit()?;
        Ok(changes)
    }

    fn transaction(&mut self) -> Result<Box<dyn backend::Transaction + '_>> {
        Ok(self.begin()?)
    }
}

struct RdbTransaction<'a> {
    transaction: ffi::Transaction<'a>,
    /// Whether a statement changed the database, but counting its changes
    /// failed, so the caller was told that it failed.
    uncounted: Cell<bool>,
}

impl backend::Transaction for RdbTransaction<'_> {
    fn execute(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<usize> {
        self.transaction.execute(sql, params)?;
        if !modifies_rows(sql) {
            return Ok(0);
        }
        let changes = changed_rows(&self.transaction);
        if changes.is_err() {
            self.uncounted.set(true);
        }
        changes
    }

    fn prepare(&self, sql: &str) -> Result<Box<dyn backend::Statement + '_>> {
        // RDB doesn't provide a prepare-only operation, and running the SQL
        // here only to validate it would be wasteful. Invalid SQL is reported
        // when the first row is read instead.
        Ok(Box::new(RdbStatement {
            transaction: &self.transaction,
            sql: sql.to_owned(),
        }))
    }

    fn commit(self: Box<Self>) -> Result<()> {
        if self.uncounted.get() {
            // Dropping the transaction rolls it back.
            return Err(Error::new(
                "A statement failed after changing the database, so it was rolled back",
            ));
        }
        self.transaction.commit()
    }
}

/// A statement bound to its transaction. RDB prepares the SQL when the first
/// row is read.
struct RdbStatement<'a, 'b> {
    transaction: &'a ffi::Transaction<'b>,
    sql: String,
}

impl backend::Statement for RdbStatement<'_, '_> {
    fn query(&mut self, params: &[ValueRef<'_>]) -> Result<Box<dyn backend::Rows + '_>> {
        let cursor = self.transaction.query(&self.sql, params)?;
        Ok(Box::new(RdbRows {
            cursor,
            column_count: None,
            values: Vec::new(),
        }))
    }
}

/// RDB returns owned values, keep the current row alive so `get` can borrow
/// its text.
struct RdbRows<'a> {
    cursor: ffi::Cursor<'a>,
    // Read once, on the first row.
    column_count: Option<usize>,
    values: Vec<Value>,
}

impl backend::Rows for RdbRows<'_> {
    fn advance(&mut self) -> Result<bool> {
        if !self.cursor.next_row()? {
            self.values.clear();
            return Ok(false);
        }

        // The SQL layer returns borrowed text, so retain every column until
        // the next advance.
        let count = match self.column_count {
            Some(count) => count,
            None => *self.column_count.insert(self.cursor.column_count()?),
        };
        self.values.clear();
        self.values.try_reserve_exact(count).map_err(Error::new)?;
        for index in 0..count {
            self.values.push(self.cursor.value(index)?);
        }
        Ok(true)
    }

    fn get(&self, index: usize) -> Result<ValueRef<'_>> {
        self.values
            .get(index)
            .map(Value::as_ref)
            .ok_or_else(|| Error::new(format!("RDB column {index} is out of range")))
    }
}

/// Whether a statement inserts, updates, deletes or replaces rows. RDB decides
/// what a statement is from its first three letters too, and rejects ones that
/// start with `WITH` or a comment.
fn modifies_rows(sql: &str) -> bool {
    let start = sql.trim_start_matches(|c: char| c.is_ascii_whitespace() || c.is_ascii_control());
    let prefix = start.as_bytes().get(..3).unwrap_or_default();
    [b"INS", b"UPD", b"DEL", b"REP"]
        .iter()
        .any(|kind| prefix.eq_ignore_ascii_case(*kind))
}

/// Returns the number of rows that the last statement in `transaction`
/// changed. The transaction has a connection of its own, so no other statement
/// can run in between.
fn changed_rows(transaction: &ffi::Transaction<'_>) -> Result<usize> {
    let mut cursor = transaction.query("SELECT changes()", &[])?;
    if !cursor.next_row()? {
        return Err(Error::new("SELECT changes() returned no rows"));
    }
    match cursor.value(0)? {
        Value::Integer(changes) => usize::try_from(changes).map_err(Error::new),
        other => Err(Error::new(format!("SELECT changes() returned {other:?}"))),
    }
}

// TODO: Run the vedro-sql conformance checks here, like vedro-sqlite does, but
// expect the known failures listed in the crate documentation. RDB only works
// inside an application on a device, so the checks can only run there, with
// servoshell's `--check-storage-sql-conformance` flag, once Servo uses
// `RdbProvider` on OpenHarmony. Until then, that needs a temporary change that
// makes it do so.
