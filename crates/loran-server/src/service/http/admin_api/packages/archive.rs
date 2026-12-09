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
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter, write::SimpleFileOptions};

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

/// Validate the sealed snapshot and keep the same read-only file open through
/// signing. Staging replaces files by rename, and a concurrent completion can
/// remove the path without invalidating this handle.
pub(super) async fn prepare(
    directory: PathBuf,
    staged_sha256: String,
) -> Result<Option<File>, ApiError> {
    spawn_blocking(move || {
        let mut source = match File::open(staged_path(&directory, &staged_sha256)) {
            Ok(source) => source,
            Err(cause) if cause.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(cause) => return Err(cause),
        };
        if hash_archive(&mut source)? != staged_sha256 {
            return Err(invalid_data("The reviewed package files have changed."));
        }
        Ok(Some(source))
    })
    .await
    .map_err(internal)?
    .map_err(internal)
}

pub(super) async fn finish(
    directory: PathBuf,
    mut staged: File,
    signature: [u8; 64],
) -> Result<(File, Index), ApiError> {
    spawn_blocking(move || {
        staged.rewind()?;
        let mut input = ZipArchive::new(staged)?;
        let mut output = tempfile::tempfile_in(directory)?;
        let mut archive = ZipWriter::new(&mut output);
        let mut wrote_signature = false;
        for index in 0..input.len() {
            let entry = input.by_index_raw(index)?;
            let is_manifest = {
                let name = entry.name()?;
                if name.as_ref() == "manifest.sig" {
                    return Err(PackError::from(invalid_data(
                        "Staged package must not already contain manifest.sig.",
                    )));
                }
                name.as_ref() == "manifest.toml"
            };
            archive.raw_copy_file(entry)?;
            if is_manifest {
                archive.start_file("manifest.sig", stored())?;
                archive.write_all(&signature)?;
                wrote_signature = true;
            }
        }
        if !wrote_signature {
            return Err(PackError::from(invalid_data(
                "Staged package is missing manifest.toml.",
            )));
        }
        archive.finish()?.sync_all()?;
        let index = Index::from_package(&mut output)?;
        Ok::<_, PackError>((output, index))
    })
    .await
    .map_err(internal)?
    .map_err(internal)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, io::Cursor};

    use actr_pack::{
        ACTR_PACKAGE_FORMAT_V2, ActrDescriptor, ActrPackageManifest, HostRequirements,
        KEEL_GUEST_PROFILE_V1, KeelGuestDescriptor, PackageExtensions, PackageFileEntry,
        SignatureDescriptor, WorkloadDescriptor,
    };

    use super::*;

    #[tokio::test]
    async fn finish_writes_single_central_directory_clean_archive() {
        let dir = TempDir::new().unwrap();
        let upload = TempDir::new().unwrap();
        let payload = b"globalThis.echo = () => 'ok';";
        std::fs::create_dir_all(upload.path().join("workload")).unwrap();
        std::fs::write(upload.path().join("workload/guest.js"), payload).unwrap();

        let manifest = ActrPackageManifest {
            format: ACTR_PACKAGE_FORMAT_V2.to_string(),
            actr: ActrDescriptor {
                publisher: "publisher.example".to_string(),
                name: "echo-ui".to_string(),
                version: "1.0.0".to_string(),
            },
            workload: WorkloadDescriptor {
                profile: KEEL_GUEST_PROFILE_V1.to_string(),
                entry: "workload/guest.js".to_string(),
                rpc_contract: None,
                oci: None,
                keel: Some(KeelGuestDescriptor {
                    runtime: "js".to_string(),
                    guest_api: KEEL_GUEST_PROFILE_V1.to_string(),
                    capabilities: None,
                    contract: None,
                }),
            },
            host: HostRequirements {
                profile: "actr.host/1".to_string(),
                api: "^1.0.0".to_string(),
                required_capabilities: vec!["actr.call".to_string()],
                optional_capabilities: Vec::new(),
            },
            dependencies: BTreeMap::new(),
            extensions: PackageExtensions::default(),
            signature: SignatureDescriptor {
                algorithm: "ed25519".to_string(),
                key_id: "actr-pub-0123456789abcdef".to_string(),
            },
            files: vec![PackageFileEntry {
                path: "workload/guest.js".to_string(),
                role: "workload".to_string(),
                media_type: "text/javascript".to_string(),
                size: payload.len() as u64,
                sha256: hex::encode(Sha256::digest(payload)),
            }],
        };
        let document = manifest.to_toml().unwrap().into_bytes();
        let candidate = Candidate {
            manifest,
            document: document.clone(),
        };

        let (_, snapshot) = stage(dir.path().to_path_buf(), candidate, upload)
            .await
            .unwrap();
        let staged = prepare(dir.path().to_path_buf(), snapshot.clone())
            .await
            .unwrap()
            .expect("staged archive must exist");
        // A concurrent completion may already have unlinked the snapshot.
        std::fs::remove_file(staged_path(dir.path(), &snapshot)).unwrap();
        let signature = [0x5au8; 64];
        let (mut finished, index) = finish(dir.path().to_path_buf(), staged, signature)
            .await
            .unwrap();

        finished.rewind().unwrap();
        let mut bytes = Vec::new();
        finished.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len() as u64, index.archive_size);
        assert_eq!(hex::encode(Sha256::digest(&bytes)), index.archive_sha256);

        // Verify only one EOCD record and manifest.sig appears before the Central Directory.
        assert_eq!(bytes.windows(4).filter(|w| *w == b"PK\x05\x06").count(), 1);
        let sig_pos = bytes
            .windows(signature.len())
            .position(|w| w == signature)
            .expect("signature bytes present");
        let first_cd = bytes
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .expect("central directory header present");
        assert!(
            sig_pos < first_cd,
            "manifest.sig must precede Central Directory"
        );

        let mut parsed = ZipArchive::new(Cursor::new(&bytes)).unwrap();
        assert_eq!(parsed.len(), 3);
        let mut read_manifest = Vec::new();
        parsed
            .by_name("manifest.toml")
            .unwrap()
            .read_to_end(&mut read_manifest)
            .unwrap();
        assert_eq!(read_manifest, document);

        let mut read_sig = Vec::new();
        parsed
            .by_name("manifest.sig")
            .unwrap()
            .read_to_end(&mut read_sig)
            .unwrap();
        assert_eq!(read_sig, signature);

        let mut read_payload = Vec::new();
        parsed
            .by_name("workload/guest.js")
            .unwrap()
            .read_to_end(&mut read_payload)
            .unwrap();
        assert_eq!(read_payload, payload);

        #[cfg(target_os = "macos")]
        {
            let archive_path = dir.path().join("signed.actr");
            let unpacked = dir.path().join("unpacked");
            std::fs::write(&archive_path, &bytes).unwrap();
            let status = std::process::Command::new("/usr/bin/ditto")
                .args(["-xk"])
                .arg(&archive_path)
                .arg(&unpacked)
                .status()
                .unwrap();
            assert!(status.success(), "ditto failed to extract signed archive");
            assert_eq!(
                std::fs::read(unpacked.join("manifest.sig")).unwrap(),
                signature
            );
            assert_eq!(
                std::fs::read(unpacked.join("workload/guest.js")).unwrap(),
                payload
            );
        }
    }
}
