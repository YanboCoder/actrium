use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use loran_packages::PackageDistributor;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

#[tokio::test]
async fn download_reuses_cached_layer_and_fetches_only_missing_content() {
    let dir = tempfile::tempdir().unwrap();
    let server_store = Store::new(dir.path().join("server"));
    let client_store = Store::new(dir.path().join("client"));
    let header = b"new archive metadata";
    let model = vec![42_u8; 128 * 1024];
    let mut archive = header.to_vec();
    archive.extend_from_slice(&model);
    let segment = |offset: u64, bytes: &[u8]| Segment {
        offset,
        length: bytes.len() as u64,
        sha256: hex::encode(Sha256::digest(bytes)),
    };
    let index = Index {
        version: 1,
        archive_sha256: hex::encode(Sha256::digest(&archive)),
        archive_size: archive.len() as u64,
        segments: vec![segment(0, header), segment(header.len() as u64, &model)],
    };
    server_store
        .cache_segment(&index.segments[0], header.as_slice())
        .unwrap();
    server_store
        .cache_segment(&index.segments[1], model.as_slice())
        .unwrap();
    server_store.publish(&index).unwrap();
    client_store
        .cache_segment(&index.segments[1], model.as_slice())
        .unwrap();
    let app = PackageDistributor::new(
        Url::parse("https://packages.example/actr/packages").unwrap(),
        [],
    )
    .unwrap()
    .with_store(dir.path().join("server"))
    .router();
    let downloaded = AtomicUsize::new(0);
    let get_index = async |address: &str| -> Result<Vec<u8>> {
        let url = Url::parse(address)?;
        assert!(
            url.query_pairs()
                .any(|(key, value)| key == "route" && value == "mirror")
        );
        let path = url
            .path()
            .strip_prefix("/actr/packages")
            .context("package route")?;
        let uri = format!("{path}?{}", url.query().context("package query")?);
        let response = app
            .clone()
            .oneshot(Request::get(uri).body(Body::empty())?)
            .await?;
        ensure!(response.status() == StatusCode::OK, "index request failed");
        Ok(to_bytes(response.into_body(), MAX_INDEX_BYTES as usize)
            .await?
            .to_vec())
    };
    let get_segment = async |address: &str, part: &Segment, store: &Store| -> Result<()> {
        let url = Url::parse(address)?;
        assert!(
            url.query_pairs()
                .any(|(key, value)| key == "route" && value == "mirror")
        );
        assert_eq!(
            url.query_pairs()
                .filter(|(key, _)| key == "segment")
                .count(),
            1
        );
        let path = url
            .path()
            .strip_prefix("/actr/packages")
            .context("package route")?;
        let uri = format!("{path}?{}", url.query().context("package query")?);
        let response = app
            .clone()
            .oneshot(Request::get(uri).body(Body::empty())?)
            .await?;
        ensure!(
            response.status() == StatusCode::OK,
            "segment request failed"
        );
        let bytes = to_bytes(response.into_body(), part.length as usize).await?;
        downloaded.fetch_add(bytes.len(), Ordering::SeqCst);
        store.cache_segment(part, bytes.as_ref())?;
        Ok(())
    };
    let address = Url::parse(&format!(
        "https://packages.example/actr/packages/artifact?sha256={}&route=mirror&segment=unused",
        index.archive_sha256,
    ))
    .unwrap();
    let mut output = tempfile::tempfile().unwrap();
    fetch_using(
        &address,
        &index.archive_sha256,
        &mut output,
        dir.path(),
        1024 * 1024,
        &client_store,
        (&get_index, &get_segment),
    )
    .await
    .unwrap();
    output.rewind().unwrap();
    let mut actual = Vec::new();
    output.read_to_end(&mut actual).unwrap();
    assert_eq!(actual, archive);
    assert_eq!(downloaded.load(Ordering::SeqCst), header.len());
    assert_eq!(client_store.index(&index.archive_sha256).unwrap(), index);
}
