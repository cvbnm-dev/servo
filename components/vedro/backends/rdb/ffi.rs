/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Safe wrappers around the RDB C API. This is the only module of this crate
//! with unsafe code.
//!
//! Each wrapper owns its RDB object and destroys it when dropped. Lifetimes
//! make sure that a transaction doesn't outlive its store, and a cursor
//! doesn't outlive its transaction.
//!
//! Some of this relies on behavior that RDB doesn't document. It was checked
//! in RDB's source, OpenHarmony's [relational_store], in the releases with
//! API 20 (`OpenHarmony-v6.0-Release`) and API 23 (`OpenHarmony-v6.1-Release`),
//! and at revision 5dc1cfce5603. Comments name the functions to look at.
//!
//! [relational_store]: https://github.com/openharmony/distributeddatamgr_relational_store

use std::ffi::{CString, c_char, c_int};
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};

use ohos_rdb_sys::cursor::OH_Cursor;
use ohos_rdb_sys::data_values::{
    OH_Values_Create, OH_Values_Destroy, OH_Values_PutInt, OH_Values_PutNull, OH_Values_PutText,
};
use ohos_rdb_sys::rdb_transaction::{
    OH_RDB_TransType, OH_Rdb_Transaction, OH_RdbTrans_Commit, OH_RdbTrans_CreateOptions,
    OH_RdbTrans_Destroy, OH_RdbTrans_DestroyOptions, OH_RdbTrans_Execute, OH_RdbTrans_QuerySql,
    OH_RdbTrans_Rollback, OH_RdbTransOption_SetType,
};
use ohos_rdb_sys::rdb_types::{OH_ColumnType, OH_Data_Values};
use ohos_rdb_sys::relational_store::{
    OH_Rdb_CloseStore, OH_Rdb_ConfigV2, OH_Rdb_CreateConfig, OH_Rdb_CreateOrOpen,
    OH_Rdb_CreateTransaction, OH_Rdb_DestroyConfig, OH_Rdb_ExecuteV2, OH_Rdb_SecurityLevel,
    OH_Rdb_SetArea, OH_Rdb_SetBundleName, OH_Rdb_SetDatabaseDir, OH_Rdb_SetModuleName,
    OH_Rdb_SetPersistent, OH_Rdb_SetSecurityLevel, OH_Rdb_SetStoreName, OH_Rdb_Store,
    Rdb_SecurityArea,
};
use ohos_rdb_sys::relational_store_error_code::OH_Rdb_ErrCode;
use vedro_sql::{Error, Result, Value, ValueRef};

use crate::SecurityArea;

// Column types from `OH_ColumnType` in OpenHarmony's `oh_cursor.h`, which the
// bindings don't define.
const TYPE_NULL: OH_ColumnType = OH_ColumnType(0);
const TYPE_INT64: OH_ColumnType = OH_ColumnType(1);
const TYPE_TEXT: OH_ColumnType = OH_ColumnType(3);

// RDB identifies an in-memory store by name; avoid aliasing two independent
// connections.
static NEXT_MEMORY_STORE_ID: AtomicU64 = AtomicU64::new(0);

fn check(code: c_int, operation: &str) -> Result<()> {
    if code == OH_Rdb_ErrCode::RDB_OK.0 {
        Ok(())
    } else {
        Err(Error::new(format!(
            "{operation} failed with RDB error {code}"
        )))
    }
}

fn c_string(value: &str) -> Result<CString> {
    CString::new(value).map_err(Error::new)
}

/// An open RDB store.
pub(crate) struct Store(NonNull<OH_Rdb_Store>);

// SAFETY: A handle only holds a reference to RDB's native store, which RDB
// shares between all handles to the same database in the process, whatever
// thread opened them: it caches stores by path, and their connection pool
// takes a lock to hand out connections. RDB keeps no thread-local state, so a
// handle can be used and closed on another thread than the one that opened it.
// See `RelationalStore`, `RdbStoreManager` and `ConnPool`.
unsafe impl Send for Store {}

impl Store {
    /// Opens the store `name` in the directory `dir`, creating it if needed.
    pub(crate) fn open(
        dir: &str,
        name: &str,
        bundle_name: &str,
        module_name: &str,
        area: SecurityArea,
    ) -> Result<Store> {
        Self::open_configured(Some(dir), name, bundle_name, module_name, area)
    }

    /// Creates an independent in-memory store (API 18+). No database file is
    /// created.
    pub(crate) fn open_in_memory(
        bundle_name: &str,
        module_name: &str,
        area: SecurityArea,
    ) -> Result<Store> {
        let id = NEXT_MEMORY_STORE_ID.fetch_add(1, Ordering::Relaxed);
        let name = format!("vedro-memory-{id}.db");
        Self::open_configured(None, &name, bundle_name, module_name, area)
    }

    fn open_configured(
        dir: Option<&str>,
        name: &str,
        bundle_name: &str,
        module_name: &str,
        area: SecurityArea,
    ) -> Result<Store> {
        let dir = dir.map(c_string).transpose()?;
        let name = c_string(name)?;
        let bundle_name = c_string(bundle_name)?;
        let module_name = c_string(module_name)?;
        // SAFETY: The config is only used before it is destroyed here, and the
        // strings outlive it.
        unsafe {
            let config = NonNull::new(OH_Rdb_CreateConfig())
                .ok_or_else(|| Error::new("Creating an RDB config failed"))?;
            let store = open_with_config(
                config.as_ptr(),
                dir.as_ref(),
                &name,
                &bundle_name,
                &module_name,
                area,
            );
            OH_Rdb_DestroyConfig(config.as_ptr());
            store
        }
    }

    /// Executes a single statement outside of a transaction. This doesn't ask
    /// for RDB's result either, see [`Transaction::execute`].
    pub(crate) fn execute(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<()> {
        let sql = c_string(sql)?;
        let values = Values::new(params)?;
        // SAFETY: The store and the values are valid, and the result can be
        // null.
        let code = unsafe {
            OH_Rdb_ExecuteV2(
                self.0.as_ptr(),
                sql.as_ptr(),
                values.as_ptr(),
                ptr::null_mut(),
            )
        };
        check(code, "Executing a statement")
    }

    /// Starts a deferred transaction. RDB runs it on a connection of its own.
    /// A foreign_keys PRAGMA set on the store isn't inherited by that
    /// connection.
    pub(crate) fn transaction(&self) -> Result<Transaction<'_>> {
        let mut transaction: *mut OH_Rdb_Transaction = ptr::null_mut();
        // SAFETY: The store is valid, and the options are destroyed after use.
        unsafe {
            let options = NonNull::new(OH_RdbTrans_CreateOptions())
                .ok_or_else(|| Error::new("Creating RDB transaction options failed"))?;
            let type_result = check(
                OH_RdbTransOption_SetType(options.as_ptr(), OH_RDB_TransType::RDB_TRANS_DEFERRED),
                "Setting the RDB transaction type",
            );
            if let Err(error) = type_result {
                OH_RdbTrans_DestroyOptions(options.as_ptr());
                return Err(error);
            }
            let code =
                OH_Rdb_CreateTransaction(self.0.as_ptr(), options.as_ptr(), &mut transaction);
            OH_RdbTrans_DestroyOptions(options.as_ptr());
            check(code, "Starting a transaction")?;
        }
        let transaction = NonNull::new(transaction)
            .ok_or_else(|| Error::new("Starting a transaction returned no transaction"))?;
        Ok(Transaction {
            transaction,
            _store: PhantomData,
        })
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: The store is valid, and nothing uses it after it is closed
        // here.
        unsafe {
            OH_Rdb_CloseStore(self.0.as_ptr());
        }
    }
}

/// # Safety
///
/// `config` must be a valid config.
unsafe fn open_with_config(
    config: *mut OH_Rdb_ConfigV2,
    dir: Option<&CString>,
    name: &CString,
    bundle_name: &CString,
    module_name: &CString,
    area: SecurityArea,
) -> Result<Store> {
    // SAFETY: The config is valid, and the strings outlive this call.
    unsafe {
        // Area is mandatory: without it CreateOrOpen reports
        // RDB_E_INVALID_ARGS.
        let area = match area {
            SecurityArea::El1 => Rdb_SecurityArea::RDB_SECURITY_AREA_EL1,
            SecurityArea::El2 => Rdb_SecurityArea::RDB_SECURITY_AREA_EL2,
            SecurityArea::El3 => Rdb_SecurityArea::RDB_SECURITY_AREA_EL3,
            SecurityArea::El4 => Rdb_SecurityArea::RDB_SECURITY_AREA_EL4,
            SecurityArea::El5 => Rdb_SecurityArea::RDB_SECURITY_AREA_EL5,
        };
        check(
            OH_Rdb_SetArea(config, area.0 as c_int),
            "Setting the RDB security area",
        )?;
        check(
            OH_Rdb_SetBundleName(config, bundle_name.as_ptr()),
            "Setting the RDB bundle name",
        )?;
        check(
            OH_Rdb_SetModuleName(config, module_name.as_ptr()),
            "Setting the RDB module name",
        )?;
        if let Some(dir) = dir {
            check(
                OH_Rdb_SetDatabaseDir(config, dir.as_ptr()),
                "Setting the RDB database directory",
            )?;
        } else {
            // API 18+: RDB creates a memory-backed store instead of a database
            // file. Do not supply a filesystem directory for a store that has
            // none.
            check(
                OH_Rdb_SetPersistent(config, false),
                "Setting RDB in-memory mode",
            )?;
        }
        check(
            OH_Rdb_SetStoreName(config, name.as_ptr()),
            "Setting the RDB store name",
        )?;
        check(
            OH_Rdb_SetSecurityLevel(config, OH_Rdb_SecurityLevel::S1.0 as c_int),
            "Setting the RDB security level",
        )?;
        let mut code = 0;
        let store = OH_Rdb_CreateOrOpen(config, &mut code);
        NonNull::new(store)
            .map(Store)
            .ok_or_else(|| Error::new(format!("Opening an RDB store failed with RDB error {code}")))
    }
}

/// A transaction on a [`Store`]. It is rolled back when dropped, unless it was
/// committed.
pub(crate) struct Transaction<'a> {
    transaction: NonNull<OH_Rdb_Transaction>,
    _store: PhantomData<&'a Store>,
}

impl Transaction<'_> {
    /// Executes a statement. An error means that the statement itself failed.
    ///
    /// RDB can also return a result, like the last inserted row id, but this
    /// doesn't ask for it. RDB allocates it after the statement ran, and if
    /// that fails, it reports the same error as for wrong SQL, even though the
    /// statement could have changed rows. See `OH_RdbTrans_Execute`.
    pub(crate) fn execute(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<()> {
        let sql = c_string(sql)?;
        let values = Values::new(params)?;
        // SAFETY: The transaction and the values are valid, and the result can
        // be null.
        let code = unsafe {
            OH_RdbTrans_Execute(
                self.transaction.as_ptr(),
                sql.as_ptr(),
                values.as_ptr(),
                ptr::null_mut(),
            )
        };
        check(code, "Executing a statement")
    }

    /// Runs a query and returns a cursor over its rows. RDB rejects writing
    /// statements here, including statements with RETURNING, and its execute
    /// API cannot return rows.
    pub(crate) fn query(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<Cursor<'_>> {
        let sql = c_string(sql)?;
        let values = Values::new(params)?;
        // The API 23 QuerySqlWithoutRowCount returns RDB_E_ERROR (14800000) at
        // EOF on the HarmonyOS device we tested, making EOF indistinguishable
        // from a genuine error. QuerySql returns
        // RDB_E_STEP_RESULT_IS_AFTER_LAST instead. It calculates row counts,
        // which may be more expensive; don't hide a generic RDB error as EOF.
        // SAFETY: The transaction and the values are valid, and the cursor
        // doesn't use the values or the SQL, as RDB copies them.
        let cursor = unsafe {
            OH_RdbTrans_QuerySql(self.transaction.as_ptr(), sql.as_ptr(), values.as_ptr())
        };
        let cursor = NonNull::new(cursor).ok_or_else(|| Error::new("Querying failed"))?;
        Ok(Cursor {
            cursor,
            _transaction: PhantomData,
        })
    }

    pub(crate) fn commit(self) -> Result<()> {
        // `Drop` would roll back, so it must not run.
        let this = ManuallyDrop::new(self);
        // SAFETY: The transaction is valid, and nothing uses it after it is
        // destroyed here.
        unsafe {
            let code = OH_RdbTrans_Commit(this.transaction.as_ptr());
            if code != OH_Rdb_ErrCode::RDB_OK.0 {
                // A failed commit can leave the transaction open, for example
                // when the database is busy. Don't rely on destroy to end it.
                OH_RdbTrans_Rollback(this.transaction.as_ptr());
            }
            OH_RdbTrans_Destroy(this.transaction.as_ptr());
            check(code, "Committing a transaction")
        }
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        // SAFETY: The transaction is valid, and nothing uses it after it is
        // destroyed here.
        unsafe {
            OH_RdbTrans_Rollback(self.transaction.as_ptr());
            OH_RdbTrans_Destroy(self.transaction.as_ptr());
        }
    }
}

/// Statement parameters in RDB's format.
///
/// RDB copies a text when it is put into the values, see `OH_Value_PutText`.
/// It copies the values and the SQL before a call that executes or queries
/// returns, also if the cursor reads the rows later, see `OH_Rdb_ExecuteV2`,
/// `OH_RdbTrans_Execute` and `OH_RdbTrans_QuerySql`. So none of them has to
/// outlive the call that they are passed to.
struct Values(Option<NonNull<OH_Data_Values>>);

impl Values {
    fn new(params: &[ValueRef<'_>]) -> Result<Self> {
        if params.is_empty() {
            return Ok(Values(None));
        }
        // SAFETY: Creating values has no preconditions. They are destroyed
        // when `result` is dropped.
        let values = NonNull::new(unsafe { OH_Values_Create() })
            .ok_or_else(|| Error::new("Creating RDB values failed"))?;
        let result = Values(Some(values));
        for param in params {
            let code = match *param {
                // SAFETY: The values are valid.
                ValueRef::Null => unsafe { OH_Values_PutNull(values.as_ptr()) },
                // SAFETY: The values are valid.
                ValueRef::Integer(value) => unsafe { OH_Values_PutInt(values.as_ptr(), value) },
                ValueRef::Text(value) => {
                    let text = c_string(value)?;
                    // SAFETY: The values and the text are valid, and RDB copies
                    // the text.
                    unsafe { OH_Values_PutText(values.as_ptr(), text.as_ptr()) }
                },
            };
            check(code, "Binding a parameter")?;
        }
        Ok(result)
    }

    fn as_ptr(&self) -> *const OH_Data_Values {
        self.0.map_or(ptr::null(), |values| values.as_ptr())
    }
}

impl Drop for Values {
    fn drop(&mut self) {
        if let Some(values) = self.0 {
            // SAFETY: The values are valid, and nothing uses them after they
            // are destroyed here.
            unsafe {
                OH_Values_Destroy(values.as_ptr());
            }
        }
    }
}

/// The rows returned by a query.
pub(crate) struct Cursor<'a> {
    cursor: NonNull<OH_Cursor>,
    _transaction: PhantomData<&'a Transaction<'a>>,
}

fn function<T>(function: Option<T>, name: &str) -> Result<T> {
    function.ok_or_else(|| Error::new(format!("The RDB cursor has no {name} function")))
}

impl Cursor<'_> {
    /// Returns the number of columns in the result.
    pub(crate) fn column_count(&self) -> Result<usize> {
        // SAFETY: The cursor is valid.
        let get_column_count = function(
            unsafe { self.cursor.as_ref() }.getColumnCount,
            "getColumnCount",
        )?;
        let mut count = 0;
        // SAFETY: The cursor is valid, and count points to writable memory.
        let code = unsafe { get_column_count(self.cursor.as_ptr(), &mut count) };
        check(code, "Reading the number of columns")?;
        usize::try_from(count).map_err(Error::new)
    }

    /// Moves to the next row, and returns whether there was one.
    pub(crate) fn next_row(&mut self) -> Result<bool> {
        // SAFETY: The cursor is valid.
        let go_to_next_row = function(unsafe { self.cursor.as_ref() }.goToNextRow, "goToNextRow")?;
        // SAFETY: The cursor is valid.
        let code = unsafe { go_to_next_row(self.cursor.as_ptr()) };
        if code == OH_Rdb_ErrCode::RDB_E_STEP_RESULT_IS_AFTER_LAST.0 ||
            code == OH_Rdb_ErrCode::RDB_E_NO_ROW_IN_QUERY.0
        {
            return Ok(false);
        }
        check(code, "Moving to the next row")?;
        Ok(true)
    }

    /// Reads a column of the current row. Must only be called after `next_row`
    /// returned true.
    pub(crate) fn value(&self, index: usize) -> Result<Value> {
        let index = i32::try_from(index).map_err(Error::new)?;
        // SAFETY: The cursor is valid.
        let functions = unsafe { self.cursor.as_ref() };
        let cursor = self.cursor.as_ptr();

        let get_column_type = function(functions.getColumnType, "getColumnType")?;
        let mut column_type = TYPE_NULL;
        // SAFETY: The cursor is valid. RDB reports an error if it isn't on a
        // row.
        let code = unsafe { get_column_type(cursor, index, &mut column_type) };
        check(code, "Reading a column type")?;

        match column_type {
            TYPE_NULL => Ok(Value::Null),
            TYPE_INT64 => {
                let get_int64 = function(functions.getInt64, "getInt64")?;
                let mut value = 0;
                // SAFETY: The cursor is valid.
                let code = unsafe { get_int64(cursor, index, &mut value) };
                check(code, "Reading an integer")?;
                Ok(Value::Integer(value))
            },
            TYPE_TEXT => {
                let get_size = function(functions.getSize, "getSize")?;
                let get_text = function(functions.getText, "getText")?;
                let mut size = 0;
                // SAFETY: The cursor is valid.
                let code = unsafe { get_size(cursor, index, &mut size) };
                check(code, "Reading a text size")?;
                // The size counts the NUL that ends the text, see
                // `SqliteStatement::GetSize`. Validate it before allocating,
                // because it comes from the platform database.
                let length = c_int::try_from(size).map_err(Error::new)?;
                let mut buffer = Vec::new();
                buffer.try_reserve_exact(size).map_err(Error::new)?;
                buffer.resize(size, 0);
                // SAFETY: The cursor is valid, and RDB writes at most `length`
                // bytes into the buffer.
                let code =
                    unsafe { get_text(cursor, index, buffer.as_mut_ptr() as *mut c_char, length) };
                check(code, "Reading text")?;
                // RDB only copies the text up to its first NUL, see
                // `RelationalCursor::GetText`. This fails unless that is the
                // one at the end, so text with a NUL isn't cut short.
                let text = CString::from_vec_with_nul(buffer).map_err(Error::new)?;
                Ok(Value::Text(text.into_string().map_err(Error::new)?))
            },
            other => Err(Error::new(format!(
                "Unsupported RDB column type {}",
                other.0
            ))),
        }
    }
}

impl Drop for Cursor<'_> {
    fn drop(&mut self) {
        // SAFETY: The cursor is valid, and nothing uses it after it is
        // destroyed here.
        unsafe {
            if let Some(destroy) = self.cursor.as_ref().destroy {
                destroy(self.cursor.as_ptr());
            }
        }
    }
}
