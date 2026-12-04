//! Authenticated uploads of signed .actr archives and their reusable segments.

use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Seek},
    path::PathBuf,
    sync::Arc,
};

use actr_pack::{
    ActrPackageManifest, PackError,
    oci::{
        CONTAINER_PROFILE, OciArchive, OciLimits,
        delta::{
            Index, MAX_ARCHIVE_BYTES, MAX_INDEX_BYTES, Segment, Store, copy_verified, valid_digest,
        },
    },
    read_actr_package_file_manifest, verify_actr_package_file,
};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    routing::{post, put},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::VerifyingKey;
use futures::StreamExt;
use loran_packages::{PACKAGE_TRANSFER_IDLE_TIMEOUT, PACKAGE_TRANSFER_TIMEOUT};
use loran_publisher_registry::{PublisherRegistryManager, manager::PackageSigningKey};
use platform::{config::LoranConfig, storage::db::get_database};
use serde::Serialize;
use serde_json::{Value, json};
use tempfile::NamedTempFile;
use tokio::{
    io::AsyncWriteExt,
    sync::{OwnedSemaphorePermit, Semaphore},
    task::spawn_blocking,
    time::{Instant, timeout_at},
};
use url::Url;

use super::AdminApiState;

mod catalog;
mod pending;
use pending::PendingSegments;

#[derive(Serialize)]
pub(super) struct PublishedPackage {
    pub(super) actor_type: String,
    pub(super) runtime: String,
    pub(super) sha256: String,
    pub(super) href: String,
}

pub(in crate::service::http) struct PackageUploads {
    directory: PathBuf,
    store: Store,
    pending: Arc<PendingSegments>,
    artifact_url: Url,
    transfers: Arc<Semaphore>,
}

impl PackageUploads {
    pub(in crate::service::http) fn store_directory(
        config: &LoranConfig,
    ) -> anyhow::Result<Option<PathBuf>> {
        let Some(packages) = &config.services.packages else {
            return Ok(None);
        };
        if let Some(directory) = &packages.store {
            anyhow::ensure!(
                directory.is_absolute(),
                "packages.store must be an absolute path"
            );
            return Ok(Some(directory.clone()));
        }
        if packages.release_signers.is_empty() {
            return Ok(None);
        }
        Ok(Some(std::path::absolute(
            config.sqlite_path.join("package-store"),
        )?))
    }

    pub(in crate::service::http) fn configured(
        config: &LoranConfig,
    ) -> anyhow::Result<Option<Arc<Self>>> {
        let Some(directory) = Self::store_directory(config)? else {
            return Ok(None);
        };
        let (origin, _) = super::super::authority::advertised(config)?;
        let pending = Arc::new(PendingSegments::new(&directory));
        pending.start_cleanup();
        Ok(Some(Arc::new(Self {
            store: Store::new(directory.clone()),
            pending,
            directory,
            artifact_url: Url::parse(&format!("{origin}/actr/packages/artifact"))?,
            transfers: Arc::new(Semaphore::new(2)),
        })))
    }

    fn permit(&self) -> Result<OwnedSemaphorePermit, ApiError> {
        self.transfers.clone().try_acquire_owned().map_err(|_| {
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Package uploads are busy. Try again.",
            )
        })
    }

    async fn stage(
        &self,
        body: Body,
        limit: u64,
        length: Option<u64>,
    ) -> Result<(NamedTempFile, u64), ApiError> {
        if length.is_some_and(|length| length > limit) {
            return Err(error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Package upload exceeds its byte limit.",
            ));
        }
        let pending = Arc::clone(&self.pending);
        let mut allocated = length.unwrap_or(0);
        let temp = spawn_blocking(move || pending.start_stage(allocated))
            .await
            .map_err(internal)?
            .map_err(invalid_package)?;
        let mut file =
            tokio::fs::File::from_std(temp.as_file().try_clone().map_err(storage_error)?);
        let mut body = body.into_data_stream();
        let mut received = 0;
        let start = Instant::now();
        let mut idle_until = start + PACKAGE_TRANSFER_IDLE_TIMEOUT;
        let total_until = start + PACKAGE_TRANSFER_TIMEOUT;
        loop {
            let deadline = idle_until.min(total_until);
            if Instant::now() >= deadline {
                return Err(upload_timeout());
            }
            let chunk = timeout_at(deadline, body.next())
                .await
                .map_err(|_| upload_timeout())?;
            let Some(chunk) = chunk else { break };
            let chunk = chunk
                .map_err(|_| error(StatusCode::BAD_REQUEST, "Package upload was interrupted."))?;
            if chunk.is_empty() {
                continue;
            }
            idle_until = Instant::now() + PACKAGE_TRANSFER_IDLE_TIMEOUT;
            received += chunk.len() as u64;
            if received > limit {
                return Err(error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Package upload exceeds its byte limit.",
                ));
            }
            if received > allocated {
                // Chunked uploads reserve space as they grow. Batch adjacent
                // chunks without reserving the entire maximum archive size.
                allocated = received
                    .max(allocated.saturating_add(1024 * 1024))
                    .min(limit);
                let pending = Arc::clone(&self.pending);
                let reservation = temp.as_file().try_clone().map_err(storage_error)?;
                timeout_at(
                    total_until,
                    spawn_blocking(move || pending.grow_stage(&reservation, allocated)),
                )
                .await
                .map_err(|_| upload_timeout())?
                .map_err(internal)?
                .map_err(storage_error)?;
            }
            timeout_at(total_until, file.write_all(&chunk))
                .await
                .map_err(|_| upload_timeout())?
                .map_err(storage_error)?;
        }
        timeout_at(total_until, async {
            file.flush().await?;
            if received < allocated {
                file.set_len(received).await?;
            }
            Ok::<_, io::Error>(())
        })
        .await
        .map_err(|_| upload_timeout())?
        .map_err(storage_error)?;
        Ok((temp, received))
    }

    fn artifact_href(&self, digest: &str) -> String {
        let mut url = self.artifact_url.clone();
        url.query_pairs_mut().append_pair("sha256", digest);
        url.into()
    }

    fn receipt(&self, index: &Index) -> Json<Value> {
        Json(json!({
            "sha256": index.archive_sha256,
            "archive_bytes": index.archive_size,
            "href": self.artifact_href(&index.archive_sha256),
        }))
    }

    pub(super) async fn list_published(
        self: &Arc<Self>,
    ) -> Result<Vec<PublishedPackage>, ApiError> {
        let uploads = Arc::clone(self);
        spawn_blocking(move || {
            let entries = catalog::list(&uploads.directory, &uploads.store)?;
            Ok::<_, io::Error>(
                entries
                    .into_iter()
                    .map(|(sha256, entry)| PublishedPackage {
                        actor_type: entry.actor_type,
                        runtime: entry.runtime,
                        href: uploads.artifact_href(&sha256),
                        sha256,
                    })
                    .collect(),
            )
        })
        .await
        .map_err(internal)?
        .map_err(internal)
    }

    pub(super) async fn open_archive(
        &self,
        digest: String,
        size: u64,
    ) -> Result<Option<File>, ApiError> {
        let store = self.store.clone();
        spawn_blocking(move || {
            let index = match store.index(&digest) {
                Ok(index) => index,
                Err(PackError::IoError(error)) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            if index.archive_size != size {
                return Err(PackError::InvalidPackage(
                    "Stored package size has changed.".into(),
                ));
            }
            store.assemble_file(&index).map(Some)
        })
        .await
        .map_err(internal)?
        .map_err(internal)
    }

    pub(super) async fn publish_signed(
        self: &Arc<Self>,
        file: File,
        index: Index,
    ) -> Result<(), ApiError> {
        publish(Arc::clone(self), file, index, HeaderMap::new(), None)
            .await
            .map(|_| ())
    }
}

type ApiError = (StatusCode, Json<Value>);

fn error(status: StatusCode, message: impl Into<String>) -> ApiError {
    (status, Json(json!({ "error": message.into() })))
}

fn upload_timeout() -> ApiError {
    error(StatusCode::REQUEST_TIMEOUT, "Package upload timed out.")
}

fn internal(cause: impl std::fmt::Display) -> ApiError {
    tracing::error!(%cause, "Package upload failed");
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Package storage is unavailable.",
    )
}

fn invalid_package(cause: PackError) -> ApiError {
    match cause {
        PackError::IoError(cause) => storage_error(cause),
        _ => error(StatusCode::BAD_REQUEST, cause.to_string()),
    }
}

fn storage_error(cause: io::Error) -> ApiError {
    if cause.kind() == io::ErrorKind::StorageFull {
        return error(
            StatusCode::INSUFFICIENT_STORAGE,
            "Package store is out of space.",
        );
    }
    internal(cause)
}

fn uploads(state: &AdminApiState) -> Result<Arc<PackageUploads>, ApiError> {
    state.package_uploads.clone().ok_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Package uploads require a configured package store.",
        )
    })
}

fn check_index(index: &Index) -> Result<(), ApiError> {
    index
        .validate(&index.archive_sha256)
        .map_err(invalid_package)
}

async fn prepare(
    State(state): State<Arc<AdminApiState>>,
    Json(index): Json<Index>,
) -> Result<Json<Value>, ApiError> {
    check_index(&index)?;
    let uploads = uploads(&state)?;
    let permit = uploads.permit()?;
    let missing = spawn_blocking(move || {
        let _permit = permit;
        let _lock = uploads.pending.lock()?;
        uploads.pending.collect(None)?;
        let mut seen = BTreeSet::new();
        Ok::<_, io::Error>(
            index
                .segments
                .iter()
                .enumerate()
                .filter_map(|(position, segment)| {
                    (seen.insert(segment.sha256.as_str())
                        && uploads
                            .pending
                            .open(segment, &uploads.store)
                            .and_then(|file| copy_verified(segment, file, io::sink()))
                            .is_err())
                    .then_some(position)
                })
                .collect::<Vec<_>>(),
        )
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    Ok(Json(json!({ "segments": missing })))
}

async fn upload_blob(
    State(state): State<Arc<AdminApiState>>,
    Path(digest): Path<String>,
    headers: HeaderMap,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    if !valid_digest(&digest) {
        return Err(error(StatusCode::BAD_REQUEST, "Invalid segment digest."));
    }
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|size| *size > 0)
        .ok_or_else(|| {
            error(
                StatusCode::LENGTH_REQUIRED,
                "A positive segment Content-Length is required.",
            )
        })?;
    if length > MAX_ARCHIVE_BYTES {
        return Err(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Package segment exceeds 1 GiB.",
        ));
    }
    let uploads = uploads(&state)?;
    let permit = uploads.permit()?;
    let (temp, size) = uploads
        .stage(request.into_body(), length, Some(length))
        .await?;
    if size != length {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Package segment is truncated.",
        ));
    }
    spawn_blocking(move || {
        let _permit = permit;
        let segment = Segment {
            offset: 0,
            length,
            sha256: digest,
        };
        uploads.pending.cache(&segment, temp)
    })
    .await
    .map_err(internal)?
    .map_err(invalid_package)?;
    Ok(Json(json!({ "stored": true })))
}

async fn publisher_key(
    manifest: &ActrPackageManifest,
    headers: &HeaderMap,
) -> Result<VerifyingKey, ApiError> {
    if let Some(value) = headers.get("x-actr-publisher-key") {
        let key = value
            .to_str()
            .ok()
            .and_then(|value| hex::decode(value).ok())
            .and_then(|raw| <[u8; 32]>::try_from(raw).ok())
            .and_then(|raw| VerifyingKey::from_bytes(&raw).ok());
        return key.ok_or_else(|| error(StatusCode::BAD_REQUEST, "Invalid Publisher public key."));
    }
    let manager = PublisherRegistryManager::new(get_database().get_pool().clone());
    let trusted = match manager
        .package_signing_key(&manifest.actr.publisher, &manifest.signature.key_id)
        .await
    {
        Ok(PackageSigningKey::Trusted(info)) => info,
        _ => {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "Package must use a trusted Publisher key.",
            ));
        }
    };
    let raw: [u8; 32] = STANDARD
        .decode(trusted.public_key)
        .map_err(internal)?
        .try_into()
        .map_err(|_| internal("invalid stored Publisher key length"))?;
    VerifyingKey::from_bytes(&raw).map_err(internal)
}

fn verify(
    file: &mut File,
    manifest: &ActrPackageManifest,
    key: &VerifyingKey,
    index: &Index,
    directory: &std::path::Path,
) -> Result<(), PackError> {
    file.rewind()?;
    if manifest.workload.profile == CONTAINER_PROFILE {
        let limits = OciLimits {
            archive_bytes: MAX_ARCHIVE_BYTES,
            ..OciLimits::default()
        };
        let verified = OciArchive::snapshot(file, limits)?.verify(key, Some(directory))?;
        if hex::encode(verified.archive_digest()) != index.archive_sha256 {
            return Err(PackError::InvalidPackage(
                "Package digest changed during verification.".into(),
            ));
        }
    } else {
        let limit = MAX_ARCHIVE_BYTES as usize;
        let verified = verify_actr_package_file(file, key, limit)?;
        verified.manifest.validate_workload_payload_with(|path| {
            verified
                .manifest
                .read_declared_file_from(&*file, path, limit)
        })?;
    }
    Ok(())
}

async fn publish(
    uploads: Arc<PackageUploads>,
    mut file: File,
    index: Index,
    headers: HeaderMap,
    permit: Option<OwnedSemaphorePermit>,
) -> Result<Json<Value>, ApiError> {
    let manifest = read_actr_package_file_manifest(&file).map_err(invalid_package)?;
    let key = publisher_key(&manifest, &headers).await?;
    spawn_blocking(move || {
        let _permit = permit;
        verify(&mut file, &manifest, &key, &index, &uploads.directory)?;
        // A listing becomes visible when the Store publishes the archive's
        // index. Record metadata first so that no commit can omit the entry.
        catalog::register(
            &uploads.directory,
            &index.archive_sha256,
            &catalog::Entry::from(&manifest),
        )?;
        uploads.pending.publish(&uploads.store, &index, &mut file)?;
        Ok::<_, PackError>(uploads.receipt(&index))
    })
    .await
    .map_err(internal)?
    .map_err(invalid_package)
}

async fn upload(
    State(state): State<Arc<AdminApiState>>,
    headers: HeaderMap,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    let uploads = uploads(&state)?;
    let permit = uploads.permit()?;
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok());
    let (stage, _) = uploads
        .stage(request.into_body(), MAX_ARCHIVE_BYTES, length)
        .await?;
    let (file, index, permit) = spawn_blocking(move || {
        let mut file = stage.into_file();
        let index = Index::from_package(&mut file)?;
        Ok::<_, PackError>((file, index, permit))
    })
    .await
    .map_err(internal)?
    .map_err(invalid_package)?;
    publish(uploads, file, index, headers, Some(permit)).await
}

async fn commit(
    State(state): State<Arc<AdminApiState>>,
    headers: HeaderMap,
    Json(index): Json<Index>,
) -> Result<Json<Value>, ApiError> {
    check_index(&index)?;
    let uploads = uploads(&state)?;
    let permit = uploads.permit()?;
    let store = uploads.store.clone();
    let directory = uploads.directory.clone();
    let pending = uploads.pending.clone();
    let (file, index, permit) = spawn_blocking(move || {
        let _lock = pending.lock()?;
        pending.recover()?;
        pending.collect(None)?;
        let mut file = tempfile::tempfile_in(directory)?;
        let protected = index
            .segments
            .iter()
            .map(|segment| segment.sha256.as_str())
            .collect();
        pending.allocate(&file, index.archive_size, &protected)?;
        Store::assemble_from(&index, &mut file, |segment| pending.open(segment, &store))?;
        Ok::<_, PackError>((file, index, permit))
    })
    .await
    .map_err(internal)?
    .map_err(|cause| {
        if matches!(&cause, PackError::IoError(error) if error.kind() == io::ErrorKind::NotFound) {
            error(
                StatusCode::CONFLICT,
                "Upload segments are missing or expired. Retry publication.",
            )
        } else {
            invalid_package(cause)
        }
    })?;
    publish(uploads, file, index, headers, Some(permit)).await
}

pub(super) fn routes() -> Router<Arc<AdminApiState>> {
    Router::new()
        .route("/admin/api/packages", post(upload))
        .route("/admin/api/packages/prepare", post(prepare))
        .route("/admin/api/packages/blobs/{digest}", put(upload_blob))
        .route("/admin/api/packages/commit", post(commit))
        .layer(DefaultBodyLimit::max(MAX_INDEX_BYTES as usize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use futures::stream;

    fn fixture() -> (tempfile::TempDir, PackageUploads) {
        let directory = tempfile::tempdir().unwrap();
        let uploads = PackageUploads {
            directory: directory.path().to_owned(),
            store: Store::new(directory.path()),
            pending: Arc::new(PendingSegments::new(directory.path())),
            artifact_url: Url::parse("https://packages.example/actr/packages/artifact").unwrap(),
            transfers: Arc::new(Semaphore::new(1)),
        };
        (directory, uploads)
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_upload_times_out_and_releases_its_permit_and_stage() {
        let (directory, uploads) = fixture();
        let stalled = Body::from_stream(
            stream::iter([Ok::<_, io::Error>(Bytes::from_static(b"partial"))])
                .chain(stream::pending()),
        );
        let result = {
            let _permit = uploads.permit().unwrap();
            assert!(uploads.permit().is_err());
            uploads.stage(stalled, 100, Some(100)).await
        };

        assert_eq!(result.unwrap_err().0, StatusCode::REQUEST_TIMEOUT);
        assert!(uploads.permit().is_ok());
        assert!(
            std::fs::read_dir(directory.path().join("pending/incoming"))
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn upload_progress_refreshes_the_idle_deadline() {
        let (_directory, uploads) = fixture();
        let body = Body::from_stream(stream::iter(*b"abc").then(|byte| async move {
            tokio::time::sleep(PACKAGE_TRANSFER_IDLE_TIMEOUT / 2).await;
            Ok::<_, io::Error>(Bytes::copy_from_slice(&[byte]))
        }));
        let _permit = uploads.permit().unwrap();
        let (mut staged, size) = uploads.stage(body, 3, Some(3)).await.unwrap();
        staged.as_file_mut().rewind().unwrap();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(staged.as_file_mut(), &mut bytes).unwrap();
        assert_eq!(size, 3);
        assert_eq!(bytes, b"abc");
    }
}
