use std::{
    fs::{self, File},
    io,
    path::Path,
};

use actr_pack::{
    ActrPackageManifest, PackError,
    oci::delta::{Store, valid_digest},
    read_actr_package_file_manifest,
};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
pub(super) struct Entry {
    pub(super) actor_type: String,
    pub(super) runtime: String,
}

impl From<&ActrPackageManifest> for Entry {
    fn from(manifest: &ActrPackageManifest) -> Self {
        Self {
            actor_type: manifest.actr_type(),
            runtime: manifest.workload.profile.clone(),
        }
    }
}

pub(super) fn register(directory: &Path, digest: &str, entry: &Entry) -> io::Result<()> {
    let directory = directory.join("catalog");
    fs::create_dir_all(&directory)?;
    let mut file = tempfile::NamedTempFile::new_in(&directory)?;
    serde_json::to_writer(&mut file, entry)?;
    file.as_file().sync_all()?;
    file.persist(directory.join(format!("{digest}.json")))
        .map_err(|error| error.error)?;
    Ok(())
}

pub(super) fn list(directory: &Path, store: &Store) -> io::Result<Vec<(String, Entry)>> {
    let indexes = match fs::read_dir(store.indexes_dir()) {
        Ok(indexes) => indexes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut entries = Vec::new();
    for file in indexes {
        let file = file?;
        let name = file.file_name();
        let Some(digest) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|digest| valid_digest(digest))
        else {
            continue;
        };
        if !file.file_type()?.is_file() {
            continue;
        }
        // The published transport index is installed only after all blobs are
        // committed. A catalog entry alone never makes a package selectable.
        match read_entry(directory, store, digest) {
            Ok(entry) => entries.push((digest.to_owned(), entry)),
            Err(error) => {
                tracing::warn!(%digest, %error, "Could not read published package metadata")
            }
        }
    }
    Ok(entries)
}

fn read_entry(directory: &Path, store: &Store, digest: &str) -> Result<Entry, PackError> {
    let path = directory.join("catalog").join(format!("{digest}.json"));
    match File::open(path) {
        Ok(file) => return Ok(serde_json::from_reader(file).map_err(io::Error::from)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    // Packages already in a Store have verified transport indexes but may
    // predate the catalog. Read their metadata once, using the existing blob
    // directly when it holds the entire archive.
    let index = store.index(digest)?;
    let file = match index.segments.as_slice() {
        [segment] if segment.sha256 == digest => store.open_blob(segment)?,
        _ => store.assemble_file(&index)?,
    };
    let entry = Entry::from(&read_actr_package_file_manifest(&file)?);
    if let Err(error) = register(directory, digest, &entry) {
        tracing::warn!(%digest, %error, "Could not cache published package metadata");
    }
    Ok(entry)
}
