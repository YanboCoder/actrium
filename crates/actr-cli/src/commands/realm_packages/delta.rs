use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use actr_pack::oci::delta::{
    Index, MAX_INDEX_BYTES, Segment, Store, copy_verified, layers, valid_digest,
};
use anyhow::{Context, Result, ensure};
use url::Url;

use super::{PACKAGE_DOWNLOAD_TIMEOUT, download, download_response};

pub(super) async fn fetch(
    address: &str,
    expected: &str,
    output: &mut File,
    directory: &Path,
    limit: u64,
) -> Result<Option<()>> {
    let url = Url::parse(address)?;
    if !url.path().ends_with("/actr/packages/artifact") {
        return Ok(None);
    }
    let Some((_, digest)) = url.query_pairs().find(|(name, _)| name == "sha256") else {
        return Ok(None);
    };
    ensure!(
        valid_digest(&digest) && digest == expected,
        "delta URL does not name the selected archive"
    );
    let store = std::env::var_os("ACTR_PACKAGE_CACHE")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".actr/cache/packages")));
    let Some(store) = store else { return Ok(None) };
    let store = Store::new(store);
    fetch_using(
        &url,
        &digest,
        output,
        directory,
        limit,
        &store,
        (&download_index, &download_segment),
    )
    .await?;
    Ok(Some(()))
}

async fn fetch_using(
    url: &Url,
    digest: &str,
    output: &mut File,
    directory: &Path,
    limit: u64,
    store: &Store,
    downloads: (
        &impl AsyncFn(&str) -> Result<Vec<u8>>,
        &impl AsyncFn(&str, &Segment, &Store) -> Result<()>,
    ),
) -> Result<()> {
    let (get_index, get_segment) = downloads;
    let index = match store.index(digest) {
        Ok(index) => index,
        Err(_) => {
            let index_url = endpoint(url, "index");
            let bytes = get_index(index_url.as_str()).await?;
            Index::parse(&bytes, digest)?
        }
    };
    ensure!(
        index.archive_size <= limit,
        "delta archive exceeds download limit"
    );

    let previous = reusable_layers(directory);
    let mut transferred = 0;
    let mut reused = 0;
    let mut segment_url = endpoint(url, "segment");
    for segment in &index.segments {
        if cached(store, segment) {
            reused += segment.length;
            continue;
        }
        if let Some((path, offset)) = previous.get(&segment.sha256)
            && reuse(store, segment, path, *offset).is_ok()
        {
            reused += segment.length;
            continue;
        }

        segment_url
            .query_pairs_mut()
            .clear()
            .extend_pairs(url.query_pairs().filter(|(name, _)| name != "segment"))
            .append_pair("segment", &segment.sha256);
        get_segment(segment_url.as_str(), segment, store).await?;
        transferred += segment.length;
    }
    store.assemble(&index, output)?;
    store.publish(&index)?;
    tracing::info!(archive = %digest, transferred_bytes = transferred, reused_bytes = reused, "assembled delta archive");
    Ok(())
}

async fn download_index(address: &str) -> Result<Vec<u8>> {
    download(address, MAX_INDEX_BYTES as usize).await
}

async fn download_segment(address: &str, segment: &Segment, store: &Store) -> Result<()> {
    let mut response = download_response(address, segment.length, PACKAGE_DOWNLOAD_TIMEOUT).await?;
    let mut buffer = tempfile::tempfile()?;
    let mut remaining = segment.length;
    while let Some(chunk) = response.chunk().await? {
        remaining = remaining
            .checked_sub(chunk.len() as u64)
            .context("delta segment exceeds its declared size")?;
        buffer.write_all(&chunk)?;
    }
    ensure!(remaining == 0, "delta segment is truncated");
    buffer.rewind()?;
    store.cache_segment(segment, buffer)?;
    Ok(())
}

fn endpoint(url: &Url, entry: &str) -> Url {
    let mut child = url.clone();
    child.set_path(&format!("{}/{entry}", url.path()));
    child
}

fn cached(store: &Store, segment: &Segment) -> bool {
    store
        .open_blob(segment)
        .and_then(|file| copy_verified(segment, file, std::io::sink()))
        .is_ok()
}

fn reusable_layers(directory: &Path) -> BTreeMap<String, (PathBuf, u64)> {
    let mut found = BTreeMap::new();
    let Ok(entries) = fs::read_dir(directory) else {
        return found;
    };
    for entry in entries.flatten().take(128) {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("actr") {
            continue;
        }
        let Ok(mut file) = File::open(&path) else {
            continue;
        };
        if let Ok(segments) = layers(&mut file) {
            for segment in segments {
                found
                    .entry(segment.sha256)
                    .or_insert_with(|| (path.clone(), segment.offset));
            }
        }
    }
    found
}

fn reuse(store: &Store, segment: &Segment, path: &Path, offset: u64) -> Result<()> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    store.cache_segment(segment, file.take(segment.length))?;
    Ok(())
}

#[cfg(test)]
#[path = "delta_tests.rs"]
mod tests;
