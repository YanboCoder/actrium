//! Authenticated Publisher signing requests and downloads of existing releases.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use actr_pack::{PackError, compute_key_id, oci::delta::valid_digest};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Multipart, Path as RoutePath, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use ed25519_dalek::{Signature, VerifyingKey};
use issuer::signer_client_wrapper::{SignerClientWrapper, create_signer_client};
use loran_publisher_registry::{
    PublisherRegistryManager, manager::PackageSigningKey, model::PublisherStatus,
};
use platform::{config::LoranConfig, storage::db::get_database};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio_util::io::ReaderStream;

use super::{
    AdminApiState,
    package_upload::{PackageUploads, PublishedPackage},
};

mod archive;
mod upload;

const RELEASES_PATH: &str = "/actr/packages/releases";

pub(in crate::service::http) struct PackageCatalog {
    staging_parent: PathBuf,
    origin: String,
    release_signers: BTreeMap<String, u32>,
    signer: Option<SignerClientWrapper>,
}

impl PackageCatalog {
    pub(in crate::service::http) async fn configured(
        config: &LoranConfig,
    ) -> anyhow::Result<Option<Self>> {
        if config.bind.http.is_none() {
            return Ok(None);
        }
        let (origin, _) = crate::service::http::authority::advertised(config)?;
        let release_signers = config
            .services
            .packages
            .as_ref()
            .map(|packages| packages.release_signers.clone())
            .unwrap_or_default();
        let signer_config = config
            .services
            .issuer
            .as_ref()
            .and_then(|issuer| issuer.get_signer_client_config(config));
        let signer = match signer_config {
            Some(signer_config) if !release_signers.is_empty() => {
                Some(create_signer_client(&signer_config, &config.loran_shared_key).await?)
            }
            _ => None,
        };
        Ok(Some(Self {
            staging_parent: config.sqlite_path.clone(),
            origin,
            release_signers,
            signer,
        }))
    }

    fn view(&self, release: Release) -> ReleaseView {
        let signing_available = release.has_signature
            || (self.signer.is_some() && self.release_signers.contains_key(&release.publisher));
        let package_href = release.package_sha256.as_ref().map(|_| {
            format!(
                "/admin/api/publisher-signing-requests/{}/package.actr",
                release.id
            )
        });
        ReleaseView {
            release,
            signing_available,
            package_href,
        }
    }

    fn archive_directory(&self) -> PathBuf {
        self.staging_parent.join("publisher-downloads")
    }
}

#[derive(Serialize, sqlx::FromRow)]
struct Release {
    id: i64,
    actr_type: String,
    publisher: String,
    runtime: String,
    manifest_sha256: String,
    signing_key_id: String,
    status: String,
    #[serde(skip)]
    package_sha256: Option<String>,
    #[serde(skip)]
    has_signature: bool,
}

#[derive(Serialize)]
struct ReleaseView {
    #[serde(flatten)]
    release: Release,
    signing_available: bool,
    package_href: Option<String>,
}

#[derive(sqlx::FromRow)]
struct SigningRequest {
    publisher: String,
    manifest: Vec<u8>,
    manifest_sha256: String,
    signing_key_id: String,
    approved: bool,
    signature: Option<Vec<u8>>,
    staged_sha256: Option<String>,
}

const RELEASE_PROJECTION: &str = "SELECT r.id, actr_type, publisher, runtime, manifest_sha256,
    signing_key_id, package_sha256, signature IS NOT NULL AS has_signature, CASE
        WHEN signature IS NOT NULL AND staged_sha256 IS NULL THEN 'signed'
        WHEN approved THEN 'approved'
        ELSE 'pending_review'
    END AS status
    FROM publisher_signing_request r
    LEFT JOIN publisher_signing_artifact a ON a.request_id = r.id";

type ApiError = (StatusCode, Json<serde_json::Value>);

fn error(status: StatusCode, message: impl Into<String>) -> ApiError {
    (status, Json(json!({ "error": message.into() })))
}

fn internal(cause: impl std::fmt::Display) -> ApiError {
    tracing::error!(%cause, "Publisher signing operation failed");
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Publisher signing service is unavailable.",
    )
}

fn bad_package(cause: PackError) -> ApiError {
    if matches!(cause, PackError::IoError(_)) {
        return internal(cause);
    }
    error(StatusCode::BAD_REQUEST, cause.to_string())
}

fn missing() -> ApiError {
    error(StatusCode::NOT_FOUND, "Publisher release not found.")
}

fn catalog(state: &AdminApiState) -> Result<&PackageCatalog, ApiError> {
    state.package_catalog.as_deref().ok_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Publisher signing is unavailable.",
        )
    })
}

fn package_store(state: &AdminApiState) -> Result<&Arc<PackageUploads>, ApiError> {
    state.package_uploads.as_ref().ok_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Configure a package store before publishing.",
        )
    })
}

async fn find(id: i64) -> Result<Release, ApiError> {
    let mut query = sqlx::QueryBuilder::new(RELEASE_PROJECTION);
    query.push(" WHERE r.id = ").push_bind(id);
    query
        .build_query_as()
        .fetch_optional(get_database().get_pool())
        .await
        .map_err(internal)?
        .ok_or_else(missing)
}

async fn list(State(state): State<Arc<AdminApiState>>) -> Result<Json<Vec<ReleaseView>>, ApiError> {
    let catalog = catalog(&state)?;
    let mut query = sqlx::QueryBuilder::new(RELEASE_PROJECTION);
    let releases = query
        .push(" ORDER BY r.id DESC")
        .build_query_as()
        .fetch_all(get_database().get_pool())
        .await
        .map_err(internal)?;
    Ok(Json(
        releases
            .into_iter()
            .map(|release| catalog.view(release))
            .collect(),
    ))
}

async fn submit(
    State(state): State<Arc<AdminApiState>>,
    multipart: Multipart,
) -> Result<Json<ReleaseView>, ApiError> {
    let catalog = catalog(&state)?;
    let (candidate, payloads) = upload::read_upload(multipart, &catalog.staging_parent).await?;
    let digest = hex::encode(Sha256::digest(&candidate.document));
    let (candidate, snapshot) =
        archive::stage(catalog.archive_directory(), candidate, payloads).await?;
    let manifest = candidate.manifest;
    let mut tx = get_database().get_pool().begin().await.map_err(internal)?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO publisher_signing_request
         (actr_type, publisher, runtime, manifest_sha256, manifest, signing_key_id)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT(manifest_sha256) DO UPDATE SET manifest_sha256 = excluded.manifest_sha256
         RETURNING id",
    )
    .bind(manifest.actr_type())
    .bind(manifest.actr.publisher)
    .bind(manifest.workload.profile)
    .bind(digest)
    .bind(candidate.document)
    .bind(manifest.signature.key_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal)?;
    sqlx::query(
        "INSERT INTO publisher_signing_artifact (request_id, staged_sha256) VALUES (?, ?)
         ON CONFLICT(request_id) DO UPDATE SET staged_sha256 = excluded.staged_sha256
         WHERE publisher_signing_artifact.package_sha256 IS NULL",
    )
    .bind(id)
    .bind(&snapshot)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;

    let release = find(id).await?;
    let release = if release.package_sha256.is_some() {
        remove_staged(&catalog.archive_directory(), &snapshot).await;
        release
    } else if release.has_signature {
        complete_package(catalog, &state, id).await?
    } else {
        release
    };
    Ok(Json(catalog.view(release)))
}

async fn check_manifest(document: Bytes) -> Result<Json<Vec<String>>, ApiError> {
    let candidate = upload::check_manifest(document.to_vec())?;
    Ok(Json(
        candidate
            .manifest
            .files
            .into_iter()
            .map(|file| file.path)
            .collect(),
    ))
}

async fn approve(
    State(state): State<Arc<AdminApiState>>,
    RoutePath(id): RoutePath<i64>,
) -> Result<Json<ReleaseView>, ApiError> {
    let catalog = catalog(&state)?;
    sqlx::query("UPDATE publisher_signing_request SET approved = 1 WHERE id = ? AND approved = 0")
        .bind(id)
        .execute(get_database().get_pool())
        .await
        .map_err(internal)?;
    Ok(Json(catalog.view(find(id).await?)))
}

async fn trusted_signing_key(
    publisher: &str,
    key_id: u32,
    signer: &SignerClientWrapper,
) -> Result<(String, VerifyingKey), ApiError> {
    let public = signer.get_verifying_key(key_id).await.map_err(internal)?;
    let id = compute_key_id(&public);
    let manager = PublisherRegistryManager::new(get_database().get_pool().clone());
    let trusted = match manager.package_signing_key(publisher, &id).await {
        Ok(PackageSigningKey::Trusted(info)) => info,
        _ => {
            return Err(error(
                StatusCode::CONFLICT,
                "The configured signing key must be registered for this Publisher.",
            ));
        }
    };
    let record = manager.get_status(trusted.id).await.map_err(internal)?;
    if record.status != PublisherStatus::Active
        || (record.key_id != id && record.next_key_id.as_deref() != Some(&id))
        || trusted.certificate.expires_at <= chrono::Utc::now().timestamp()
        || trusted.public_key != BASE64.encode(public)
    {
        return Err(error(
            StatusCode::CONFLICT,
            "The Publisher needs an active package-signing key.",
        ));
    }
    Ok((id, VerifyingKey::from_bytes(&public).map_err(internal)?))
}

async fn sign(
    State(state): State<Arc<AdminApiState>>,
    RoutePath(id): RoutePath<i64>,
) -> Result<Json<ReleaseView>, ApiError> {
    let catalog = catalog(&state)?;
    let release = complete_package(catalog, &state, id).await?;
    Ok(Json(catalog.view(release)))
}

async fn ready_or_reupload(id: i64) -> Result<Release, ApiError> {
    let release = find(id).await?;
    if release.package_sha256.is_some() {
        return Ok(release);
    }
    Err(error(
        StatusCode::CONFLICT,
        "Upload the matching signing files to prepare this package.",
    ))
}

async fn remove_staged(directory: &Path, sha256: &str) {
    if let Err(cause) = tokio::fs::remove_file(archive::staged_path(directory, sha256)).await
        && cause.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%cause, "Could not remove the packaged signing snapshot");
    }
}

async fn complete_package(
    catalog: &PackageCatalog,
    state: &AdminApiState,
    id: i64,
) -> Result<Release, ApiError> {
    let release = find(id).await?;
    if release.package_sha256.is_some() {
        return Ok(release);
    }
    let store = package_store(state)?;
    let pool = get_database().get_pool();
    let request: SigningRequest = sqlx::query_as(
        "SELECT publisher, manifest, manifest_sha256, signing_key_id, approved, signature, staged_sha256
         FROM publisher_signing_request r
         LEFT JOIN publisher_signing_artifact a ON a.request_id = r.id
         WHERE r.id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?
    .ok_or_else(missing)?;
    if !request.approved {
        return Err(error(
            StatusCode::CONFLICT,
            "Approve the release before signing it.",
        ));
    }
    let Some(staged_sha256) = request.staged_sha256.as_deref() else {
        return ready_or_reupload(id).await;
    };
    if !valid_digest(staged_sha256) {
        return Err(internal("Invalid stored signing snapshot digest."));
    }
    let directory = catalog.archive_directory();
    let Some(package) = archive::prepare(directory.clone(), staged_sha256.to_owned()).await? else {
        return ready_or_reupload(id).await;
    };
    if hex::encode(Sha256::digest(&request.manifest)) != request.manifest_sha256 {
        return Err(internal("The reviewed manifest has changed."));
    }
    let signature = match &request.signature {
        Some(bytes) => <[u8; 64]>::try_from(bytes.as_slice()).map_err(internal)?,
        None => sign_manifest(catalog, &request).await?,
    };
    let (file, index) = archive::finish(directory.clone(), package, signature).await?;

    // Reserve the signed version before publishing it. Keep the snapshot
    // until publication succeeds so a retry can reuse the same signature.
    let result = sqlx::query(
        "UPDATE publisher_signing_request SET signature = COALESCE(signature, ?)
         WHERE id = ? AND approved = 1 AND (signature IS NULL OR signature = ?)",
    )
    .bind(signature.as_slice())
    .bind(id)
    .bind(signature.as_slice())
    .execute(pool)
    .await;
    let updated = match result {
        Ok(updated) => updated,
        Err(cause) => {
            if cause
                .as_database_error()
                .is_some_and(|err| err.is_unique_violation())
            {
                return Err(error(
                    StatusCode::CONFLICT,
                    "A manifest for this package version is already signed.",
                ));
            }
            return Err(internal(cause));
        }
    };
    if updated.rows_affected() == 0 {
        return Err(error(
            StatusCode::CONFLICT,
            "The reviewed signature has changed.",
        ));
    }
    let package_digest = index.archive_sha256.clone();
    let package_size = index.archive_size;
    store.publish_signed(file, index).await?;

    let stored = sqlx::query(
        "UPDATE publisher_signing_artifact
         SET staged_sha256 = NULL, package_sha256 = ?, package_size = ?
         WHERE request_id = ? AND staged_sha256 = ? AND package_sha256 IS NULL",
    )
    .bind(package_digest)
    .bind(package_size as i64)
    .bind(id)
    .bind(staged_sha256)
    .execute(pool)
    .await
    .map_err(internal)?;
    if stored.rows_affected() == 0 {
        return ready_or_reupload(id).await;
    }
    remove_staged(&directory, staged_sha256).await;
    find(id).await
}

async fn sign_manifest(
    catalog: &PackageCatalog,
    request: &SigningRequest,
) -> Result<[u8; 64], ApiError> {
    let (Some(signer), Some(&key_id)) = (
        &catalog.signer,
        catalog.release_signers.get(&request.publisher),
    ) else {
        return Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Configure a package-signing key for this Publisher.",
        ));
    };
    let (key_name, key) = trusted_signing_key(&request.publisher, key_id, signer).await?;
    if key_name != request.signing_key_id {
        return Err(error(
            StatusCode::CONFLICT,
            "manifest.toml must identify the configured Publisher signing key.",
        ));
    }
    let signature = signer
        .sign(key_id, &request.manifest)
        .await
        .map_err(internal)?;
    let signature = Signature::from_slice(&signature).map_err(internal)?;
    key.verify_strict(&request.manifest, &signature)
        .map_err(internal)?;
    if trusted_signing_key(&request.publisher, key_id, signer)
        .await?
        .0
        != key_name
    {
        return Err(error(
            StatusCode::CONFLICT,
            "The Publisher key changed while signing. Try again.",
        ));
    }

    Ok(signature.to_bytes())
}

fn attachment(filename: &str, content_type: &'static str, body: Body) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type.to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
            (header::CACHE_CONTROL, "no-store".to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        body,
    )
        .into_response()
}

async fn download_manifest(RoutePath(id): RoutePath<i64>) -> Result<Response, ApiError> {
    let bytes: Vec<u8> =
        sqlx::query_scalar("SELECT manifest FROM publisher_signing_request WHERE id = ?")
            .bind(id)
            .fetch_optional(get_database().get_pool())
            .await
            .map_err(internal)?
            .ok_or_else(missing)?;
    Ok(attachment(
        "manifest.toml",
        "application/toml",
        Body::from(bytes),
    ))
}

async fn download_signature(RoutePath(id): RoutePath<i64>) -> Result<Response, ApiError> {
    let bytes: Vec<u8> = sqlx::query_scalar(
        "SELECT signature FROM publisher_signing_request WHERE id = ? AND signature IS NOT NULL",
    )
    .bind(id)
    .fetch_optional(get_database().get_pool())
    .await
    .map_err(internal)?
    .ok_or_else(|| error(StatusCode::NOT_FOUND, "Publisher signature is unavailable."))?;
    Ok(attachment(
        "manifest.sig",
        "application/octet-stream",
        Body::from(bytes),
    ))
}

fn package_filename(actr_type: &str) -> String {
    if let Some((program, version)) = actr_type.rsplit_once('@')
        && let Some((_, name)) = program.rsplit_once('/')
        && [name, version].iter().all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-._+".contains(&byte))
        })
    {
        return format!("{name}-{version}.actr");
    }
    "package.actr".to_owned()
}

async fn download_package(
    State(state): State<Arc<AdminApiState>>,
    RoutePath(id): RoutePath<i64>,
) -> Result<Response, ApiError> {
    let catalog = catalog(&state)?;
    let (actr_type, digest, size): (String, String, i64) = sqlx::query_as(
        "SELECT r.actr_type, a.package_sha256, a.package_size
         FROM publisher_signing_request r
         JOIN publisher_signing_artifact a ON a.request_id = r.id
         WHERE r.id = ? AND r.signature IS NOT NULL AND a.package_sha256 IS NOT NULL",
    )
    .bind(id)
    .fetch_optional(get_database().get_pool())
    .await
    .map_err(internal)?
    .ok_or_else(|| {
        error(
            StatusCode::NOT_FOUND,
            "Signed package download is unavailable.",
        )
    })?;
    if !valid_digest(&digest) {
        return Err(internal("Invalid stored package digest."));
    }
    let published = match &state.package_uploads {
        Some(store) => store.open_archive(digest.clone(), size as u64).await?,
        None => None,
    };
    let file = match published {
        Some(file) => tokio::fs::File::from_std(file),
        None => {
            let file =
                tokio::fs::File::open(archive::package_path(&catalog.archive_directory(), &digest))
                    .await
                    .map_err(internal)?;
            if file.metadata().await.map_err(internal)?.len() != size as u64 {
                return Err(internal("Stored package size has changed."));
            }
            file
        }
    };
    let mut response = attachment(
        &package_filename(&actr_type),
        "application/octet-stream",
        Body::from_stream(ReaderStream::new(file)),
    );
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        header::HeaderValue::from_str(&size.to_string()).map_err(internal)?,
    );
    Ok(response)
}

async fn list_published(
    State(state): State<Arc<AdminApiState>>,
) -> Result<Json<Vec<PublishedPackage>>, ApiError> {
    let catalog = catalog(&state)?;
    let legacy = sqlx::query_as::<_, (String, String, String)>(
        "SELECT actr_type, runtime, published_sha256 FROM publisher_release
         WHERE status = 'published' AND published_sha256 IS NOT NULL ORDER BY actr_type",
    )
    .fetch_all(get_database().get_pool())
    .await
    .map_err(internal)?;
    let mut packages = BTreeMap::new();
    for (actr_type, runtime, sha256) in legacy {
        let href = format!("{}{RELEASES_PATH}/{sha256}", catalog.origin);
        packages.insert(
            sha256.clone(),
            PublishedPackage {
                actr_type,
                runtime,
                sha256,
                href,
            },
        );
    }
    if let Some(store) = &state.package_uploads {
        for item in store.list_published().await? {
            packages.insert(item.sha256.clone(), item);
        }
    }
    let mut packages: Vec<_> = packages.into_values().collect();
    packages.sort_by(|a, b| a.actr_type.cmp(&b.actr_type));
    Ok(Json(packages))
}

async fn download_published(
    State(directory): State<PathBuf>,
    RoutePath(digest): RoutePath<String>,
) -> Result<Response, ApiError> {
    if !valid_digest(&digest) {
        return Err(missing());
    }
    let size: i64 = sqlx::query_scalar(
        "SELECT published_size FROM publisher_release WHERE published_sha256 = ? AND status = 'published'",
    )
    .bind(&digest)
    .fetch_optional(get_database().get_pool())
    .await
    .map_err(internal)?
    .ok_or_else(missing)?;
    let file = tokio::fs::File::open(directory.join(format!("published-{digest}.actr")))
        .await
        .map_err(internal)?;
    let mut response = attachment(
        "package.actr",
        "application/octet-stream",
        Body::from_stream(ReaderStream::new(file)),
    );
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        header::HeaderValue::from_str(&size.to_string()).map_err(internal)?,
    );
    Ok(response)
}

pub(in crate::service::http) fn distribution_router(config: &LoranConfig) -> Router {
    Router::new()
        .route("/actr/packages/releases/{digest}", get(download_published))
        .with_state(config.sqlite_path.join(Path::new("managed-packages")))
}

pub(super) fn routes() -> Router<Arc<AdminApiState>> {
    Router::new()
        .route(
            "/admin/api/publisher-signing-requests",
            get(list)
                .post(submit)
                .layer(DefaultBodyLimit::max(upload::MAX_REQUEST_BYTES)),
        )
        .route(
            "/admin/api/publisher-signing-requests/check-manifest",
            post(check_manifest).layer(DefaultBodyLimit::max(upload::MAX_MANIFEST_BYTES)),
        )
        .route(
            "/admin/api/publisher-signing-requests/{id}/manifest",
            get(download_manifest),
        )
        .route(
            "/admin/api/publisher-signing-requests/{id}/approve",
            post(approve),
        )
        .route(
            "/admin/api/publisher-signing-requests/{id}/sign",
            post(sign),
        )
        .route(
            "/admin/api/publisher-signing-requests/{id}/signature",
            get(download_signature),
        )
        .route(
            "/admin/api/publisher-signing-requests/{id}/package.actr",
            get(download_package),
        )
        .route("/admin/api/published-packages", get(list_published))
}
