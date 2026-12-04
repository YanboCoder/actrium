//! Content-addressed `.actr` artifact hosting for Loran.
//!
//! This component is a plain static download service. Each configured `.actr`
//! file is served by its SHA-256 digest, so a Realm Profile `package.href` may
//! point at it. It does not resolve URI targets and is not advertised in the
//! authority descriptor.

use actr_pack::oci::delta::{Index, MAX_ARCHIVE_BYTES, Store, copy_verified};
use actr_pack::oci::{CONTAINER_PROFILE, OciArchive, OciLimits};
use actr_pack::{read_actr_package_file_manifest, verify_actr_package_file};
use axum::{
    Json, Router,
    body::Body,
    extract::{Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::VerifyingKey;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek, Write},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use thiserror::Error;
use url::Url;

mod download;

/// Maximum interval without progress on an active package transfer.
pub const PACKAGE_TRANSFER_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum elapsed time for an active package transfer.
pub const PACKAGE_TRANSFER_TIMEOUT: Duration = Duration::from_secs(30 * 60);

// Keep the snapshot bound even if a client disconnects during verification.
const MAX_CONCURRENT_DOWNLOADS: usize = 4;

#[derive(Error, Debug)]
pub enum PackageDistributorError {
    #[error("package endpoint must be an absolute HTTP(S) URL: {0}")]
    InvalidEndpoint(String),
    #[error(
        "package artifact must be an absolute .actr path containing a signed actr-package/2 archive up to 1 GiB: {0}"
    )]
    InvalidArtifact(String),
}

#[derive(Debug, Clone)]
pub struct PackageDistributor {
    artifact_endpoint: Url,
    /// Configured artifacts keyed by their lowercase hex SHA-256 digest.
    artifacts: Arc<HashMap<String, Artifact>>,
    store: Option<Store>,
    downloads: Arc<tokio::sync::Semaphore>,
}

#[derive(Debug, Clone)]
struct Artifact {
    path: PathBuf,
    size: u64,
}

fn copy_and_hash(input: File, size: u64, mut output: impl Write) -> io::Result<Option<String>> {
    let mut input = input.take(size.saturating_add(1));
    let mut hash = Sha256::new();
    let mut remaining = size;
    let mut buffer = [0; 64 * 1024];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let Some(next) = remaining.checked_sub(read as u64) else {
            return Ok(None);
        };
        remaining = next;
        hash.update(&buffer[..read]);
        output.write_all(&buffer[..read])?;
    }
    Ok((remaining == 0).then(|| hex::encode(hash.finalize())))
}

fn verify_artifact(mut file: File, size: u64, key: &str) -> Option<String> {
    let raw: [u8; 32] = STANDARD.decode(key).ok()?.try_into().ok()?;
    let key = VerifyingKey::from_bytes(&raw).ok()?;
    let manifest = read_actr_package_file_manifest(&file).ok()?;
    file.rewind().ok()?;
    if manifest.workload.profile == CONTAINER_PROFILE {
        let limits = OciLimits {
            archive_bytes: size,
            ..OciLimits::default()
        };
        let verified = OciArchive::snapshot(file, limits)
            .ok()?
            .verify(&key, None)
            .ok()?;
        return Some(hex::encode(verified.archive_digest()));
    }

    let mut snapshot = tempfile::tempfile().ok()?;
    let digest = copy_and_hash(file, size, &mut snapshot).ok()??;
    snapshot.rewind().ok()?;
    verify_actr_package_file(&snapshot, &key, MAX_ARCHIVE_BYTES as usize).ok()?;
    Some(digest)
}

#[derive(Debug)]
enum PackageHttpError {
    NotFound,
    Unavailable(String),
}

impl IntoResponse for PackageHttpError {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                "artifact-not-found",
                "artifact not found".to_string(),
            ),
            Self::Unavailable(message) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "artifact-unavailable",
                message,
            ),
        };
        (
            status,
            Json(serde_json::json!({ "error": code, "message": message })),
        )
            .into_response()
    }
}

#[derive(Debug, Deserialize)]
struct ArtifactQuery {
    sha256: String,
}

impl PackageDistributor {
    pub fn new<'a>(
        endpoint: Url,
        artifacts: impl IntoIterator<Item = (PathBuf, &'a str)>,
    ) -> Result<Self, PackageDistributorError> {
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.cannot_be_a_base()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(PackageDistributorError::InvalidEndpoint(
                endpoint.to_string(),
            ));
        }
        let mut artifact_endpoint = endpoint.clone();
        artifact_endpoint.set_path(&format!(
            "{}/artifact",
            endpoint.path().trim_end_matches('/')
        ));

        let mut indexed = HashMap::new();
        for (path, key) in artifacts {
            let invalid = || PackageDistributorError::InvalidArtifact(path.display().to_string());
            if path.extension().and_then(|value| value.to_str()) != Some("actr")
                || !path.is_absolute()
            {
                return Err(invalid());
            }
            let file = File::open(&path).map_err(|_| invalid())?;
            let metadata = file.metadata().map_err(|_| invalid())?;
            let size = metadata.len();
            if !metadata.is_file() || !(1..=MAX_ARCHIVE_BYTES).contains(&size) {
                return Err(invalid());
            }
            let digest = verify_artifact(file, size, key).ok_or_else(invalid)?;
            indexed.insert(digest, Artifact { path, size });
        }

        Ok(Self {
            artifact_endpoint,
            artifacts: Arc::new(indexed),
            store: None,
            downloads: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DOWNLOADS)),
        })
    }

    pub fn with_store(mut self, directory: PathBuf) -> Self {
        self.store = Some(Store::new(directory));
        self
    }

    /// Download URLs of all hosted artifacts, each suitable for a Realm
    /// Profile `package.href`.
    pub fn artifact_hrefs(&self) -> impl Iterator<Item = Url> + '_ {
        self.artifacts.keys().map(|sha256| {
            let mut href = self.artifact_endpoint.clone();
            href.query_pairs_mut().append_pair("sha256", sha256);
            href
        })
    }

    pub fn router(self) -> Router {
        let state = Arc::new(self);
        Router::new()
            .route("/artifact", get(get_artifact))
            .route("/artifact/index", get(get_index))
            .route("/artifact/segment", get(get_segment))
            .with_state(state)
    }
}

async fn get_artifact(
    State(state): State<Arc<PackageDistributor>>,
    Query(query): Query<ArtifactQuery>,
) -> Result<Response, PackageHttpError> {
    let Some(artifact) = state.artifacts.get(&query.sha256).cloned() else {
        let (store, index) = lookup_index(&state, &query.sha256).await?;
        let size = index.archive_size;
        let permit = download_permit(&state).await?;
        let (file, permit) = tokio::task::spawn_blocking(move || {
            store.assemble_file(&index).map(|file| (file, permit))
        })
        .await
        .map_err(unavailable)?
        .map_err(unavailable)?;
        return response(file, size, &query.sha256, "application/zip", permit);
    };
    let digest = query.sha256;
    let expected = digest.clone();
    let size = artifact.size;
    let permit = download_permit(&state).await?;
    // Verify the exact bytes served without retaining the entire archive in memory.
    let (file, permit) = tokio::task::spawn_blocking(move || {
        let source = File::open(artifact.path)?;
        if source.metadata()?.len() != size {
            return Ok(None);
        }
        let mut snapshot = tempfile::tempfile()?;
        if copy_and_hash(source, size, &mut snapshot)?.as_deref() != Some(expected.as_str()) {
            return Ok(None);
        }
        snapshot.rewind()?;
        Ok::<_, io::Error>(Some((snapshot, permit)))
    })
    .await
    .map_err(unavailable)?
    .map_err(unavailable)?
    .ok_or(PackageHttpError::NotFound)?;

    response(file, size, &digest, "application/zip", permit)
}

async fn download_permit(
    state: &PackageDistributor,
) -> Result<tokio::sync::OwnedSemaphorePermit, PackageHttpError> {
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        state.downloads.clone().acquire_owned(),
    )
    .await
    .map_err(|_| PackageHttpError::Unavailable("package downloads are busy; retry later".into()))?
    .map_err(|_| PackageHttpError::Unavailable("package distributor is unavailable".into()))
}

fn unavailable(error: impl std::fmt::Display) -> PackageHttpError {
    PackageHttpError::Unavailable(error.to_string())
}

async fn lookup_index(
    state: &PackageDistributor,
    digest: &str,
) -> Result<(Store, Index), PackageHttpError> {
    let store = state.store.clone().ok_or(PackageHttpError::NotFound)?;
    let wanted = digest.to_owned();
    let index = tokio::task::spawn_blocking({
        let store = store.clone();
        move || store.index(&wanted)
    })
    .await
    .map_err(unavailable)?
    .map_err(|_| PackageHttpError::NotFound)?;
    Ok((store, index))
}

async fn get_index(
    State(state): State<Arc<PackageDistributor>>,
    Query(query): Query<ArtifactQuery>,
) -> Result<Json<Index>, PackageHttpError> {
    let (_, index) = lookup_index(&state, &query.sha256).await?;
    Ok(Json(index))
}

#[derive(Deserialize)]
struct SegmentQuery {
    sha256: String,
    segment: String,
}

async fn get_segment(
    State(state): State<Arc<PackageDistributor>>,
    Query(query): Query<SegmentQuery>,
) -> Result<Response, PackageHttpError> {
    let (store, index) = lookup_index(&state, &query.sha256).await?;
    let segment = index
        .segments
        .into_iter()
        .find(|segment| segment.sha256 == query.segment)
        .ok_or(PackageHttpError::NotFound)?;
    let size = segment.length;
    let permit = download_permit(&state).await?;
    let (file, permit) = tokio::task::spawn_blocking(move || {
        let mut snapshot = tempfile::tempfile()?;
        copy_verified(&segment, store.open_blob(&segment)?, &mut snapshot)?;
        snapshot.rewind()?;
        Ok::<_, actr_pack::PackError>((snapshot, permit))
    })
    .await
    .map_err(unavailable)?
    .map_err(unavailable)?;
    response(
        file,
        size,
        &query.segment,
        "application/octet-stream",
        permit,
    )
}

fn response(
    file: File,
    size: u64,
    digest: &str,
    media_type: &'static str,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<Response, PackageHttpError> {
    let mut response = Response::new(Body::from_stream(download::Download::new(file, permit)));
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    response.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"sha256:{digest}\""))
            .map_err(|error| PackageHttpError::Unavailable(error.to_string()))?,
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::to_bytes, http::Request};
    use tower::ServiceExt;

    fn signed_package(key: &ed25519_dalek::SigningKey) -> Vec<u8> {
        let manifest = actr_pack::ActrPackageManifest::from_toml(include_str!(
            "../../actr-pack/tests/fixtures/registration-v2.toml"
        ))
        .unwrap();
        let entry = manifest.workload.entry.clone();
        actr_pack::pack_actr_package(&actr_pack::ActrPackOptions {
            manifest,
            payloads: [(entry, b"test workload".to_vec())].into(),
            signing_key: key.clone(),
        })
        .unwrap()
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PackageDistributor, Vec<u8>) {
        let directory = tempfile::tempdir().unwrap();
        let artifact = directory.path().join("echo.actr");
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let publisher = STANDARD.encode(key.verifying_key().to_bytes());
        let bytes = signed_package(&key);
        std::fs::write(&artifact, &bytes).unwrap();
        let distributor = PackageDistributor::new(
            Url::parse("https://packages.example/actr/packages").unwrap(),
            [(artifact.clone(), publisher.as_str())],
        )
        .unwrap();
        (directory, artifact, distributor, bytes)
    }

    #[tokio::test]
    async fn serves_artifact_by_digest() {
        let (_directory, artifact, distributor, bytes) = fixture();
        let sha256 = hex::encode(Sha256::digest(&bytes));
        let hrefs = distributor.artifact_hrefs().collect::<Vec<_>>();
        assert_eq!(hrefs.len(), 1);
        let href = &hrefs[0];
        assert_eq!(
            href.as_str(),
            format!("https://packages.example/actr/packages/artifact?sha256={sha256}")
        );
        let request_uri = href[url::Position::BeforePath..].to_string();
        let app = Router::new().nest("/actr/packages", distributor.router());

        let response = app
            .clone()
            .oneshot(Request::get(request_uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/zip");
        assert_eq!(
            response.headers()[header::ETAG],
            format!("\"sha256:{sha256}\"").as_str()
        );
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            bytes.len().to_string().as_str()
        );
        std::fs::write(artifact, b"replaced actr package").unwrap();
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        assert_eq!(body.as_ref(), bytes);

        let response = app
            .oneshot(
                Request::get("/actr/packages/artifact?sha256=wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn does_not_serve_changed_bytes_under_old_digest() {
        let (_directory, artifact, distributor, bytes) = fixture();
        let sha256 = hex::encode(Sha256::digest(&bytes));
        std::fs::write(&artifact, b"replaced actr package").unwrap();

        let response = distributor
            .router()
            .oneshot(
                Request::get(format!("/artifact?sha256={sha256}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn serves_a_published_index_and_only_its_segments() {
        use actr_pack::oci::delta::Segment;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let bytes = b"metadata-model";
        let index = Index {
            version: 1,
            archive_size: bytes.len() as u64,
            archive_sha256: hex::encode(Sha256::digest(bytes)),
            segments: vec![
                Segment {
                    offset: 0,
                    length: 9,
                    sha256: hex::encode(Sha256::digest(b"metadata-")),
                },
                Segment {
                    offset: 9,
                    length: 5,
                    sha256: hex::encode(Sha256::digest(b"model")),
                },
            ],
        };
        for segment in &index.segments {
            let start = segment.offset as usize;
            let end = start + segment.length as usize;
            store.cache_segment(segment, &bytes[start..end]).unwrap();
        }
        store.publish(&index).unwrap();
        let app = PackageDistributor::new(
            Url::parse("https://packages.example/actr/packages").unwrap(),
            [],
        )
        .unwrap()
        .with_store(dir.path().to_owned())
        .router();
        let request = |suffix: &str| {
            let mut uri = format!("/artifact{suffix}");
            if uri.contains('?') {
                uri.push('&');
            } else {
                uri.push('?');
            }
            uri.push_str(&format!("sha256={}", index.archive_sha256));
            Request::get(uri).body(Body::empty()).unwrap()
        };
        let get = |suffix| app.clone().oneshot(request(suffix));
        let response = get("/index").await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Index>(&to_bytes(response.into_body(), 4096).await.unwrap())
                .unwrap(),
            index
        );
        let part = format!("/segment?segment={}", index.segments[1].sha256);
        let response = get(&part).await.unwrap();
        assert_eq!(
            to_bytes(response.into_body(), 4096).await.unwrap().as_ref(),
            b"model"
        );
        let response = get("").await.unwrap();
        assert_eq!(
            to_bytes(response.into_body(), 4096).await.unwrap().as_ref(),
            bytes
        );
        assert_eq!(
            get("/segment?segment=wrong").await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn bounds_active_snapshots_until_responses_are_dropped() {
        let (_directory, _artifact, distributor, bytes) = fixture();
        let sha256 = hex::encode(Sha256::digest(&bytes));
        let app = distributor.router();
        let request = || {
            Request::get(format!("/artifact?sha256={sha256}"))
                .body(Body::empty())
                .unwrap()
        };
        let mut responses = Vec::new();
        for _ in 0..MAX_CONCURRENT_DOWNLOADS {
            let response = app.clone().oneshot(request()).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            responses.push(response);
        }
        let mut waiting = Box::pin(app.clone().oneshot(request()));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        responses.pop();
        let response = waiting.await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unpolled_download_times_out_and_releases_its_permit() {
        let permits = Arc::new(tokio::sync::Semaphore::new(1));
        let permit = Arc::clone(&permits).try_acquire_owned().unwrap();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"package").unwrap();
        file.rewind().unwrap();
        let response = response(file, 7, &"0".repeat(64), "application/zip", permit).unwrap();
        assert_eq!(permits.available_permits(), 0);

        // Hold the body without polling it, as HTTP does under backpressure.
        tokio::time::advance(PACKAGE_TRANSFER_IDLE_TIMEOUT).await;
        let permit = tokio::time::timeout(Duration::from_secs(1), permits.acquire())
            .await
            .expect("stalled download did not release its permit")
            .unwrap();
        let error = to_bytes(response.into_body(), 4096).await.unwrap_err();
        assert!(
            std::error::Error::source(&error)
                .unwrap()
                .to_string()
                .contains("Package download timed out")
        );
        drop(permit);
    }

    #[test]
    fn rejects_a_signature_from_a_different_publisher_key() {
        let (directory, artifact, _, _) = fixture();
        let wrong = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
        let wrong = STANDARD.encode(wrong.verifying_key().to_bytes());
        assert!(
            PackageDistributor::new(
                Url::parse("https://packages.example/actr/packages").unwrap(),
                [(artifact, wrong.as_str())],
            )
            .is_err()
        );
        drop(directory);
    }

    #[test]
    fn rejects_invalid_artifacts_and_ambiguous_endpoints() {
        let directory = tempfile::tempdir().unwrap();
        let artifact = directory.path().join("echo.actr");
        std::fs::write(&artifact, b"package").unwrap();
        let empty = directory.path().join("empty.actr");
        std::fs::write(&empty, b"").unwrap();
        let oversized = directory.path().join("oversized.actr");
        File::create(&oversized)
            .unwrap()
            .set_len(MAX_ARCHIVE_BYTES + 1)
            .unwrap();
        let wrong_extension = directory.path().join("echo.zip");
        std::fs::write(&wrong_extension, b"package").unwrap();

        let result = PackageDistributor::new(
            Url::parse("https://packages.example/actr/packages?tenant=x").unwrap(),
            [(artifact.clone(), "")],
        );
        assert!(matches!(
            result,
            Err(PackageDistributorError::InvalidEndpoint(_))
        ));

        for path in [
            artifact,
            empty,
            oversized,
            wrong_extension,
            directory.path().join("missing.actr"),
            PathBuf::from("relative/echo.actr"),
        ] {
            let result = PackageDistributor::new(
                Url::parse("https://packages.example/actr/packages").unwrap(),
                [(path, "")],
            );
            assert!(matches!(
                result,
                Err(PackageDistributorError::InvalidArtifact(_))
            ));
        }
    }
}
