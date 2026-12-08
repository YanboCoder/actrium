use std::path::{Path, PathBuf};

use libsqlite3_sys as ffi;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension};
use zeroize::Zeroizing;

use super::{BUSY_TIMEOUT, GuestLocalStorageError};

pub(super) fn open(path: &Path, key: Vec<u8>) -> Result<Connection, GuestLocalStorageError> {
    let key = Zeroizing::new(key);
    if key.len() != 32 {
        return Err(GuestLocalStorageError::DatabaseUnlockFailed);
    }
    let flags =
        (OpenFlags::default() - OpenFlags::SQLITE_OPEN_URI) | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let connection = Connection::open_with_flags(database_path(path)?, flags)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    apply_key(&connection, &key)?;
    let version = connection
        .pragma_query_value(None, "cipher_version", |row| row.get::<_, String>(0))
        .optional()?;
    if version.is_none() {
        return Err(GuestLocalStorageError::EncryptionUnavailable);
    }
    connection
        .query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
        .map_err(unlock_error)?;
    connection.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(connection)
}

fn database_path(path: &Path) -> Result<PathBuf, GuestLocalStorageError> {
    let filename = path.file_name().ok_or_else(|| {
        GuestLocalStorageError::DatabaseFailure("missing Guest storage filename".into())
    })?;
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // Resolve directory aliases such as macOS /var before SQLite applies NOFOLLOW.
    let directory = directory.canonicalize().map_err(|error| {
        GuestLocalStorageError::DatabaseFailure(format!(
            "could not resolve the Guest storage directory: {error}"
        ))
    })?;
    Ok(directory.join(filename))
}

fn apply_key(connection: &Connection, key: &[u8]) -> Result<(), GuestLocalStorageError> {
    let hex = Zeroizing::new(hex::encode(key));
    // SQLCipher recognizes x'...' as raw bytes. Pass the key directly to its C API.
    let mut raw_key = Zeroizing::new([b'\''; 67]);
    raw_key[0] = b'x';
    raw_key[2..66].copy_from_slice(hex.as_bytes());
    // SAFETY: The connection and all 67 bytes of key data live through the call.
    let status = unsafe { ffi::sqlite3_key(connection.handle(), raw_key.as_ptr().cast(), 67) };
    if status == ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(GuestLocalStorageError::DatabaseUnlockFailed)
    }
}

fn unlock_error(error: rusqlite::Error) -> GuestLocalStorageError {
    match error.sqlite_error_code() {
        Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt) => {
            GuestLocalStorageError::DatabaseUnlockFailed
        }
        _ => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::open;

    const MARKER: &str = "plaintext guest value used to check database sidecars";

    fn assert_encrypted(path: &Path) {
        let bytes = fs::read(path).unwrap();
        assert!(bytes.len() > 4096, "the file must include a data page");
        assert!(
            !bytes
                .windows(MARKER.len())
                .any(|part| part == MARKER.as_bytes())
        );
    }

    #[test]
    fn journals_and_wal_encrypt_data_pages_and_temporary_storage_stays_in_memory() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("guest.sqlite");
        let connection = open(&path, vec![42; 32]).unwrap();
        let temporary_store: i32 = connection
            .pragma_query_value(None, "temp_store", |row| row.get(0))
            .unwrap();
        assert_eq!(temporary_store, 2);
        connection
            .execute_batch("CREATE TABLE records (value TEXT);")
            .unwrap();
        connection
            .execute("INSERT INTO records VALUES (?1)", [MARKER])
            .unwrap();
        connection
            .execute_batch("BEGIN IMMEDIATE; UPDATE records SET value = 'replacement';")
            .unwrap();
        assert_encrypted(&path.with_extension("sqlite-journal"));
        connection.execute_batch("ROLLBACK;").unwrap();
        let journal_mode: String = connection
            .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode, "wal");
        connection
            .execute("INSERT INTO records VALUES (?1)", [MARKER])
            .unwrap();
        assert_encrypted(&path.with_extension("sqlite-wal"));
    }
}
