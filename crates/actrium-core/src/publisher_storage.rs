use std::collections::BTreeMap;

use actr_protocol::{
    KeyPinOutcome, KeyPins, PackageSigningKey, PublisherKeys, PublisherProfile,
    app_profile::check_application_template_id,
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD},
};
use chrono::Utc;
use rand::RngCore;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::guest_local_storage::{
    MAX_KEY_BYTES, MAX_ORIGIN_BYTES, MAX_ORIGIN_ENTRIES, MAX_VALUE_BYTES,
};
use crate::{
    GuestLocalStorage, GuestLocalStorageDeadline, GuestLocalStorageError as Error,
    GuestLocalStorageMutation, PublisherPackageKeyInfo, PublisherProfileAcceptance,
    PublisherProfileInfo,
};

pub(crate) fn initialize_trust(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS guest_publishers (
             domain TEXT PRIMARY KEY, identity TEXT NOT NULL UNIQUE,
             pins TEXT NOT NULL, profile TEXT NOT NULL, accepted_at TEXT NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS guest_publisher_keys (
             domain TEXT NOT NULL, public_key TEXT NOT NULL,
             PRIMARY KEY (domain, public_key)
         ) WITHOUT ROWID;",
    )
}

pub(crate) fn initialize_storage(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS guest_storage_programs (
             publisher_identity TEXT NOT NULL, program TEXT NOT NULL, origin TEXT NOT NULL UNIQUE,
             PRIMARY KEY(publisher_identity, program)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS guest_storage_copies (
             publisher_identity TEXT NOT NULL, program TEXT NOT NULL,
             PRIMARY KEY (publisher_identity, program)
         ) WITHOUT ROWID;",
    )
}

struct SavedPublisher {
    identity: String,
    pins: KeyPins,
    profile: PublisherProfile,
}

fn invalid(error: impl std::fmt::Display) -> Error {
    Error::InvalidPublisher(error.to_string())
}

fn canonical_domain(domain: &str) -> Result<(), Error> {
    let expected = format!("https://{domain}/");
    let parsed = url::Url::parse(&expected).map_err(invalid)?;
    if domain.is_empty() || parsed.as_str() != expected || parsed.host_str() != Some(domain) {
        return Err(invalid("Publisher domain is not canonical"));
    }
    Ok(())
}

fn load(connection: &Connection, domain: &str) -> Result<Option<SavedPublisher>, Error> {
    let row = connection
        .query_row(
            "SELECT identity, pins, profile, accepted_at FROM guest_publishers WHERE domain = ?1",
            [domain],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    row.map(|(identity, pins, profile, accepted_at)| {
        restore(domain, identity, pins, profile, accepted_at)
    })
    .transpose()
}

fn restore(
    domain: &str,
    identity: String,
    pins: String,
    profile: String,
    accepted_at: String,
) -> Result<SavedPublisher, Error> {
    if URL_SAFE_NO_PAD
        .decode(&identity)
        .ok()
        .is_none_or(|bytes| bytes.len() != 16)
    {
        return Err(Error::DatabaseFailure(
            "Stored Publisher identity is invalid".into(),
        ));
    }
    let corrupt =
        |error| Error::DatabaseFailure(format!("Stored Publisher trust is invalid: {error}"));
    let saved = SavedPublisher {
        identity,
        pins: serde_json::from_str(&pins).map_err(corrupt)?,
        profile: serde_json::from_str(&profile).map_err(corrupt)?,
    };
    let time = chrono::DateTime::parse_from_rfc3339(&accepted_at).map_err(|error| {
        Error::DatabaseFailure(format!(
            "Stored Publisher acceptance time is invalid: {error}"
        ))
    })?;
    let (_, outcome) = saved
        .profile
        .accept(domain, time.with_timezone(&Utc), Some(&saved.pins))
        .map_err(|error| {
            Error::DatabaseFailure(format!("Stored Publisher trust is invalid: {error}"))
        })?;
    if !matches!(outcome, KeyPinOutcome::Accepted(_)) {
        return Err(Error::DatabaseFailure(
            "Stored Publisher history is incomplete".into(),
        ));
    }
    Ok(saved)
}

impl GuestLocalStorage {
    /// Read the current verified Publisher snapshots in one database transaction.
    pub fn accepted_publishers(
        &self,
        domains: Vec<String>,
    ) -> Result<Vec<PublisherProfileInfo>, Error> {
        for domain in &domains {
            canonical_domain(domain)?;
        }
        self.with_publisher_connection(|connection| {
            let transaction = connection.transaction()?;
            let now = Utc::now();
            let profiles = domains
                .iter()
                .map(|domain| {
                    let saved = load(&transaction, domain)?
                        .ok_or_else(|| invalid("The accepted Publisher is unavailable"))?;
                    let keys = saved.profile.verify(domain, now).map_err(invalid)?;
                    Ok(profile_info(domain, keys, saved.identity))
                })
                .collect::<Result<Vec<_>, Error>>()?;
            transaction.commit()?;
            Ok(profiles)
        })
    }

    /// Read only a fully verified database anchor, never an unvalidated cache hint.
    pub fn accepted_publisher_pins(&self, domain: String) -> Result<Option<String>, Error> {
        canonical_domain(&domain)?;
        self.with_publisher_connection(|connection| {
            load(connection, &domain)?
                .map(|saved| serde_json::to_string(&saved.pins).map_err(invalid))
                .transpose()
        })
    }

    /// The Host supplies a document fetched from the bound Publisher over HTTPS.
    pub fn accept_publisher_profile(
        &self,
        body: String,
        domain: String,
        previous_pins_json: Option<String>,
        previous_profile_body: Option<String>,
    ) -> Result<PublisherProfileAcceptance, Error> {
        canonical_domain(&domain)?;
        let profile = parse_profile(&body, &domain)?;
        self.with_publisher_connection(|connection| {
            accept(
                connection,
                &domain,
                &profile,
                previous_pins_json.as_deref(),
                previous_profile_body.as_deref(),
            )
        })
    }

    /// Recheck a storage binding supplied by the Host without touching Guest data.
    pub fn authorized_signed_origin(
        &self,
        origin: String,
        publisher_identity: Option<String>,
    ) -> Result<String, Error> {
        let Some(identity) = publisher_identity else {
            return Ok(origin);
        };
        let signed = SignedOrigin::parse(&origin)?
            .ok_or_else(|| invalid("Publisher context requires a canonical signed origin"))?;
        self.read_publisher(|trust| verified_publisher_origin(trust, &signed, &identity))
    }

    /// Verify the Host binding before the read and again before returning the value.
    pub fn read_authorized(
        &self,
        origin: String,
        principal: String,
        publisher_identity: String,
        key: String,
        deadline: Box<dyn GuestLocalStorageDeadline>,
    ) -> Result<Option<String>, Error> {
        let signed = SignedOrigin::parse(&principal)?
            .ok_or_else(|| invalid("Publisher context requires a canonical signed origin"))?;
        let authorize = || {
            check_storage_deadline(deadline.as_ref())?;
            self.read_publisher(|trust| {
                validate_storage_binding(trust, &signed, &publisher_identity, &origin)
            })?;
            check_storage_deadline(deadline.as_ref())
        };
        authorize()?;
        let value = self.get_item(origin.clone(), key)?;
        authorize()?;
        Ok(value)
    }

    /// Recheck the Host binding after obtaining the Guest write lock.
    pub fn write_authorized(
        &self,
        origin: String,
        principal: String,
        publisher_identity: String,
        mutation: GuestLocalStorageMutation,
        deadline: Box<dyn GuestLocalStorageDeadline>,
    ) -> Result<(), Error> {
        mutation.validate()?;
        let signed = SignedOrigin::parse(&principal)?
            .ok_or_else(|| invalid("Publisher context requires a canonical signed origin"))?;

        self.with_storage_transaction(
            TransactionBehavior::Immediate,
            |trust| {
                check_storage_deadline(deadline.as_ref())?;
                validate_storage_binding(trust, &signed, &publisher_identity, &origin)
            },
            |storage, ()| {
                check_storage_deadline(deadline.as_ref())?;
                mutation.apply(storage, &origin)
            },
        )
    }

    /// Publisher context comes only from an authenticated Host selection, never a Guest.
    pub fn resolve_signed_origin(
        &self,
        origin: String,
        publisher_identity: Option<String>,
        migration_approval: Option<String>,
    ) -> Result<String, Error> {
        let Some(identity) = publisher_identity else {
            return Ok(origin);
        };
        let signed = SignedOrigin::parse(&origin)?
            .ok_or_else(|| invalid("Publisher context requires a canonical signed origin"))?;
        if signed.template_id.is_some() {
            return self
                .read_publisher(|trust| verified_publisher_origin(trust, &signed, &identity));
        }
        self.with_storage_transaction(
            TransactionBehavior::Immediate,
            |trust| verified_storage_sources(trust, &signed, &identity),
            |storage, sources| {
                resolve_context(
                    storage,
                    &signed,
                    &identity,
                    migration_approval.as_deref(),
                    &sources,
                )
            },
        )
    }

    pub fn storage_migration_token(
        &self,
        origin: String,
        publisher_identity: String,
    ) -> Result<Option<String>, Error> {
        let signed = SignedOrigin::for_program_migration(&origin)?;
        self.with_storage_transaction(
            TransactionBehavior::Deferred,
            |trust| verified_storage_sources(trust, &signed, &publisher_identity),
            |storage, sources| {
                let established: bool = storage.query_row("SELECT EXISTS(SELECT 1 FROM guest_storage_programs WHERE publisher_identity = ?1 AND program = ?2)", params![publisher_identity, signed.program], |row| row.get(0))?;
                if established { return Ok(None); }
                migration_token(storage, &publisher_identity, signed.program, &sources)
            },
        )
    }

    /// Explicitly start a separate Publisher space without adopting signer-scoped data.
    pub fn keep_storage_separate(
        &self,
        origin: String,
        publisher_identity: String,
    ) -> Result<String, Error> {
        let signed = SignedOrigin::for_program_migration(&origin)?;
        self.with_storage_transaction(
            TransactionBehavior::Immediate,
            |trust| Ok(validated_publisher(trust, &signed, &publisher_identity)?.identity),
            |storage, identity| {
                let canonical = signed.publisher_origin(&identity);
                provision_program(storage, &identity, signed.program, &canonical)?;
                Ok(canonical)
            },
        )
    }
}

fn check_storage_deadline(deadline: &dyn GuestLocalStorageDeadline) -> Result<(), Error> {
    if deadline.expired() {
        return Err(Error::ExpiredBeforeStart);
    }
    Ok(())
}

fn parse_profile(body: &str, domain: &str) -> Result<PublisherProfile, Error> {
    if body.len() > 2 * 1024 * 1024 {
        return Err(invalid("Publisher document exceeds 2 MiB"));
    }
    let document = actr_protocol::signed_json::parse(body.as_bytes()).map_err(invalid)?;
    let descriptor: actr_protocol::AuthorityDescriptor =
        serde_json::from_value(document).map_err(invalid)?;
    let uri = actr_protocol::uri::ActrUri::from_domain(domain).map_err(invalid)?;
    descriptor.validate_for(&uri).map_err(invalid)?;
    descriptor
        .publisher
        .ok_or_else(|| invalid("Publisher profile is missing"))
}

fn pinned_history(
    body: &str,
    domain: &str,
    pins: Option<&KeyPins>,
) -> Result<Vec<PackageSigningKey>, Error> {
    let pins =
        pins.ok_or_else(|| invalid("Historical Publisher Profile requires its saved pins"))?;
    let profile = parse_profile(body, domain)?;
    let issued = profile
        .other
        .get("profile_issued_at")
        .and_then(|value| value.as_str())
        .ok_or_else(|| invalid("Historical Publisher Profile has no issuance time"))?;
    let issued = chrono::DateTime::parse_from_rfc3339(issued)
        .map_err(invalid)?
        .with_timezone(&Utc);
    // Historical freshness is irrelevant; its signature and exact pinned digest are required.
    let (keys, outcome) = profile
        .accept(domain, issued, Some(pins))
        .map_err(invalid)?;
    if keys.sequence != pins.sequence || !matches!(outcome, KeyPinOutcome::Accepted(_)) {
        return Err(invalid(
            "Historical Publisher Profile does not match its saved pins",
        ));
    }
    Ok(keys.keys)
}

fn validated_publisher(
    connection: &Connection,
    signed: &SignedOrigin<'_>,
    identity: &str,
) -> Result<SavedPublisher, Error> {
    let saved = load(connection, signed.domain)?
        .ok_or_else(|| invalid("No accepted Publisher identity"))?;
    if saved.identity != identity || !accepts_signer(connection, &saved.profile, signed)? {
        return Err(invalid(
            "The package does not belong to the selected Publisher identity",
        ));
    }
    Ok(saved)
}

fn validate_storage_binding(
    trust: &Connection,
    signed: &SignedOrigin<'_>,
    identity: &str,
    origin: &str,
) -> Result<(), Error> {
    if verified_publisher_origin(trust, signed, identity)? != origin {
        return Err(invalid("The storage identity changed."));
    }
    Ok(())
}

fn verified_publisher_origin(
    trust: &Connection,
    signed: &SignedOrigin<'_>,
    identity: &str,
) -> Result<String, Error> {
    let saved = validated_publisher(trust, signed, identity)?;
    Ok(signed.publisher_origin(&saved.identity))
}

fn verified_storage_sources(
    trust: &Connection,
    signed: &SignedOrigin<'_>,
    identity: &str,
) -> Result<Vec<String>, Error> {
    validated_publisher(trust, signed, identity)?;
    program_sources(trust, signed)
}

fn resolve_context(
    storage: &Connection,
    signed: &SignedOrigin<'_>,
    identity: &str,
    approval: Option<&str>,
    sources: &[String],
) -> Result<String, Error> {
    let canonical = signed.publisher_origin(identity);
    let established: bool = storage.query_row("SELECT EXISTS(SELECT 1 FROM guest_storage_programs WHERE publisher_identity = ?1 AND program = ?2)", params![identity, signed.program], |row| row.get(0))?;
    if !established || approval.is_some() {
        bind_program(storage, identity, signed, &canonical, approval, sources)?;
    }
    Ok(canonical)
}

fn provision_program(
    connection: &Connection,
    identity: &str,
    program: &str,
    canonical: &str,
) -> Result<(), Error> {
    connection.execute("INSERT OR IGNORE INTO guest_storage_programs (publisher_identity, program, origin) VALUES (?1, ?2, ?3)", params![identity, program, canonical])?;
    Ok(())
}

fn accept(
    connection: &mut Connection,
    domain: &str,
    profile: &PublisherProfile,
    previous_pins_json: Option<&str>,
    previous_profile_body: Option<&str>,
) -> Result<PublisherProfileAcceptance, Error> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let previous = load(&transaction, domain)?;
    let (external, history) = if previous.is_none() {
        bootstrap(domain, previous_pins_json, previous_profile_body)?
    } else {
        (None, Vec::new())
    };
    let now = Utc::now();
    let (keys, outcome) = profile
        .accept(
            domain,
            now,
            previous
                .as_ref()
                .map(|saved| &saved.pins)
                .or(external.as_ref()),
        )
        .map_err(invalid)?;
    let KeyPinOutcome::Accepted(pins) = outcome else {
        return Err(Error::IdentityChanged);
    };
    let identity = previous.map(|saved| saved.identity).unwrap_or_else(|| {
        let mut bytes = [0; 16];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        URL_SAFE_NO_PAD.encode(bytes)
    });
    let history: Vec<_> = history.iter().chain(&keys.keys).cloned().collect();
    save(
        &transaction,
        domain,
        &identity,
        &pins,
        profile,
        &history,
        &now.to_rfc3339(),
    )?;
    transaction.commit()?;
    Ok(PublisherProfileAcceptance {
        profile: profile_info(domain, keys, identity),
        pins_json: serde_json::to_string(&pins).map_err(invalid)?,
    })
}

fn bootstrap(
    domain: &str,
    pins_json: Option<&str>,
    profile_body: Option<&str>,
) -> Result<(Option<KeyPins>, Vec<PackageSigningKey>), Error> {
    // Preferences seed first enrollment only. A registered Publisher is owned by SQLite.
    let pins = pins_json
        .map(serde_json::from_str)
        .transpose()
        .map_err(invalid)?;
    let history = profile_body
        .map(|body| pinned_history(body, domain, pins.as_ref()))
        .transpose()?
        .unwrap_or_default();
    Ok((pins, history))
}

fn profile_info(domain: &str, keys: PublisherKeys, identity: String) -> PublisherProfileInfo {
    PublisherProfileInfo {
        domain: domain.into(),
        storage_identity: Some(identity),
        profile_sequence: keys.sequence,
        profile_expires_at: keys.profile_expires_at,
        package_signing_keys: keys
            .keys
            .iter()
            .filter(|key| key.verification_key().is_ok())
            .map(|key| PublisherPackageKeyInfo {
                id: key.id.clone(),
                public_key_base64: key.public_key.clone(),
                status: match key.status {
                    actr_protocol::KeyStatus::Active => "active",
                    actr_protocol::KeyStatus::Retired => "retired",
                }
                .into(),
            })
            .collect(),
    }
}

fn accepts_signer(
    connection: &Connection,
    profile: &PublisherProfile,
    signed: &SignedOrigin<'_>,
) -> Result<bool, Error> {
    let keys: Vec<PackageSigningKey> = serde_json::from_value(
        profile
            .other
            .get("keys")
            .cloned()
            .ok_or_else(|| invalid("Stored Publisher has no package keys"))?,
    )
    .map_err(invalid)?;
    if let Some(key) = keys.iter().find(|key| key.public_key == signed.key) {
        key.verification_key().map_err(invalid)?;
        return Ok(true);
    }
    let known: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM guest_publisher_keys WHERE domain = ?1 AND public_key = ?2)",
        params![signed.domain, signed.key],
        |row| row.get(0),
    )?;
    if known {
        return Err(invalid(
            "The package signing key was removed from its Publisher",
        ));
    }
    Ok(false)
}

fn save(
    connection: &Connection,
    domain: &str,
    identity: &str,
    pins: &KeyPins,
    profile: &PublisherProfile,
    keys: &[PackageSigningKey],
    accepted_at: &str,
) -> Result<(), Error> {
    connection.execute(
        "INSERT INTO guest_publishers (domain, identity, pins, profile, accepted_at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(domain) DO UPDATE SET pins = excluded.pins, profile = excluded.profile, accepted_at = excluded.accepted_at",
        params![domain, identity, serde_json::to_string(pins).map_err(invalid)?, serde_json::to_string(profile).map_err(invalid)?, accepted_at],
    )?;
    for key in keys {
        connection.execute(
            "INSERT OR IGNORE INTO guest_publisher_keys (domain, public_key) VALUES (?1, ?2)",
            params![domain, key.public_key],
        )?;
    }
    Ok(())
}

struct SignedOrigin<'a> {
    key: &'a str,
    program: &'a str,
    domain: &'a str,
    template_id: Option<&'a str>,
}

impl<'a> SignedOrigin<'a> {
    fn publisher_origin(&self, identity: &str) -> String {
        match self.template_id {
            Some(template) => format!("publisher-template:{identity}:{template}"),
            None => format!("publisher:{identity}:{}", self.program),
        }
    }

    fn for_program_migration(origin: &'a str) -> Result<Self, Error> {
        Self::parse(origin)?
            .filter(|signed| signed.template_id.is_none())
            .ok_or_else(|| invalid("Signed program storage origin is required for migration"))
    }

    fn parse(origin: &'a str) -> Result<Option<Self>, Error> {
        let Some(rest) = origin.strip_prefix("signed:") else {
            return Ok(None);
        };
        let (key, program_and_template) = rest
            .split_once(':')
            .ok_or_else(|| invalid("Invalid signed storage origin"))?;
        let (program, template_id) = match program_and_template.split_once(':') {
            Some((program, template)) => {
                check_application_template_id(template).map_err(invalid)?;
                (program, Some(template))
            }
            None => (program_and_template, None),
        };
        let (domain, name) = program
            .split_once('/')
            .ok_or_else(|| invalid("Invalid program identity"))?;
        if BASE64
            .decode(key)
            .ok()
            .is_none_or(|bytes| bytes.len() != 32)
            || name.is_empty()
            || name.contains(['/', '@', ':'])
        {
            return Err(invalid("Invalid signing key or program identity"));
        }
        // Non-network Host identities retain their original signer-scoped storage.
        if canonical_domain(domain).is_err() {
            return Ok(None);
        }
        Ok(Some(Self {
            key,
            program,
            domain,
            template_id,
        }))
    }
}

fn bind_program(
    connection: &Connection,
    identity: &str,
    signed: &SignedOrigin<'_>,
    canonical: &str,
    migration_approval: Option<&str>,
    sources: &[String],
) -> Result<(), Error> {
    let copied: bool = connection.query_row("SELECT EXISTS(SELECT 1 FROM guest_storage_copies WHERE publisher_identity = ?1 AND program = ?2)", params![identity, signed.program], |row| row.get(0))?;
    if copied {
        return Ok(());
    }
    if let Some(token) = migration_token(connection, identity, signed.program, sources)? {
        if migration_approval != Some(token.as_str()) {
            return Err(Error::MigrationRequired);
        }
        let sources = nonempty_sources(connection, sources)?;
        copy_values(connection, canonical, &sources)?;
        connection.execute(
            "INSERT INTO guest_storage_copies (publisher_identity, program) VALUES (?1, ?2)",
            params![identity, signed.program],
        )?;
    }
    provision_program(connection, identity, signed.program, canonical)
}

fn migration_token(
    connection: &Connection,
    identity: &str,
    program: &str,
    candidates: &[String],
) -> Result<Option<String>, Error> {
    let sources = nonempty_sources(connection, candidates)?;
    if sources.is_empty() {
        return Ok(None);
    }
    let payload = serde_json::to_vec(&(identity, program, sources)).map_err(invalid)?;
    Ok(Some(URL_SAFE_NO_PAD.encode(Sha256::digest(payload))))
}

fn nonempty_sources(connection: &Connection, candidates: &[String]) -> Result<Vec<String>, Error> {
    let mut sources = Vec::new();
    for source in candidates {
        let nonempty: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM guest_local_storage WHERE origin = ?1)",
            [source],
            |row| row.get(0),
        )?;
        if nonempty {
            sources.push(source.clone());
        }
    }
    Ok(sources)
}

fn program_sources(
    connection: &Connection,
    signed: &SignedOrigin<'_>,
) -> Result<Vec<String>, Error> {
    let mut query = connection.prepare(
        "SELECT public_key FROM guest_publisher_keys WHERE domain = ?1 ORDER BY public_key",
    )?;
    let sources = query
        .query_map([signed.domain], |row| row.get::<_, String>(0))?
        .map(|key| key.map(|key| format!("signed:{key}:{}", signed.program)))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(sources)
}

fn copy_values(
    connection: &Connection,
    canonical: &str,
    candidates: &[String],
) -> Result<(), Error> {
    let values = collect_values(connection, canonical, candidates)?;
    for (key, value) in values {
        connection.execute("INSERT INTO guest_local_storage (origin, key, value, size) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(origin, key) DO UPDATE SET size = excluded.size", params![canonical, key, value, key.len() + value.len()])?;
    }
    Ok(())
}

fn collect_values(
    connection: &Connection,
    canonical: &str,
    candidates: &[String],
) -> Result<BTreeMap<String, String>, Error> {
    let mut values = BTreeMap::new();
    let mut bytes = 0;
    for origin in std::iter::once(canonical).chain(candidates.iter().map(String::as_str)) {
        let mut query =
            connection.prepare("SELECT key, value FROM guest_local_storage WHERE origin = ?1")?;
        let rows = query.query_map([origin], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (key, value) = row?;
            if key.len() > MAX_KEY_BYTES {
                return Err(Error::InvalidKey);
            }
            if value.len() > MAX_VALUE_BYTES {
                return Err(Error::InvalidValue);
            }
            if let Some(previous) = values.get(&key) {
                if previous != &value {
                    return Err(Error::MigrationConflict(
                        "Existing keys contain different values".into(),
                    ));
                }
            } else {
                bytes += key.len() + value.len();
                values.insert(key, value);
            }
            if bytes > MAX_ORIGIN_BYTES || values.len() > MAX_ORIGIN_ENTRIES {
                return Err(Error::QuotaExceeded);
            }
        }
    }
    Ok(values)
}
