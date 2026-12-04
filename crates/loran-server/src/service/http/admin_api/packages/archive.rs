//! File-backed signing snapshots and signed archives awaiting publication.

use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
};

use actr_pack::{PackError, oci::delta::Index};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempDir};
use tokio::task::spawn_blocking;
use zip::{CompressionMethod, DateTime, ZipWriter, write::SimpleFileOptions};

use super::{
    ApiError, internal,
    upload::{Candidate, MAX_REQUEST_BYTES},
};

const MAX_ARCHIVE_BYTES: u64 = MAX_REQUEST_BYTES as u64;
fn stored() -> SimpleFileOptions {
    SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .last_modified_time(DateTime::default())
}

pub(super) fn staged_path(directory: &Path, digest: &str) -> PathBuf {
    directory.join(format!("staged-{digest}.zip"))
}

pub(super) fn package_path(directory: &Path, digest: &str) -> PathBuf {
    directory.join(format!("{digest}.actr"))
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn hash_archive(file: &mut File) -> io::Result<String> {
    file.rewind()?;
    let mut digest = Sha256::new();
    let size = io::copy(&mut file.take(MAX_ARCHIVE_BYTES + 1), &mut digest)?;
    if size > MAX_ARCHIVE_BYTES {
        return Err(invalid_data("The package archive exceeds its byte limit."));
    }
    Ok(hex::encode(digest.finalize()))
}

/// Seal the reviewed bytes and files together while the verified upload is
/// still in its private temporary directory.
pub(super) async fn stage(
    directory: PathBuf,
    candidate: Candidate,
    upload: TempDir,
) -> Result<(Candidate, String), ApiError> {
    spawn_blocking(move || {
        std::fs::create_dir_all(&directory)?;
        let mut file = NamedTempFile::new_in(&directory)?;
        let mut archive = ZipWriter::new(file.as_file_mut());
        archive.start_file("manifest.toml", stored())?;
        archive.write_all(&candidate.document)?;
        let mut buffer = [0u8; 64 * 1024];
        for entry in &candidate.manifest.files {
            archive.start_file(
                &entry.path,
                stored().large_file(entry.size >= u32::MAX as u64),
            )?;
            let mut source = File::open(upload.path().join(&entry.path))?.take(entry.size + 1);
            let mut received = 0u64;
            let mut digest = Sha256::new();
            loop {
                let bytes = source.read(&mut buffer)?;
                if bytes == 0 {
                    break;
                }
                received += bytes as u64;
                digest.update(&buffer[..bytes]);
                archive.write_all(&buffer[..bytes])?;
            }
            if received != entry.size
                || !hex::encode(digest.finalize()).eq_ignore_ascii_case(&entry.sha256)
            {
                return Err(invalid_data(
                    "A verified payload file changed while staging.",
                ));
            }
        }
        archive.finish()?.sync_all()?;
        let snapshot = hash_archive(file.as_file_mut())?;
        file.persist(staged_path(&directory, &snapshot))
            .map_err(|cause| cause.error)?;
        Ok((candidate, snapshot))
    })
    .await
    .map_err(internal)?
    .map_err(internal)
}

/// Copy the whole approved snapshot before calling Signer. The open file
/// remains readable if another request finishes signing and removes its name.
pub(super) async fn prepare(
    directory: PathBuf,
    staged_sha256: String,
) -> Result<Option<NamedTempFile>, ApiError> {
    spawn_blocking(move || {
        let source = match File::open(staged_path(&directory, &staged_sha256)) {
            Ok(source) => source,
            Err(cause) if cause.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(cause) => return Err(cause),
        };
        let mut package = NamedTempFile::new_in(&directory)?;
        io::copy(
            &mut source.take(MAX_ARCHIVE_BYTES + 1),
            package.as_file_mut(),
        )?;
        if hash_archive(package.as_file_mut())? != staged_sha256 {
            return Err(invalid_data("The reviewed package files have changed."));
        }
        Ok(Some(package))
    })
    .await
    .map_err(internal)?
    .map_err(internal)
}

pub(super) async fn finish(
    mut package: NamedTempFile,
    signature: [u8; 64],
) -> Result<(File, Index), ApiError> {
    spawn_blocking(move || {
        let mut archive = ZipWriter::new_append(package.as_file_mut())?;
        archive.start_file("manifest.sig", stored())?;
        archive.write_all(&signature)?;
        archive.finish()?.sync_all()?;
        let index = Index::from_package(package.as_file_mut())?;
        Ok::<_, PackError>((package.into_file(), index))
    })
    .await
    .map_err(internal)?
    .map_err(internal)
}
