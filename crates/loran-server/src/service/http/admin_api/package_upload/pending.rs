//! Bounded retry storage for segments which have not passed package verification.

use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use actr_pack::{
    PackError,
    oci::delta::{
        Index, MAX_ARCHIVE_BYTES, MAX_SEGMENTS, Segment, Store, copy_verified, valid_digest,
    },
};
use tempfile::NamedTempFile;

mod journal;
use journal::{Publication, remove_if_present};

const RETENTION: Duration = Duration::from_secs(60 * 60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(5 * 60);

pub(super) struct PendingSegments {
    directory: PathBuf,
    store: Store,
    published: Store,
    available_space: fn(&Path) -> io::Result<u64>,
    max_bytes: u64,
    max_segments: usize,
}

impl PendingSegments {
    pub(super) fn new(package_store: &Path) -> Self {
        let directory = package_store.join("pending");
        Self {
            store: Store::new(&directory),
            directory,
            published: Store::new(package_store),
            available_space: |path| fs2::available_space(path),
            max_bytes: 2 * MAX_ARCHIVE_BYTES,
            max_segments: 2 * MAX_SEGMENTS,
        }
    }

    pub(super) fn start_cleanup(self: &Arc<Self>) {
        let pending = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(SWEEP_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let Some(pending) = pending.upgrade() else {
                    break;
                };
                match tokio::task::spawn_blocking(move || pending.reap()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "Could not reclaim pending package segments")
                    }
                    Err(error) => tracing::warn!(%error, "Pending package cleanup task failed"),
                }
            }
        });
    }

    // Use a stable filesystem lock across concurrent requests, configuration
    // reloads and processes sharing the same package store.
    pub(super) fn lock(&self) -> io::Result<File> {
        fs::create_dir_all(&self.directory)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join("lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    fn reap(&self) -> Result<(), PackError> {
        if !self.directory.try_exists()? {
            return Ok(());
        }
        let _lock = self.lock()?;
        self.reap_stages()?;
        self.recover()?;
        self.collect(None)?;
        Ok(())
    }

    pub(super) fn recover(&self) -> Result<(), PackError> {
        Publication::recover(&self.directory, &self.published)
    }

    fn incoming_dir(&self) -> PathBuf {
        self.directory.join("incoming")
    }

    fn reap_stages(&self) -> io::Result<()> {
        let entries = match fs::read_dir(self.incoming_dir()) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let path = entry.path();
            let file = match OpenOptions::new().read(true).write(true).open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            match file.try_lock() {
                Ok(()) => {
                    drop(file);
                    remove_if_present(&path)?;
                }
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
            }
        }
        Ok(())
    }

    /// Create and reserve staging space before reading a known-length body.
    pub(super) fn start_stage(&self, length: u64) -> Result<NamedTempFile, PackError> {
        let _lock = self.lock()?;
        self.reap_stages()?;
        self.recover()?;
        self.collect_with(None, length.max(4096), &BTreeSet::new())?;
        let directory = self.incoming_dir();
        fs::create_dir_all(&directory)?;
        let file = NamedTempFile::new_in(directory)?;
        file.as_file().lock()?;
        if length > 0 {
            fs2::FileExt::allocate(file.as_file(), length)?;
        }
        Ok(file)
    }

    pub(super) fn grow_stage(&self, file: &File, length: u64) -> io::Result<()> {
        let _lock = self.lock()?;
        self.allocate(file, length, &BTreeSet::new())
    }

    /// Reserve the additional physical bytes while holding the store lock.
    pub(super) fn allocate(
        &self,
        file: &File,
        length: u64,
        protected: &BTreeSet<&str>,
    ) -> io::Result<()> {
        let needed = length.saturating_sub(file.metadata()?.len());
        if needed > 0 {
            self.collect_with(None, needed, protected)?;
            fs2::FileExt::allocate(file, length)?;
        }
        Ok(())
    }

    /// Reclaim expired entries and reserve room by evicting the oldest segments.
    /// The caller holds the pending store lock.
    pub(super) fn collect(&self, incoming: Option<&Segment>) -> io::Result<()> {
        self.collect_with(incoming, 0, &BTreeSet::new())
    }

    fn collect_with(
        &self,
        incoming: Option<&Segment>,
        extra_space: u64,
        protected: &BTreeSet<&str>,
    ) -> io::Result<()> {
        let entries = match fs::read_dir(self.store.blobs_dir()) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let now = SystemTime::now();
        let mut retained = Vec::new();
        let mut bytes = incoming.map_or(0, |segment| segment.length);
        let mut segments = usize::from(incoming.is_some());
        for entry in entries.into_iter().flatten() {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(".tmp") {
                // A writer creates a named temp file only while holding this lock.
                fs::remove_file(entry.path())?;
                continue;
            }
            if !valid_digest(name) {
                continue;
            }
            let metadata = entry.metadata()?;
            let modified = metadata.modified()?;
            if now.duration_since(modified).unwrap_or_default() >= RETENTION {
                fs::remove_file(entry.path())?;
            } else if incoming.is_none_or(|segment| segment.sha256 != name) {
                bytes = bytes.saturating_add(metadata.len());
                segments += 1;
                if !protected.contains(name) {
                    retained.push((modified, metadata.len(), entry.path()));
                }
            }
        }
        retained.sort_unstable();
        let mut retained = retained.into_iter();
        loop {
            if bytes <= self.max_bytes
                && segments <= self.max_segments
                && (extra_space == 0 || (self.available_space)(&self.directory)? >= extra_space)
            {
                return Ok(());
            }
            let Some((_, size, path)) = retained.next() else {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "Package store is out of space.",
                ));
            };
            fs::remove_file(path)?;
            bytes -= size;
            segments -= 1;
        }
    }

    pub(super) fn cache(
        &self,
        segment: &Segment,
        mut source: NamedTempFile,
    ) -> Result<(), PackError> {
        if segment.length > self.max_bytes || self.max_segments == 0 {
            return Err(PackError::InvalidPackage(
                "Segment exceeds the pending upload budget.".into(),
            ));
        }
        source.as_file_mut().rewind()?;
        copy_verified(segment, source.as_file_mut(), io::sink())?;
        let _lock = self.lock()?;
        self.collect(Some(segment))?;
        let destination = self.store.blob_path(&segment.sha256)?;
        fs::create_dir_all(self.store.blobs_dir())?;
        source.as_file().sync_all()?;
        source.as_file().unlock()?;
        source.persist(destination).map_err(|error| error.error)?;
        Ok(())
    }

    pub(super) fn open(&self, segment: &Segment, published: &Store) -> Result<File, PackError> {
        self.store
            .open_blob(segment)
            .or_else(|_| published.open_blob(segment))
    }

    /// Move verified content into the download store before publishing its index.
    pub(super) fn publish(
        &self,
        published: &Store,
        index: &Index,
        mut archive: &mut File,
    ) -> Result<(), PackError> {
        let _lock = self.lock()?;
        self.recover()?;
        let mut added = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut missing = Vec::new();
        let mut bytes = 0;
        for segment in &index.segments {
            if !seen.insert(segment.sha256.as_str()) {
                continue;
            }
            let existing = published.open_blob(segment);
            if matches!(&existing, Err(PackError::IoError(error)) if error.kind() == io::ErrorKind::NotFound)
            {
                added.insert(segment.sha256.clone());
            }
            if existing
                .and_then(|file| copy_verified(segment, file, io::sink()))
                .is_err()
            {
                bytes += segment.length;
                missing.push(segment);
            }
        }
        self.collect_with(None, bytes, &BTreeSet::new())?;
        if !added.is_empty() {
            Publication::record(&self.directory, index, added)?;
        }
        let result = (|| {
            let staging = self.incoming_dir();
            for segment in missing {
                archive.seek(SeekFrom::Start(segment.offset))?;
                published.cache_segment_staged(
                    segment,
                    (&mut archive).take(segment.length),
                    &staging,
                )?;
            }
            published.publish_staged(index, &staging)
        })();
        if let Err(error) = self.recover() {
            // Leave the intent in place for the next cleanup pass.
            tracing::warn!(%error, "Could not finish package publication recovery");
        }
        match result {
            Ok(()) => {
                for segment in &index.segments {
                    remove(&self.store.blob_path(&segment.sha256)?);
                }
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

fn remove(path: &Path) {
    if let Err(error) = remove_if_present(path) {
        tracing::warn!(%error, "Could not reclaim a package segment");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn stage(pending: &PendingSegments, bytes: &[u8], age_secs: u64) -> Segment {
        let mut file = pending.start_stage(0).unwrap();
        file.write_all(bytes).unwrap();
        let segment = Segment {
            offset: 0,
            length: bytes.len() as u64,
            sha256: actr_protocol::realm_membership::body_sha256(bytes),
        };
        pending.cache(&segment, file).unwrap();
        OpenOptions::new()
            .write(true)
            .open(pending.store.blob_path(&segment.sha256).unwrap())
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(age_secs))
            .unwrap();
        segment
    }

    #[test]
    fn evicts_oldest_pending_segments_to_admit_more_uploads() {
        for (byte_limit, file_limit) in [(6, 3), (12, 2)] {
            let dir = tempfile::tempdir().unwrap();
            let mut pending = PendingSegments::new(dir.path());
            pending.max_bytes = byte_limit;
            pending.max_segments = file_limit;
            let old = stage(&pending, b"abc", 9);
            let kept = stage(&pending, b"de", 5);
            let new = stage(&pending, b"fgh", 1);
            assert!(pending.store.open_blob(&old).is_err());
            assert!(pending.store.open_blob(&kept).is_ok());
            assert!(pending.store.open_blob(&new).is_ok());
        }
    }

    #[test]
    fn expiry_reclaims_abandoned_segments_and_preserves_published_content() {
        let dir = tempfile::tempdir().unwrap();
        let pending = PendingSegments::new(dir.path());
        let segment = stage(&pending, b"abandoned", 1);
        let path = pending.store.blob_path(&segment.sha256).unwrap();
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - RETENTION - Duration::from_secs(1))
            .unwrap();
        let orphan = pending.store.blobs_dir().join(".tmp-interrupted");
        fs::write(&orphan, b"incomplete").unwrap();
        let published = Store::new(dir.path());
        published
            .cache_segment(&segment, &b"abandoned"[..])
            .unwrap();
        PendingSegments::new(dir.path()).reap().unwrap();
        assert!(!path.exists());
        assert!(!orphan.exists());
        assert!(published.open_blob(&segment).is_ok());
    }

    #[test]
    fn failed_index_write_rolls_back_promoted_segments() {
        let dir = tempfile::tempdir().unwrap();
        let pending = PendingSegments::new(dir.path());
        let bytes = b"verified archive";
        let segment = stage(&pending, bytes, 0);
        let index = Index {
            version: 1,
            archive_sha256: segment.sha256.clone(),
            archive_size: segment.length,
            segments: vec![segment.clone()],
        };
        let mut archive = tempfile::tempfile().unwrap();
        archive.write_all(bytes).unwrap();
        fs::write(dir.path().join("indexes"), b"unavailable").unwrap();
        let published = Store::new(dir.path());
        assert!(pending.publish(&published, &index, &mut archive).is_err());
        assert!(published.open_blob(&segment).is_err());
        assert!(pending.store.open_blob(&segment).is_ok());
    }

    #[test]
    fn reserves_space_before_receiving_and_reclaims_pending_under_disk_pressure() {
        let dir = tempfile::tempdir().unwrap();
        let mut pending = PendingSegments::new(dir.path());
        let old = stage(&pending, b"abandoned", 1);
        pending.available_space = |_| Ok(0);
        let error = pending.start_stage(8192).unwrap_err();
        assert!(
            matches!(error, PackError::IoError(error) if error.kind() == io::ErrorKind::StorageFull)
        );
        assert!(
            fs::read_dir(pending.incoming_dir())
                .unwrap()
                .next()
                .is_none()
        );

        stage(&PendingSegments::new(dir.path()), b"abandoned", 1);
        pending.available_space = |path| {
            let digest = actr_protocol::realm_membership::body_sha256(b"abandoned");
            Ok(if path.join("blobs/sha256").join(digest).try_exists()? {
                0
            } else {
                16 * 1024
            })
        };
        let upload = pending.start_stage(8192).unwrap();
        assert_eq!(upload.as_file().metadata().unwrap().len(), 8192);
        assert!(pending.store.open_blob(&old).is_err());
        pending.reap().unwrap();
        assert!(upload.path().is_file());
    }

    #[test]
    fn restart_rolls_back_an_interrupted_publication_and_keeps_referenced_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let pending = PendingSegments::new(dir.path());
        let new = stage(&pending, b"uncommitted", 0);
        let mut shared = stage(&pending, b"referenced", 0);
        let existing = Index {
            version: 1,
            archive_sha256: shared.sha256.clone(),
            archive_size: shared.length,
            segments: vec![shared.clone()],
        };
        // Model a published index whose missing blob was repaired by this attempt.
        published_index(&pending, &existing);
        shared.offset = new.length;
        let index = Index {
            version: 1,
            archive_sha256: actr_protocol::realm_membership::body_sha256(b"uncommittedreferenced"),
            archive_size: new.length + shared.length,
            segments: vec![new.clone(), shared.clone()],
        };
        Publication::record(
            &pending.directory,
            &index,
            [new.sha256.clone(), shared.sha256.clone()].into(),
        )
        .unwrap();
        pending
            .published
            .cache_segment(&new, &b"uncommitted"[..])
            .unwrap();
        pending
            .published
            .cache_segment(&shared, &b"referenced"[..])
            .unwrap();
        let partial = pending.incoming_dir().join(".tmp-crashed");
        fs::write(&partial, b"partial public blob").unwrap();

        let restarted = PendingSegments::new(dir.path());
        restarted.reap().unwrap();
        restarted.reap().unwrap();
        assert!(!partial.exists());
        assert!(!restarted.directory.join("publication.json").exists());
        assert!(restarted.published.open_blob(&new).is_err());
        assert!(restarted.published.open_blob(&shared).is_ok());
        assert!(restarted.store.open_blob(&new).is_ok());
    }

    #[test]
    fn restart_keeps_a_publication_whose_index_was_already_written() {
        let dir = tempfile::tempdir().unwrap();
        let pending = PendingSegments::new(dir.path());
        let segment = stage(&pending, b"committed", 0);
        let index = Index {
            version: 1,
            archive_sha256: segment.sha256.clone(),
            archive_size: segment.length,
            segments: vec![segment.clone()],
        };
        Publication::record(&pending.directory, &index, [segment.sha256.clone()].into()).unwrap();
        pending
            .published
            .cache_segment(&segment, &b"committed"[..])
            .unwrap();
        published_index(&pending, &index);

        let restarted = PendingSegments::new(dir.path());
        restarted.reap().unwrap();
        let mut bytes = Vec::new();
        restarted.published.assemble(&index, &mut bytes).unwrap();
        assert_eq!(bytes, b"committed");
        assert!(!restarted.directory.join("publication.json").exists());
    }

    fn published_index(pending: &PendingSegments, index: &Index) {
        pending.published.publish(index).unwrap();
    }
}
