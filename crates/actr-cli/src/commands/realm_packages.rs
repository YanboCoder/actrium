//! Fetch the archives named by a verified Realm Profile. No fetched code executes here.
use actr_config::lock::LockFile;
use actr_pack::{
    ActrPackageManifest,
    egress::PackagePrivacyContract,
    oci::{CONTAINER_PROFILE, OciLimits, delta::MAX_ARCHIVE_BYTES},
    read_actr_package_file_manifest,
    realm::{
        check_realm_dependencies, check_realm_pair, verify_realm_archive,
        verify_realm_archive_file, verify_realm_oci_archive,
    },
};
use actr_protocol::{
    AuthorityDescriptor, KeyPinOutcome, KeyPins, PublisherKeys, RealmSigningKeys,
    realm_profile::{RealmPackage, RealmPackageSelection, RealmProfile, RealmStatus},
    uri::{ActrUri, is_forbidden_address},
};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::File,
    future::Future,
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt;

use super::realm_members::resolve_profile;

mod delta;
mod front;
mod probe;
pub(super) use front::release;
use probe::ServiceProbeArgs;

const DOCUMENT_LIMIT: usize = actr_protocol::realm_profile::MAX_REALM_PROFILE_BYTES;
const LOCAL_FRONT_ARCHIVE_LIMIT: usize = 64 * 1024 * 1024;
const PACKAGE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Args, Debug)]
pub struct FetchArgs {
    /// Realm name, for example echo@realm.example
    #[arg(long)]
    pub realm: String,
    /// Additional archive references to download from the Realm package map
    #[arg(long = "package", value_name = "REF")]
    pub additional: Vec<String>,
    /// Realm-specific directory for verified archives and trust pins
    #[arg(long, value_name = "DIR")]
    pub output: PathBuf,
}

/// Validate selected archives and optionally check a deployed Service.
#[derive(Args, Debug)]
pub struct CheckArgs {
    /// JSON file with primary_package, front_package and the complete packages map
    #[arg(long, value_name = "FILE")]
    pub selection: PathBuf,
    /// Directory for verified archives and Publisher trust pins
    #[arg(long, value_name = "DIR")]
    pub output: PathBuf,
    /// Durable directory for Publisher trust pins when the archive output is temporary.
    #[arg(long, value_name = "DIR")]
    pub trust_dir: Option<PathBuf>,
    /// Explicitly select the local Front archive to verify and use for readiness probes.
    #[arg(long, value_name = "FILE")]
    pub local_front: Option<PathBuf>,
    /// Verify the current Realm Profile and probe the selected Service type.
    #[arg(long, value_name = "REALM", requires = "probe_config")]
    pub probe_realm: Option<String>,
    #[command(flatten)]
    pub probe: ServiceProbeArgs,
}

#[derive(Default, Serialize, Deserialize)]
struct Cache {
    realm: String,
    realm_keys: Option<KeyPins>,
    profile: Option<String>,
    publishers: BTreeMap<String, KeyPins>,
    digests: BTreeMap<String, String>,
}

// Resolve and pin every target before connecting. This also applies to cross-origin redirects.
async fn download_response(
    address: &str,
    limit: u64,
    timeout: Duration,
) -> Result<reqwest::Response> {
    let mut url = url::Url::parse(address)?;
    for _ in 0..=5 {
        ensure!(
            url.scheme() == "https" && url.username().is_empty() && url.password().is_none(),
            "expected a credential-free HTTPS URL"
        );
        let host = url.host_str().context("URL has no host")?;
        let port = url.port_or_known_default().context("URL has no port")?;
        let addresses: Vec<_> = match url.host().context("URL has no host")? {
            url::Host::Domain(domain) => tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::lookup_host((domain, port)),
            )
            .await??
            .collect(),
            url::Host::Ipv4(ip) => vec![(std::net::IpAddr::V4(ip), port).into()],
            url::Host::Ipv6(ip) => vec![(std::net::IpAddr::V6(ip), port).into()],
        };
        ensure!(
            !addresses.is_empty() && addresses.iter().all(|a| !is_forbidden_address(a.ip())),
            "package discovery requires a public network address"
        );
        let client = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(host, &addresses)
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(30))
            .timeout(timeout)
            .build()?;
        let response = client
            .get(url.clone())
            .header(reqwest::header::CACHE_CONTROL, "no-cache")
            .send()
            .await?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .context("redirect missing Location")?
                .to_str()?;
            url = url.join(location)?;
            continue;
        }
        ensure!(
            response.status() == reqwest::StatusCode::OK,
            "download failed with {}",
            response.status()
        );
        ensure!(
            response.content_length().is_none_or(|n| n <= limit),
            "download exceeds size limit"
        );
        return Ok(response);
    }
    bail!("too many redirects")
}

async fn download(address: &str, limit: usize) -> Result<Vec<u8>> {
    let mut response = download_response(address, limit as u64, Duration::from_secs(30)).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "download exceeds size limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn download_archive(
    address: &str,
    expected: &str,
    limit: u64,
    mut file: File,
    output: &Path,
) -> Result<()> {
    match delta::fetch(address, expected, &mut file, output, limit).await {
        Ok(Some(())) => return Ok(()),
        Ok(None) => {}
        Err(error) => {
            tracing::debug!(%error, "delta download failed; fetching the full archive");
            file.set_len(0)?;
            file.rewind()?;
        }
    }
    let mut response = download_response(address, limit, PACKAGE_DOWNLOAD_TIMEOUT).await?;
    let mut remaining = limit;
    let mut file = tokio::fs::File::from_std(file);
    while let Some(chunk) = response.chunk().await? {
        remaining = remaining
            .checked_sub(chunk.len() as u64)
            .context("download exceeds size limit")?;
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    Ok(())
}

#[cfg(test)]
fn buffered_archive_download<F, Fut>(
    get: &F,
) -> impl AsyncFn(&str, &str, u64, File, &Path) -> Result<()> + '_
where
    F: Fn(String, usize) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    async move |url: &str, _: &str, limit: u64, mut file: File, _: &Path| {
        file.write_all(&get(url.to_owned(), limit as usize).await?)?;
        Ok(())
    }
}

fn publisher_keys(
    domain: &str,
    uri: &ActrUri,
    doc: &[u8],
    cache: &mut Cache,
) -> Result<PublisherKeys> {
    let value = actr_protocol::signed_json::parse(doc)?;
    let authority: AuthorityDescriptor = serde_json::from_value(value)?;
    authority.validate_for(uri)?;
    let publisher = authority.publisher.context("missing Publisher Profile")?;
    let (keys, pins) =
        publisher.accept(domain, chrono::Utc::now(), cache.publishers.get(domain))?;
    let KeyPinOutcome::Accepted(pins) = pins else {
        bail!("Publisher identity changed for {domain}");
    };
    cache.publishers.insert(domain.to_owned(), pins);
    Ok(keys)
}

struct ArchiveMetadata {
    manifest: ActrPackageManifest,
    privacy: Option<PackagePrivacyContract>,
    lock: Option<LockFile>,
}

fn declares_lock(manifest: &ActrPackageManifest) -> bool {
    manifest
        .files
        .iter()
        .any(|file| file.role == "lock" || file.path == "manifest.lock.toml")
}

fn buffered_metadata(
    reference: &RealmPackage,
    keys: &PublisherKeys,
    bytes: &[u8],
) -> Result<ArchiveMetadata> {
    let manifest =
        verify_realm_archive(reference, bytes, &keys.keys, LOCAL_FRONT_ARCHIVE_LIMIT)?.manifest;
    ensure!(
        manifest.workload.profile != CONTAINER_PROFILE,
        "OCI packages require file-backed verification"
    );
    let privacy = manifest.read_privacy_contract(bytes, LOCAL_FRONT_ARCHIVE_LIMIT)?;
    let lock = if declares_lock(&manifest) {
        actr_hyper::verified_package_lock(bytes, &manifest, LOCAL_FRONT_ARCHIVE_LIMIT)?
    } else {
        None
    };
    Ok(ArchiveMetadata {
        manifest,
        privacy,
        lock,
    })
}

fn file_metadata(
    reference: &RealmPackage,
    keys: &PublisherKeys,
    mut file: File,
    directory: &Path,
    limit: u64,
) -> Result<ArchiveMetadata> {
    let size = file.metadata()?.len();
    ensure!(size <= limit, "archive exceeds its size limit");
    let is_oci = read_actr_package_file_manifest(&file)
        .is_ok_and(|manifest| manifest.workload.profile == CONTAINER_PROFILE);
    file.rewind()?;
    if is_oci {
        let limits = OciLimits {
            archive_bytes: limit,
            ..OciLimits::default()
        };
        let verified = verify_realm_oci_archive(reference, file, &keys.keys, limits, directory)?;
        let manifest = verified.manifest().clone();
        let privacy = verified.privacy_contract()?;
        let lock = if declares_lock(&manifest) {
            actr_hyper::verified_package_lock_with(&manifest, |name| {
                verified
                    .read_metadata(name)
                    .map_err(|error| actr_hyper::HyperError::InvalidManifest(error.to_string()))
            })?
        } else {
            None
        };
        return Ok(ArchiveMetadata {
            manifest,
            privacy,
            lock,
        });
    }

    let verified =
        verify_realm_archive_file(reference, file, &keys.keys, limit as usize, directory)?;
    let privacy = verified.privacy_contract()?;
    let lock = if declares_lock(&verified.manifest) {
        actr_hyper::verified_package_lock_with(&verified.manifest, |name| {
            verified
                .read_metadata(name)
                .map_err(|error| actr_hyper::HyperError::InvalidManifest(error.to_string()))
        })?
    } else {
        None
    };
    Ok(ArchiveMetadata {
        manifest: verified.manifest,
        privacy,
        lock,
    })
}

async fn archive(
    reference: &RealmPackage,
    keys: &PublisherKeys,
    path: &Path,
    limit: u64,
    get_archive: &impl AsyncFn(&str, &str, u64, File, &Path) -> Result<()>,
) -> Result<ArchiveMetadata> {
    let directory = path.parent().context("missing cache directory")?;
    match File::open(path) {
        Ok(file) => file_metadata(reference, keys, file, directory, limit),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let temp = NamedTempFile::new_in(directory)?;
            get_archive(
                &reference.href,
                &reference.sha256,
                limit,
                temp.reopen()?,
                directory,
            )
            .await
            .with_context(|| format!("Could not download {}.", reference.r#type))?;
            let metadata = file_metadata(reference, keys, temp.reopen()?, directory, limit)?;
            temp.as_file().sync_all()?;
            temp.persist(path)?;
            Ok(metadata)
        }
        Err(error) => Err(error.into()),
    }
}

fn read_local_front(path: &Path) -> Result<Vec<u8>> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    ensure!(
        std::fs::symlink_metadata(path)?.is_file(),
        "The selected local Front must be a regular file."
    );
    let file = options
        .open(path)
        .with_context(|| format!("Could not open the selected local Front {}", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "The selected local Front must be a regular file."
    );
    let mut bytes = Vec::new();
    file.take(LOCAL_FRONT_ARCHIVE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = NamedTempFile::new_in(path.parent().context("missing cache directory")?)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

impl Cache {
    fn pin_package_digests(&mut self, profile: &RealmProfile) -> Result<()> {
        if let Some(selection) = &profile.selection {
            for (package, digest) in selection
                .packages
                .values()
                .filter_map(|package| package.fixed_digest().map(|digest| (package, digest)))
            {
                let pinned = self
                    .digests
                    .entry(package.r#type.clone())
                    .or_insert_with(|| digest.to_owned());
                ensure!(
                    *pinned == digest,
                    "{} is already published with different contents. Publish a new version.",
                    package.r#type
                );
            }
        }
        Ok(())
    }

    fn accept_profile(
        &mut self,
        next: &RealmProfile,
        keys: &RealmSigningKeys,
        pins: KeyPins,
        path: &Path,
    ) -> Result<()> {
        if let Some(old) = &self.profile {
            // Removing a Realm signing key also removes the baseline it signed.
            let value = actr_protocol::signed_json::parse(old.as_bytes())?;
            if keys
                .keys
                .iter()
                .any(|k| value["signature"]["key_id"].as_str() == Some(&k.id))
            {
                let previous = RealmProfile::verify(old.as_bytes(), &self.realm, keys)?;
                previous.check_successor(next)?;
                // Older caches pinned only downloaded archives. Recover the rest before replacing the Profile.
                self.pin_package_digests(&previous)?;
            }
        }
        self.pin_package_digests(next)?;
        self.realm_keys = Some(pins);
        self.profile = Some(std::str::from_utf8(next.document())?.to_owned());
        write_atomic(path, &serde_json::to_vec(self)?)
    }
}

pub async fn fetch(args: &FetchArgs) -> Result<Value> {
    fetch_using(
        args,
        &|url, limit| async move { download(&url, limit).await },
        &download_archive,
    )
    .await
}

#[cfg(test)]
pub(super) async fn fetch_with<F, Fut>(args: &FetchArgs, get: F) -> Result<Value>
where
    F: Fn(String, usize) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    fetch_using(args, &get, &buffered_archive_download(&get)).await
}

async fn fetch_using<F, Fut>(
    args: &FetchArgs,
    get: &F,
    get_archive: &impl AsyncFn(&str, &str, u64, File, &Path) -> Result<()>,
) -> Result<Value>
where
    F: Fn(String, usize) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    std::fs::create_dir_all(&args.output)?;
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(args.output.join(".lock"))?;
    let _lock = tokio::task::spawn_blocking(move || {
        lock.lock()?;
        std::io::Result::Ok(lock)
    })
    .await??;
    let path = args.output.join("state.json");
    let mut cache: Cache = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Cache {
            realm: args.realm.clone(),
            ..Default::default()
        },
        Err(e) => return Err(e.into()),
    };
    ensure!(
        cache.realm == args.realm,
        "output directory belongs to a different Realm"
    );
    let (profile, keys, pins) = resolve_profile(
        &args.realm,
        None,
        |url| get(url, DOCUMENT_LIMIT),
        cache.realm_keys.as_ref(),
    )
    .await?;
    cache.accept_profile(&profile, &keys, pins, &path)?;
    if profile.realm.status == RealmStatus::Retired {
        bail!("Realm {} is retired", args.realm);
    }
    let selection = profile
        .selection
        .as_ref()
        .context("missing active selection")?;
    let roots = [&selection.primary_package, &selection.front_package]
        .into_iter()
        .chain(&args.additional)
        .cloned()
        .collect();
    let mut result = prepare_selection(
        selection,
        &args.output,
        &mut cache,
        &path,
        roots,
        None,
        (get, get_archive),
    )
    .await?;
    result["realm"] = json!(args.realm);
    result["sequence"] = json!(profile.sequence);
    Ok(result)
}

pub async fn check_selection(args: &CheckArgs) -> Result<Value> {
    check_selection_using(
        args,
        &|url, limit| async move { download(&url, limit).await },
        &download_archive,
    )
    .await
}

#[cfg(test)]
pub(super) async fn check_selection_with<F, Fut>(args: &CheckArgs, get: F) -> Result<Value>
where
    F: Fn(String, usize) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    check_selection_using(args, &get, &buffered_archive_download(&get)).await
}

async fn check_selection_using<F, Fut>(
    args: &CheckArgs,
    get: &F,
    get_archive: &impl AsyncFn(&str, &str, u64, File, &Path) -> Result<()>,
) -> Result<Value>
where
    F: Fn(String, usize) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    let selection = super::realm::read_selection(&args.selection)?;
    let probe = args.probe.probe();
    ensure!(
        args.probe_realm.is_some() == probe.is_some(),
        "readiness checks require --probe-realm, --probe-config and --probe-route together"
    );
    let (_, front) = selection.selected().map_err(anyhow::Error::msg)?;
    ensure!(
        args.local_front.is_none() || front.local_path.is_some(),
        "--local-front requires a selected Front with local_path"
    );
    ensure!(
        probe.is_none() || front.local_path.is_none() || args.local_front.is_some(),
        "a readiness probe for a local Front requires --local-front FILE"
    );
    std::fs::create_dir_all(&args.output)?;
    let trust_dir = args.trust_dir.as_deref().unwrap_or(&args.output);
    std::fs::create_dir_all(trust_dir)?;
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(trust_dir.join(".lock"))?;
    let _lock = tokio::task::spawn_blocking(move || {
        lock.lock()?;
        std::io::Result::Ok(lock)
    })
    .await??;
    let path = trust_dir.join("selection-state.json");
    let mut cache: Cache = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Cache::default(),
        Err(error) => return Err(error.into()),
    };
    let roots = selection.packages.keys().cloned().collect();
    let mut result = prepare_selection(
        &selection,
        &args.output,
        &mut cache,
        &path,
        roots,
        args.local_front.as_deref(),
        (get, get_archive),
    )
    .await?;
    if let Some((realm, probe)) = args.probe_realm.as_ref().zip(probe) {
        let (profile, _, _) =
            resolve_profile(realm, None, |url| get(url, DOCUMENT_LIMIT), None).await?;
        ensure!(
            profile.realm.status == RealmStatus::Active,
            "Realm is retired"
        );
        probe.check_ready(&profile, &selection, &result).await?;
    }
    result["selection"] = serde_json::to_value(&selection)?;
    Ok(result)
}

async fn prepare_selection<F, Fut>(
    selection: &RealmPackageSelection,
    output: &Path,
    cache: &mut Cache,
    path: &Path,
    roots: Vec<String>,
    local_front: Option<&Path>,
    downloads: (
        &F,
        &impl AsyncFn(&str, &str, u64, File, &Path) -> Result<()>,
    ),
) -> Result<Value>
where
    F: Fn(String, usize) -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    let (get, get_archive) = downloads;
    let mut publishers = BTreeMap::new();
    let mut privacy_contract = None;
    let mut manifests = BTreeMap::new();
    let mut files = BTreeMap::new();
    let mut locks = BTreeMap::new();
    let mut visited = BTreeSet::new();
    let mut scoped_digests = BTreeMap::new();
    let mut queue = VecDeque::from(roots);
    while let Some(name) = queue.pop_front() {
        if !visited.insert(name.clone()) {
            continue;
        }
        let entry = selection
            .packages
            .get(&name)
            .with_context(|| format!("unknown package reference {name:?}"))?;
        let domain = entry.actr_type().map_err(anyhow::Error::msg)?.publisher;
        let keys = match publishers.entry(domain.clone()) {
            std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
            std::collections::btree_map::Entry::Vacant(slot) => {
                let uri = ActrUri::from_domain(&domain)?;
                let document = get(
                    uri.discovery_url().context("Publisher URL")?,
                    DOCUMENT_LIMIT,
                )
                .await?;
                let keys = publisher_keys(&domain, &uri, &document, cache)?;
                write_atomic(path, &serde_json::to_vec(&cache)?)?;
                slot.insert(keys)
            }
        };
        queue.extend(entry.dependencies.values().cloned());
        let (destination, metadata) = if let Some(local) = &entry.local_path {
            ensure!(
                keys.keys
                    .iter()
                    .any(|key| local.matches_signing_key(key) && key.verification_key().is_ok()),
                "The publisher does not trust the signing key for {}.",
                entry.r#type
            );
            let Some(front_path) = local_front else {
                continue;
            };
            let bytes = read_local_front(front_path)?;
            let metadata = buffered_metadata(entry, keys, &bytes)?;
            let digest = hex::encode(Sha256::digest(&bytes));
            let destination = output.join(format!("{digest}.actr"));
            write_atomic(&destination, &bytes)?;
            (destination, metadata)
        } else {
            let destination = output.join(format!("{}.actr", entry.sha256));
            let metadata =
                archive(entry, keys, &destination, MAX_ARCHIVE_BYTES, get_archive).await?;
            (destination, metadata)
        };
        let ArchiveMetadata {
            manifest,
            privacy,
            lock,
        } = metadata;
        if let Some(contract) = privacy {
            if name == selection.primary_package {
                privacy_contract = Some(contract.sha256);
            }
            if !contract.dependency_digests.is_empty() {
                scoped_digests.insert(name.clone(), contract.dependency_digests);
            }
        }
        if let Some(lock) = lock {
            locks.insert(
                name.clone(),
                lock.dependencies
                    .iter()
                    .map(|entry| (entry.alias.clone(), entry.actr_type.clone()))
                    .collect(),
            );
            if name == selection.front_package {
                let locked = lock
                    .get_dependency_by_alias("service")
                    .context("signed Front lock does not select a Service")?;
                let service = selection.selected().map_err(anyhow::Error::msg)?.0;
                ensure!(
                    locked.actr_type == service.r#type,
                    "{} is locked to {}, but {} is selected.",
                    entry.r#type,
                    locked.actr_type,
                    service.r#type
                );
            }
        }
        manifests.insert(name.clone(), manifest);
        files.insert(name.clone(), destination);
    }
    check_realm_dependencies(selection, &manifests, &locks, &scoped_digests)?;
    if let Some(front) = manifests.get(&selection.front_package) {
        check_realm_pair(&manifests[&selection.primary_package], front)?;
    }
    let verified_files = &files;
    let dependencies: Vec<_> = manifests.iter().flat_map(|(source, manifest)| {
        manifest.dependencies.iter().map(move |(alias, declared)| {
            let target = selection.packages[source].dependencies.get(alias);
            let status = match target {
                Some(target) if !verified_files.contains_key(target) => "deferred",
                Some(_) => "selected",
                None => "unspecified",
            };
            json!({"source":source,"alias":alias,"required":declared.required,"target":target,"status":status})
        })
    }).collect();
    Ok(
        json!({"primary_package":selection.primary_package,"front_package":selection.front_package,"service":files[&selection.primary_package],"front":files.get(&selection.front_package),"packages":files,"dependencies":dependencies,"privacy_contract_sha256":privacy_contract}),
    )
}

#[cfg(test)]
mod tests;
