//! Database connection and operation management
//!
//! Provides a sqlx-based database connection pool and basic operations

use anyhow::Result;
use sqlx::Connection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqlitePool, SqlitePoolOptions};
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

const LORAN_SCHEMA_VERSION: i64 = 22;
const LORAN_SCHEMA_VERSION_WITH_REALM_CLIENT_KEYS: i64 = 10;

/// Database manager
#[derive(Clone)]
pub struct Database {
    pool: SqlitePool,
}

impl Database {
    /// Create a new database instance
    ///
    /// # Arguments
    /// * `path` - Directory path for database file storage; must already exist
    ///   The main database file will be stored as `{path}/loran.db`
    pub async fn new<P: AsRef<Path>>(path: P) -> Result<Self> {
        let db_file = path.as_ref().join("loran.db");

        // Create connection options and enable WAL mode
        let options = SqliteConnectOptions::from_str(&format!("sqlite:{}", db_file.display()))?
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));

        // Create connection pool
        let pool = SqlitePoolOptions::new()
            .max_connections(10)
            .connect_with(options)
            .await?;

        let db = Self { pool };

        db.initialize_schema().await?;

        Ok(db)
    }

    /// Validate existing data without creating a database or applying schema changes.
    pub async fn check_existing_schema(path: &Path) -> Result<()> {
        let db_file = path.join("loran.db");
        if !db_file.try_exists()? {
            return Ok(());
        }
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&db_file)
                .read_only(true)
                .busy_timeout(Duration::from_secs(5)),
        )
        .await?;
        let mut tx = connection.begin().await?;
        Self::verify_schema(&mut tx).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn verify_schema(connection: &mut SqliteConnection) -> Result<i64> {
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut *connection)
            .await?;
        if matches!(
            version,
            LORAN_SCHEMA_VERSION_WITH_REALM_CLIENT_KEYS
                | 11
                | 12
                | 13
                | 14
                | 15
                | 16
                | 17
                | 18
                | 19
                | 20
                | 21
                | LORAN_SCHEMA_VERSION
        ) {
            // Legacy databases can still report a supported schema version.
            let legacy_layout: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name IN
                         ('actoracl', 'issued_actor_identity', 'actor_instance_acl', 'revoked_actor')
                     UNION ALL SELECT 1 FROM pragma_table_info('realm_package_digest')
                         WHERE name = 'actor_type'
                     UNION ALL SELECT 1 FROM pragma_table_info('publisher_release')
                         WHERE name = 'actor_type'
                     UNION ALL SELECT 1 FROM pragma_table_info('publisher_signing_request')
                         WHERE name = 'actor_type'
                     UNION ALL SELECT 1 FROM pragma_table_info('issuer_renewal_token')
                         WHERE name = 'actor_id'
                     UNION ALL SELECT 1 FROM pragma_table_info('issuer_control_attempt')
                         WHERE name = 'actor_id'
                 )",
            )
            .fetch_one(&mut *connection)
            .await?;
            anyhow::ensure!(
                !legacy_layout,
                "legacy Actor database layout detected; stop Loran, set aside the old database, and initialize fresh service data before updating"
            );
            return Ok(version);
        }

        if version == 0 {
            let application_table_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)
                 FROM sqlite_master
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )
            .fetch_one(&mut *connection)
            .await?;
            if application_table_count == 0 {
                return Ok(version);
            }
        }

        anyhow::bail!(
            "unsupported Loran database schema version {version}; expected \
             {LORAN_SCHEMA_VERSION}. Stop Loran and rebuild the database"
        );
    }

    /// Initialize the database schema.
    ///
    /// Check the version, create tables, migrate data and set `user_version` under the
    /// same write lock. An interrupted migration rolls back and can be retried on restart.
    async fn initialize_schema(&self) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let version = Self::verify_schema(&mut tx).await?;

        // Create the Realm table, keyed by Realm name `<realm_id>@<domain>`.
        // Callers validate the name before writing; the CHECK is a backstop.
        //
        // A retired row is the Actr Facility Provider tombstone: it is never deleted,
        // so the primary key keeps the name from being reused. `enabled` is the
        // operator's local suspend switch and is independent of `status`.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm (
                name TEXT PRIMARY KEY CHECK(name LIKE '%_@_%'),
                status TEXT NOT NULL DEFAULT 'active'
                    CHECK(status IN ('pending', 'active', 'retired')),
                enabled INTEGER NOT NULL DEFAULT 1,
                display_name TEXT,
                expires_at INTEGER,
                pending_expires_at INTEGER,
                requester TEXT NOT NULL DEFAULT '',
                created_at INTEGER NOT NULL,
                updated_at INTEGER
            )",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS application_template (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                selection TEXT NOT NULL
            )",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS publisher_release (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                actr_type TEXT NOT NULL,
                publisher TEXT NOT NULL,
                runtime TEXT NOT NULL,
                candidate_sha256 TEXT NOT NULL UNIQUE,
                candidate_size INTEGER NOT NULL,
                status TEXT NOT NULL CHECK (status IN ('pending_review', 'approved', 'published', 'withdrawn')),
                published_sha256 TEXT UNIQUE,
                published_size INTEGER,
                signing_key_id TEXT
            )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE UNIQUE INDEX IF NOT EXISTS publisher_release_version
             ON publisher_release(actr_type) WHERE published_sha256 IS NOT NULL",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS publisher_signing_request (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                actr_type TEXT NOT NULL,
                publisher TEXT NOT NULL,
                runtime TEXT NOT NULL,
                manifest_sha256 TEXT NOT NULL UNIQUE,
                manifest BLOB NOT NULL,
                signing_key_id TEXT NOT NULL,
                approved INTEGER NOT NULL DEFAULT 0 CHECK (approved IN (0, 1)),
                signature BLOB CHECK (signature IS NULL OR (approved = 1 AND length(signature) = 64))
            )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE UNIQUE INDEX IF NOT EXISTS publisher_signed_version
             ON publisher_signing_request(actr_type) WHERE signature IS NOT NULL",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS publisher_signing_artifact (
                request_id INTEGER PRIMARY KEY REFERENCES publisher_signing_request(id) ON DELETE CASCADE,
                staged_sha256 TEXT,
                package_sha256 TEXT,
                package_size INTEGER,
                CHECK (
                    (staged_sha256 IS NOT NULL AND package_sha256 IS NULL AND package_size IS NULL)
                    OR (staged_sha256 IS NULL AND package_sha256 IS NOT NULL AND package_size IS NOT NULL AND package_size > 0)
                )
            )",
        )
        .execute(&mut *tx)
        .await?;

        // Rows from earlier schemas have no override and remain invite-only.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm_admission (
                realm TEXT PRIMARY KEY REFERENCES realm(name) ON DELETE CASCADE,
                policy TEXT NOT NULL
            )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm_open_join (
                realm TEXT NOT NULL REFERENCES realm(name) ON DELETE CASCADE,
                admitted_at INTEGER NOT NULL
            )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS realm_open_join_time ON realm_open_join(realm, admitted_at)")
            .execute(&mut *tx)
            .await?;

        // Keep the first package selection for idempotent external-domain creation retries.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm_creation_selection (
            realm TEXT PRIMARY KEY REFERENCES realm(name) ON DELETE CASCADE, selection TEXT NOT NULL
        )",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm_package_digest (
            realm TEXT NOT NULL REFERENCES realm(name) ON DELETE CASCADE, actr_type TEXT NOT NULL,
            sha256 TEXT NOT NULL, PRIMARY KEY (realm, actr_type)
        )",
        )
        .execute(&mut *tx)
        .await?;

        // A Realm name is immutable, and a retired Realm never comes back.
        sqlx::query(
            "CREATE TRIGGER IF NOT EXISTS realm_name_immutable
             BEFORE UPDATE OF name ON realm
             WHEN NEW.name != OLD.name
             BEGIN SELECT RAISE(ABORT, 'realm name is immutable'); END",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE TRIGGER IF NOT EXISTS realm_retired_is_final
             BEFORE UPDATE OF status ON realm
             WHEN OLD.status = 'retired' AND NEW.status != 'retired'
             BEGIN SELECT RAISE(ABORT, 'retired realm cannot change status'); END",
        )
        .execute(&mut *tx)
        .await?;

        // Accepted `app_signing_keys` of a Realm domain: the member as
        // received and the key pins (every key ever accepted, with its last
        // status, and the accepted sequence).
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm_domain (
                domain TEXT PRIMARY KEY,
                keys_json TEXT NOT NULL,
                pins_json TEXT NOT NULL,
                pinned_at INTEGER NOT NULL,
                checked_at INTEGER NOT NULL
            )",
        )
        .execute(&mut *tx)
        .await?;

        // Realm issuer keys this Actr Facility Provider holds in the Signer. `key_id`
        // is the Signer key id, the credential `key_id` and, in decimal, the
        // App Profile issuer key id. `next` is listed in the App Profile
        // but does not sign yet, `current` signs, `retired` only verifies
        // until `remove_after`. At most one `next` and one `current`.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm_issuer_key (
                realm TEXT NOT NULL,
                key_id INTEGER NOT NULL,
                signer_name TEXT NOT NULL UNIQUE,
                public_key TEXT NOT NULL,
                state TEXT NOT NULL CHECK(state IN ('next', 'current', 'retired')),
                created_at INTEGER NOT NULL,
                published_at INTEGER,
                current_since INTEGER,
                remove_after INTEGER,
                PRIMARY KEY(realm, key_id),
                FOREIGN KEY(realm) REFERENCES realm(name) ON DELETE CASCADE
            )",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_realm_issuer_key_state
             ON realm_issuer_key(realm, state) WHERE state != 'retired'",
        )
        .execute(&mut *tx)
        .await?;

        // Latest accepted App Profile of each Realm, stored verbatim.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm_profile (
                realm TEXT PRIMARY KEY,
                sequence INTEGER NOT NULL,
                digest TEXT NOT NULL,
                document TEXT NOT NULL,
                accepted_at INTEGER NOT NULL,
                FOREIGN KEY(realm) REFERENCES realm(name) ON DELETE CASCADE
            )",
        )
        .execute(&mut *tx)
        .await?;

        // Preserve Front release receipts when enabling managed Service releases.
        if version == 13 {
            sqlx::query("ALTER TABLE realm_front_update RENAME TO realm_package_release")
                .execute(&mut *tx)
                .await?;
        }
        if matches!(version, 13 | 14) {
            sqlx::query(
                "ALTER TABLE realm_package_release ADD COLUMN rollback INTEGER NOT NULL DEFAULT 0",
            )
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm_package_release (
                realm TEXT NOT NULL REFERENCES realm(name) ON DELETE CASCADE,
                operation_id TEXT NOT NULL,
                sequence INTEGER NOT NULL,
                previous_document TEXT NOT NULL,
                document TEXT NOT NULL,
                rollback INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY(realm, operation_id)
            )",
        )
        .execute(&mut *tx)
        .await?;

        // Outgoing Service programs keep owner-only registration across
        // Profile changes. Type-wide ACLs can outlive the selected package.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm_previous_service_program (
                realm TEXT NOT NULL REFERENCES realm(name) ON DELETE CASCADE,
                program TEXT NOT NULL,
                PRIMARY KEY(realm, program)
            )",
        )
        .execute(&mut *tx)
        .await?;
        if version == 15 {
            sqlx::query(
                "INSERT OR IGNORE INTO realm_previous_service_program (realm, program)
                 SELECT realm, substr(actr_type, 1, instr(actr_type, '@') - 1)
                 FROM (
                     SELECT realm, json_extract(
                         previous_document,
                         '$.packages.' || json_extract(previous_document, '$.primary_package') || '.type'
                     ) AS actr_type FROM realm_package_release
                 )
                 WHERE instr(actr_type, '@') > 1",
            )
            .execute(&mut *tx)
            .await?;
        }

        // In v10 the last accepted signed Profile held the only pin for its package.
        // Copy that pin before v11 can replace the Profile with another version.
        if version == 10 {
            sqlx::query(
                "INSERT INTO realm_package_digest (realm, actr_type, sha256)
                 SELECT realm, json_extract(document, '$.package.type'),
                        json_extract(document, '$.package.sha256')
                 FROM realm_profile WHERE json_type(document, '$.package') = 'object'",
            )
            .execute(&mut *tx)
            .await?;
        }

        // Realm members (`actr/protocols/realm-membership.md`). At most one
        // active owner per Realm.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm_member (
                realm TEXT NOT NULL REFERENCES realm(name) ON DELETE CASCADE,
                member_id TEXT NOT NULL,
                role TEXT NOT NULL CHECK(role IN ('owner', 'editor', 'viewer')),
                status TEXT NOT NULL CHECK(status IN ('active', 'removed')),
                created_at INTEGER NOT NULL,
                removed_at INTEGER,
                PRIMARY KEY(realm, member_id)
            )",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE UNIQUE INDEX IF NOT EXISTS realm_member_one_owner
             ON realm_member(realm) WHERE role = 'owner' AND status = 'active'",
        )
        .execute(&mut *tx)
        .await?;

        // Realm client keys: one Ed25519 key per client of a member.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm_client_key (
                realm TEXT NOT NULL,
                key_id TEXT NOT NULL,
                public_key BLOB NOT NULL,
                member_id TEXT NOT NULL,
                label TEXT NOT NULL DEFAULT '',
                registered_at INTEGER NOT NULL,
                last_used_at INTEGER,
                revoked_at INTEGER,
                PRIMARY KEY(realm, key_id),
                UNIQUE(realm, public_key),
                FOREIGN KEY(realm, member_id) REFERENCES realm_member(realm, member_id)
                    ON DELETE CASCADE
            )",
        )
        .execute(&mut *tx)
        .await?;

        // Realm invites; only the SHA-256 of the secret is kept. `role` for
        // a new member, or `member_id` for a new client of a member.
        // `created_by` is the signing key id, or `holder` / `operator`.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm_invite (
                realm TEXT NOT NULL REFERENCES realm(name) ON DELETE CASCADE,
                invite_id TEXT NOT NULL,
                secret_hash TEXT NOT NULL UNIQUE,
                role TEXT CHECK(role IN ('owner', 'editor', 'viewer')),
                member_id TEXT,
                created_by TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                used_at INTEGER,
                used_by_key TEXT,
                revoked_at INTEGER,
                owner_device_only INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY(realm, invite_id),
                CHECK((role IS NULL) != (member_id IS NULL))
            )",
        )
        .execute(&mut *tx)
        .await?;
        let has_device_policy: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('realm_invite') WHERE name='owner_device_only')",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !has_device_policy {
            sqlx::query(
                "ALTER TABLE realm_invite ADD COLUMN owner_device_only INTEGER NOT NULL DEFAULT 0",
            )
            .execute(&mut *tx)
            .await?;
        }

        // Realm management request nonces, kept until the request expires.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS realm_mgmt_nonce (
                nonce TEXT PRIMARY KEY,
                expires_at INTEGER NOT NULL
            )",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_realm_mgmt_nonce_expires
             ON realm_mgmt_nonce(expires_at)",
        )
        .execute(&mut *tx)
        .await?;

        // Create the access control list table.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS actr_acl (
                rowid INTEGER PRIMARY KEY AUTOINCREMENT,
                realm TEXT NOT NULL,
                source_realm TEXT,
                from_type TEXT NOT NULL,
                to_type TEXT NOT NULL,
                access INTEGER NOT NULL CHECK(access IN (0, 1)),
                owner_key_id TEXT,
                FOREIGN KEY(realm) REFERENCES realm(name) ON DELETE CASCADE
            )",
        )
        .execute(&mut *tx)
        .await?;
        if version != LORAN_SCHEMA_VERSION {
            let has_provenance: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM pragma_table_info('actr_acl') WHERE name = 'owner_key_id'
                 )",
            )
            .fetch_one(&mut *tx)
            .await?;
            if !has_provenance {
                // Older rules have no evidence of an owner-authorized write.
                sqlx::query("ALTER TABLE actr_acl ADD COLUMN owner_key_id TEXT")
                    .execute(&mut *tx)
                    .await?;
            }
        }

        // Create indexes.
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_actr_acl_realm
             ON actr_acl(realm)",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_actr_acl_lookup
             ON actr_acl(realm, source_realm, from_type, to_type)",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_actr_acl_policy
             ON actr_acl(
                realm,
                COALESCE(source_realm, ''),
                from_type,
                to_type
             )",
        )
        .execute(&mut *tx)
        .await?;

        // Pending registration data: Issuer writes, signaling reads on WS connect
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS pending_registration (
                realm TEXT NOT NULL,
                serial_number INTEGER NOT NULL,
                service_spec_blob BLOB,
                ws_address TEXT,
                created_at INTEGER NOT NULL,
                expires_at INTEGER,
                PRIMARY KEY(realm, serial_number),
                FOREIGN KEY(realm) REFERENCES realm(name) ON DELETE CASCADE
            )",
        )
        .execute(&mut *tx)
        .await?;

        // Signaling reads pending rows with `expires_at IS NULL OR expires_at >
        // unixepoch()`; index the column so the expiry filter stays cheap.
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_pending_registration_expiry \
             ON pending_registration(expires_at)",
        )
        .execute(&mut *tx)
        .await?;

        // Permanent Actr instance identity ledger. Snowflake worker leases
        // provide distributed uniqueness; this table additionally makes local
        // uniqueness fail closed across process restarts and clock rollback.
        // `target` records the platform of the package verified at registration
        // or the latest package-authenticated reissue.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS issued_actr_identity (
                realm TEXT NOT NULL,
                serial_number INTEGER NOT NULL,
                actr_type TEXT NOT NULL,
                target TEXT,
                auth_mode INTEGER,
                development INTEGER NOT NULL DEFAULT 0,
                member_id TEXT NOT NULL,
                client_key_id TEXT NOT NULL,
                actr_public_key BLOB,
                issued_at INTEGER NOT NULL,
                PRIMARY KEY(realm, serial_number),
                FOREIGN KEY(realm) REFERENCES realm(name) ON DELETE CASCADE
            )",
        )
        .execute(&mut *tx)
        .await?;

        // Version 10 databases predate long-term Actr keys. ADD COLUMN is
        // nullable so existing identities remain readable and renewable; their
        // first successful reissue explicitly establishes the Actr-key binding.
        let has_actr_public_key: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM pragma_table_info('issued_actr_identity')
                 WHERE name = 'actr_public_key'
             )",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !has_actr_public_key {
            sqlx::query("ALTER TABLE issued_actr_identity ADD COLUMN actr_public_key BLOB")
                .execute(&mut *tx)
                .await?;
        }

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_issued_actr_identity_client_key
             ON issued_actr_identity(realm, client_key_id)",
        )
        .execute(&mut *tx)
        .await?;

        // Open Services can configure connections to their own Actr instance.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS actr_instance_acl (
                realm TEXT NOT NULL,
                serial_number INTEGER NOT NULL,
                acl BLOB NOT NULL,
                PRIMARY KEY(realm, serial_number),
                FOREIGN KEY(realm, serial_number) REFERENCES issued_actr_identity(realm, serial_number)
                    ON DELETE CASCADE
            )",
        )
        .execute(&mut *tx)
        .await?;

        // Publisher Registry tables
        // name is the canonical HTTPS publisher domain.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS publisher (
                id           INTEGER PRIMARY KEY AUTOINCREMENT,
                name         TEXT    NOT NULL UNIQUE,
                public_key   TEXT    NOT NULL DEFAULT '',
                key_id       TEXT    NOT NULL DEFAULT '',
                profile_json TEXT    NOT NULL DEFAULT '{}',
                contact      TEXT,
                status       TEXT    NOT NULL DEFAULT 'pending',
                created_at   INTEGER NOT NULL,
                updated_at   INTEGER,
                verified_at  INTEGER,
                suspended_at INTEGER,
                revoked_at   INTEGER,
                key_expires_at  INTEGER,
                next_public_key TEXT,
                next_key_id  TEXT,
                next_key_expires_at INTEGER,
                profile_pins TEXT
            )",
        )
        .execute(&mut *tx)
        .await?;

        // Publisher Registry key history: stores retired public keys for JWKS-style rotation
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS publisher_key_history (
                id           INTEGER PRIMARY KEY AUTOINCREMENT,
                publisher_id       INTEGER NOT NULL REFERENCES publisher(id),
                key_id       TEXT    NOT NULL,
                public_key   TEXT    NOT NULL,
                status       TEXT    NOT NULL DEFAULT 'retired',
                created_at   INTEGER NOT NULL,
                retired_at   INTEGER NOT NULL
            )",
        )
        .execute(&mut *tx)
        .await?;

        // UNIQUE so a given (publisher_id, key_id) can be archived at most once. This
        // backs the application-layer blacklist that forbids reinstating a
        // previously used publisher key: even a code path that skipped the check
        // cannot create a second history row for the same key. Normal forward
        // rotation always archives a distinct outgoing key, so this never fires
        // on the healthy path.
        sqlx::query(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_publisher_key_history_lookup
             ON publisher_key_history(publisher_id, key_id)",
        )
        .execute(&mut *tx)
        .await?;

        // Issuer renewal token table — only stores SHA-256(token), never the raw token.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS issuer_renewal_token (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                actr_id TEXT NOT NULL,
                token_hash BLOB NOT NULL UNIQUE,
                expires_at INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            )",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_issuer_renewal_token_actr
             ON issuer_renewal_token(actr_id)",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_issuer_renewal_token_expires
             ON issuer_renewal_token(expires_at)",
        )
        .execute(&mut *tx)
        .await?;

        // Durable idempotency journal for Issuer identity-state writes
        // (`/renew`, `/reissue`, keyed by the client's attempt_id).
        // Response bodies contain bearer credentials and are therefore
        // encrypted by Issuer before being stored in response_ciphertext.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS issuer_control_attempt (
                operation           TEXT    NOT NULL,
                attempt_id          BLOB    NOT NULL,
                actr_id            TEXT    NOT NULL,
                request_hash        BLOB    NOT NULL,
                state               INTEGER NOT NULL,
                lease_id            BLOB,
                lease_expires_at    INTEGER,
                response_status     INTEGER,
                response_ciphertext BLOB,
                response_expires_at INTEGER,
                tombstone_expires_at INTEGER NOT NULL,
                created_at          INTEGER NOT NULL,
                updated_at          INTEGER NOT NULL,
                PRIMARY KEY(operation, attempt_id)
            )",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_issuer_control_attempt_expiry
             ON issuer_control_attempt(state, tombstone_expires_at)",
        )
        .execute(&mut *tx)
        .await?;

        // Explicit actr revocation list. A revoked (realm, serial_number)
        // can never be renewed or reissued again, independent of any renewal
        // token it may still hold: /renew and /reissue consult this table before
        // signing. The composite primary key makes revocation idempotent.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS revoked_actr (
                realm TEXT NOT NULL,
                serial_number INTEGER NOT NULL,
                revoked_at INTEGER NOT NULL,
                reason TEXT,
                PRIMARY KEY(realm, serial_number),
                FOREIGN KEY(realm) REFERENCES realm(name) ON DELETE CASCADE
            )",
        )
        .execute(&mut *tx)
        .await?;

        sqlx::QueryBuilder::<sqlx::Sqlite>::new("PRAGMA user_version = ")
            .push(LORAN_SCHEMA_VERSION)
            .build()
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;

        Ok(())
    }

    /// Get the database connection pool
    pub fn get_pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Execute an SQL statement and return the number of affected rows
    pub async fn execute(&self, sql: impl sqlx::SqlSafeStr) -> Result<u64> {
        let result = sqlx::query(sql).execute(&self.pool).await?;
        Ok(result.rows_affected())
    }
}

use tokio::sync::OnceCell;

/// Global database instance
static GLOBAL_DATABASE: OnceCell<Database> = OnceCell::const_new();

/// Set the global database path
pub async fn set_db_path(path: &Path) -> Result<()> {
    let database = Database::new(path).await?;
    GLOBAL_DATABASE
        .set(database)
        .map_err(|_| anyhow::anyhow!("Database already initialized"))?;
    Ok(())
}

/// Get the global database instance
pub fn get_database() -> &'static Database {
    GLOBAL_DATABASE
        .get()
        .expect("Database not initialized. Call set_db_path first.")
}

/// Check whether the database has been initialized
pub fn is_database_initialized() -> bool {
    GLOBAL_DATABASE.get().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn preflight_rejects_legacy_actor_layouts() {
        for (version, schema) in [
            (
                19,
                "CREATE TABLE issuer_renewal_token (actor_id TEXT NOT NULL)",
            ),
            (
                LORAN_SCHEMA_VERSION,
                "CREATE TABLE publisher_release (actor_type TEXT NOT NULL)",
            ),
            (
                LORAN_SCHEMA_VERSION,
                "CREATE TABLE publisher_signing_request (actor_type TEXT NOT NULL)",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("loran.db");
            let mut connection = SqliteConnection::connect_with(
                &SqliteConnectOptions::new()
                    .filename(&file)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
            sqlx::QueryBuilder::<sqlx::Sqlite>::new("PRAGMA user_version = ")
                .push(version)
                .build()
                .execute(&mut connection)
                .await
                .unwrap();
            sqlx::query(schema).execute(&mut connection).await.unwrap();
            connection.close().await.unwrap();
            let original = std::fs::read(&file).unwrap();

            let error = Database::check_existing_schema(dir.path())
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("legacy Actor database layout"),
                "{schema}: {error}"
            );
            assert_eq!(std::fs::read(&file).unwrap(), original);
            let error = Database::new(dir.path()).await.err().unwrap();
            assert!(
                error.to_string().contains("legacy Actor database layout"),
                "{schema}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn preflight_allows_missing_data_and_the_current_actr_layout() {
        let dir = tempfile::tempdir().unwrap();
        Database::check_existing_schema(dir.path()).await.unwrap();
        assert!(!dir.path().join("loran.db").exists());

        let db = Database::new(dir.path()).await.unwrap();
        Database::check_existing_schema(dir.path()).await.unwrap();
        db.pool.close().await;
    }

    #[tokio::test]
    async fn fresh_database_is_versioned_and_hosts_many_realms() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(dir.path()).await.unwrap();
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(db.get_pool())
            .await
            .unwrap();
        assert_eq!(version, LORAN_SCHEMA_VERSION);

        for name in ["primary@example.com", "second@example.com"] {
            sqlx::query("INSERT INTO realm (name, created_at) VALUES (?, 1)")
                .bind(name)
                .execute(db.get_pool())
                .await
                .unwrap();
        }
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM realm")
            .fetch_one(db.get_pool())
            .await
            .unwrap();
        assert_eq!(count, 2);

        let unknown_status = sqlx::query(
            "INSERT INTO realm (name, status, created_at)
             VALUES ('third@example.com', 'suspended', 1)",
        )
        .execute(db.get_pool())
        .await;
        assert!(unknown_status.is_err());
    }

    #[tokio::test]
    async fn v11_realms_reopen_invite_only_and_keep_memberships() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let old = Database::new(dir.path()).await?;
        let pool = old.get_pool();
        sqlx::query("DROP TABLE realm_open_join")
            .execute(pool)
            .await?;
        sqlx::query("DROP TABLE realm_admission")
            .execute(pool)
            .await?;
        sqlx::query("INSERT INTO realm (name, created_at) VALUES ('old@example.com',1)")
            .execute(pool)
            .await?;
        sqlx::query("INSERT INTO realm_member (realm,member_id,role,status,created_at) VALUES ('old@example.com','existing','owner','active',1)").execute(pool).await?;
        sqlx::query("PRAGMA user_version=11").execute(pool).await?;
        pool.close().await;
        let upgraded = Database::new(dir.path()).await?;
        let mut conn = upgraded.get_pool().acquire().await?;
        let realm = crate::realm::Realm::get_on(&mut conn, "old@example.com")
            .await?
            .unwrap();
        assert_eq!(realm.policy, Default::default());
        let members: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM realm_member WHERE realm=?")
            .bind(&realm.name)
            .fetch_one(&mut *conn)
            .await?;
        assert_eq!(members, 1);
        Ok(())
    }

    #[tokio::test]
    async fn v15_release_receipts_keep_outgoing_service_programs_protected() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let old = Database::new(dir.path()).await?;
        let pool = old.get_pool();
        sqlx::query("DROP TABLE realm_previous_service_program")
            .execute(pool)
            .await?;
        let realm = "old-switch@example.com";
        sqlx::query("INSERT INTO realm (name, created_at) VALUES (?, 1)")
            .bind(realm)
            .execute(pool)
            .await?;
        let prior = serde_json::json!({
            "primary_package": "old-service",
            "packages": {"old-service": {"type": "acme.example/echo@1.0.0"}}
        });
        sqlx::query(
            "INSERT INTO realm_package_release
             (realm, operation_id, sequence, previous_document, document)
             VALUES (?, 'operation', 2, ?, '{}')",
        )
        .bind(realm)
        .bind(prior.to_string())
        .execute(pool)
        .await?;
        sqlx::query("PRAGMA user_version=15").execute(pool).await?;
        pool.close().await;

        let upgraded = Database::new(dir.path()).await?;
        let program: String = sqlx::query_scalar(
            "SELECT program FROM realm_previous_service_program WHERE realm = ?",
        )
        .bind(realm)
        .fetch_one(upgraded.get_pool())
        .await?;
        assert_eq!(program, "acme.example/echo");
        Ok(())
    }

    #[tokio::test]
    async fn v16_acl_rules_retain_their_permissions_without_implied_approval() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let old = Database::new(dir.path()).await?;
        let pool = old.get_pool();
        sqlx::query("ALTER TABLE actr_acl DROP COLUMN owner_key_id")
            .execute(pool)
            .await?;
        sqlx::query("INSERT INTO realm (name, created_at) VALUES ('acl@example.com', 1)")
            .execute(pool)
            .await?;
        sqlx::query(
            "INSERT INTO actr_acl (realm, source_realm, from_type, to_type, access)
             VALUES ('acl@example.com', 'acl@example.com', 'acme.com/ui@1.0.0', 'acme.com/echo@1.0.0', 1)",
        )
        .execute(pool)
        .await?;
        sqlx::query("PRAGMA user_version=16").execute(pool).await?;
        pool.close().await;

        let upgraded = Database::new(dir.path()).await?;
        let rule: (bool, Option<String>) =
            sqlx::query_as("SELECT access, owner_key_id FROM actr_acl")
                .fetch_one(upgraded.get_pool())
                .await?;
        assert_eq!(rule, (true, None));
        Ok(())
    }

    #[tokio::test]
    async fn realm_name_is_immutable_and_retirement_is_final() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(dir.path()).await.unwrap();
        sqlx::query("INSERT INTO realm (name, created_at) VALUES ('primary@example.com', 1)")
            .execute(db.get_pool())
            .await
            .unwrap();

        let rename = sqlx::query("UPDATE realm SET name = 'renamed@example.com'")
            .execute(db.get_pool())
            .await;
        assert!(rename.is_err(), "realm name must be immutable");

        sqlx::query("UPDATE realm SET status = 'retired'")
            .execute(db.get_pool())
            .await
            .unwrap();
        let revive = sqlx::query("UPDATE realm SET status = 'active'")
            .execute(db.get_pool())
            .await;
        assert!(revive.is_err(), "retired realm must stay retired");
        let reuse =
            sqlx::query("INSERT INTO realm (name, created_at) VALUES ('primary@example.com', 2)")
                .execute(db.get_pool())
                .await;
        assert!(reuse.is_err(), "retired realm name must not be reused");
    }

    #[tokio::test]
    async fn realm_name_is_the_key_of_realm_scoped_tables() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(dir.path()).await.unwrap();

        let unnamed = sqlx::query(
            "INSERT INTO realm (name, status, enabled, created_at)
             VALUES ('primary', 'active', 1, 1)",
        )
        .execute(db.get_pool())
        .await;
        assert!(unnamed.is_err(), "realm name must be <realm_id>@<domain>");

        sqlx::query(
            "INSERT INTO realm (name, status, enabled, created_at)
             VALUES ('primary@example.com', 'active', 1, 1)",
        )
        .execute(db.get_pool())
        .await
        .unwrap();
        for table in [
            "issued_actr_identity",
            "pending_registration",
            "revoked_actr",
        ] {
            let pk: Vec<String> = sqlx::query_scalar(
                "SELECT name FROM pragma_table_info(?) WHERE pk > 0 ORDER BY pk",
            )
            .bind(table)
            .fetch_all(db.get_pool())
            .await
            .unwrap();
            assert_eq!(pk, ["realm", "serial_number"], "{table}");
        }
        let orphan = sqlx::query(
            "INSERT INTO revoked_actr (realm, serial_number, revoked_at)
             VALUES ('other@example.com', 1, 1)",
        )
        .execute(db.get_pool())
        .await;
        assert!(orphan.is_err(), "rows must reference an existing Realm");
    }

    #[tokio::test]
    async fn unversioned_existing_database_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let db_file = dir.path().join("loran.db");
        let options = SqliteConnectOptions::from_str(&format!("sqlite:{}", db_file.display()))
            .unwrap()
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE realm (id INTEGER PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let error = Database::new(dir.path())
            .await
            .err()
            .expect("legacy database must be rejected");
        let message = error.to_string();
        assert!(message.contains("schema version 0"));
        assert!(message.contains("rebuild the database"));
    }

    #[tokio::test]
    async fn actr_key_migration_preserves_existing_rows_across_reload() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(dir.path()).await.unwrap();
        sqlx::query("ALTER TABLE issued_actr_identity DROP COLUMN actr_public_key")
            .execute(db.get_pool())
            .await
            .unwrap();
        sqlx::QueryBuilder::<sqlx::Sqlite>::new("PRAGMA user_version = ")
            .push(LORAN_SCHEMA_VERSION_WITH_REALM_CLIENT_KEYS)
            .build()
            .execute(db.get_pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO realm (name, created_at) VALUES ('legacy@example.com', 1)")
            .execute(db.get_pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO issued_actr_identity
             (realm, serial_number, actr_type, member_id, client_key_id, issued_at)
             VALUES ('legacy@example.com', 42, 'legacy/echo@1.0.0', 'member', 'client', 1)",
        )
        .execute(db.get_pool())
        .await
        .unwrap();
        db.get_pool().close().await;

        let migrated = Database::new(dir.path()).await.unwrap();
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(migrated.get_pool())
            .await
            .unwrap();
        assert_eq!(version, LORAN_SCHEMA_VERSION);
        let key: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT actr_public_key FROM issued_actr_identity WHERE serial_number = 42",
        )
        .fetch_one(migrated.get_pool())
        .await
        .unwrap();
        assert_eq!(key, None);

        sqlx::query("UPDATE issued_actr_identity SET actr_public_key = ? WHERE serial_number = 42")
            .bind(vec![9; 32])
            .execute(migrated.get_pool())
            .await
            .unwrap();
        migrated.get_pool().close().await;

        let reloaded = Database::new(dir.path()).await.unwrap();
        let key: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT actr_public_key FROM issued_actr_identity WHERE serial_number = 42",
        )
        .fetch_one(reloaded.get_pool())
        .await
        .unwrap();
        assert_eq!(key, Some(vec![9; 32]));
    }

    #[tokio::test]
    async fn unsupported_schema_version_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(dir.path()).await.unwrap();
        sqlx::query("PRAGMA user_version = 9")
            .execute(db.get_pool())
            .await
            .unwrap();
        db.get_pool().close().await;

        let error = Database::new(dir.path())
            .await
            .err()
            .expect("previous schema version must be rejected");
        let message = error.to_string();
        assert!(message.contains("schema version 9"));
        assert!(message.contains("rebuild the database"));
    }
}
