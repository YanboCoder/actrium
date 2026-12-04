use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

use actr_pack::{
    PackError,
    oci::delta::{Index, MAX_INDEX_BYTES, MAX_SEGMENTS, Store, valid_digest},
};
use serde::{Deserialize, Serialize};

const MAX_JOURNAL_BYTES: u64 = MAX_INDEX_BYTES + MAX_SEGMENTS as u64 * 67 + 128;
const NAME: &str = "publication.json";

#[derive(Deserialize, Serialize)]
pub(super) struct Publication {
    index: Index,
    added: BTreeSet<String>,
}

impl Publication {
    /// Persist the intent before creating any of the new public blobs.
    pub(super) fn record(
        directory: &Path,
        index: &Index,
        added: BTreeSet<String>,
    ) -> Result<(), PackError> {
        let mut temp = tempfile::Builder::new()
            .prefix(".publication-")
            .tempfile_in(directory)?;
        let publication = Self {
            index: index.clone(),
            added,
        };
        serde_json::to_writer(&mut temp, &publication).map_err(invalid_journal)?;
        if temp.as_file().metadata()?.len() > MAX_JOURNAL_BYTES {
            return Err(invalid_journal("journal exceeds its byte limit"));
        }
        temp.as_file().sync_all()?;
        temp.persist(directory.join(NAME))
            .map_err(|error| error.error)?;
        Ok(())
    }

    /// Called under the upload store lock, so the recorded writer has exited.
    pub(super) fn recover(directory: &Path, published: &Store) -> Result<(), PackError> {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(".publication-"))
                && entry.file_type()?.is_file()
            {
                remove_if_present(&entry.path())?;
            }
        }
        let path = directory.join(NAME);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_JOURNAL_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_JOURNAL_BYTES {
            return Err(invalid_journal("journal exceeds its byte limit"));
        }
        let Self { index, mut added } = serde_json::from_slice(&bytes).map_err(invalid_journal)?;
        index.validate(&index.archive_sha256)?;
        let recorded: BTreeSet<_> = index
            .segments
            .iter()
            .map(|segment| segment.sha256.as_str())
            .collect();
        if added
            .iter()
            .any(|digest| !recorded.contains(digest.as_str()))
        {
            return Err(invalid_journal("journal contains a blob outside its index"));
        }
        // A committed index keeps all its blobs. On rollback, also protect a
        // blob that this attempt recreated for a different published index.
        if !matches!(published.index(&index.archive_sha256), Ok(current) if current == index) {
            retain_referenced(published, &mut added)?;
            for digest in added {
                remove_if_present(&published.blob_path(&digest)?)?;
            }
        }
        remove_if_present(&path)?;
        Ok(())
    }
}

fn retain_referenced(published: &Store, added: &mut BTreeSet<String>) -> Result<(), PackError> {
    let indexes = match fs::read_dir(published.indexes_dir()) {
        Ok(indexes) => indexes,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    for entry in indexes {
        if added.is_empty() {
            break;
        }
        let name = entry?.file_name();
        let Some(digest) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|name| valid_digest(name))
        else {
            continue;
        };
        let index = published.index(digest)?;
        for segment in index.segments {
            added.remove(&segment.sha256);
        }
    }
    Ok(())
}

fn invalid_journal(cause: impl std::fmt::Display) -> PackError {
    PackError::InvalidPackage(format!("Invalid package publication journal: {cause}"))
}

pub(super) fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
