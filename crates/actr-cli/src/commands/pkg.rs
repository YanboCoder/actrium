//! `actr pkg` — package operations (pack, publish, sign, verify, keygen).
//!
//! ## Subcommands
//!
//! ```text
//! actr pkg pack     [--manifest-path FILE] [--payload-root DIR] --output FILE
//! actr pkg publish  --package FILE --to https://LORAN-HOST
//! actr pkg sign     [--manifest-path FILE] [--key FILE] [--binary FILE]
//! actr pkg verify   --package FILE [--pubkey FILE]
//! actr pkg keygen   [--output FILE] [--no-register] [--public-key-output FILE]
//! ```
//!
//! End-to-end build + package is a single top-level command: `actr build`.

use std::collections::BTreeMap;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use base64::Engine;
use clap::{Args, Subcommand};
use ed25519_dalek::SigningKey;

use crate::commands::package_build::{
    PackageBuildInput, ensure_publisher_matches, load_signing_key_with_publisher,
    load_verifying_key, load_verifying_key_from_dev_key, pack_verified_package, prepare_package,
    resolve_key_path,
};
use crate::core::{Command, CommandContext, CommandResult, ComponentType};

mod publish;

#[derive(Args, Debug)]
pub struct PkgArgs {
    #[command(subcommand)]
    pub command: PkgCommand,
}

#[derive(Subcommand, Debug)]
pub enum PkgCommand {
    /// Pack and sign one actr-package/2 archive from prebuilt payloads.
    Pack(PkgPackArgs),
    /// Publish a signed package to an operator-managed package server.
    Publish(publish::Args),
    /// Write and sign a flat package manifest from a workload project configuration.
    Sign(PkgSignArgs),
    /// Verify the signature and contents of one .actr archive.
    ///
    /// The result covers this archive and its applicable Workload Profile checks.
    /// Product v1 Service manifests supported here omit [workspace].
    Verify(PkgVerifyArgs),
    /// Generate an Ed25519 Publisher signing key pair.
    Keygen(PkgKeygenArgs),
}

#[derive(Args, Debug)]
pub struct PkgPackArgs {
    /// Path to a complete actr-package/2 package manifest.
    ///
    /// Include [signature] and each file's size and SHA-256 in [[files]].
    /// Packing recomputes file sizes, hashes, and signature.key-id.
    /// Product v1 Service manifests supported here omit [workspace].
    #[arg(
        long = "manifest-path",
        short = 'm',
        default_value = "manifest.toml",
        value_name = "FILE"
    )]
    pub manifest_path: PathBuf,

    /// Directory containing the payloads declared in [[files]].
    #[arg(long, default_value = ".", value_name = "DIR")]
    pub payload_root: PathBuf,

    /// Path to Publisher signing key file (overrides config publisher.keychain).
    #[arg(long, short = 'k', value_name = "FILE")]
    pub key: Option<PathBuf>,

    /// Output .actr package path.
    #[arg(long, short = 'o', value_name = "FILE")]
    pub output: PathBuf,
}

#[derive(Args, Debug)]
pub struct PkgSignArgs {
    /// Path to a workload project manifest.toml containing [package].
    ///
    /// The signed flat manifest is written as manifest.toml in the input
    /// directory, replacing any file at that path.
    #[arg(
        long = "manifest-path",
        short = 'm',
        default_value = "manifest.toml",
        value_name = "FILE"
    )]
    pub manifest_path: PathBuf,

    /// Path to Publisher signing key file
    #[arg(long, short = 'k', value_name = "FILE")]
    pub key: Option<PathBuf>,

    /// Path to actr binary (for hash computation)
    #[arg(long, short = 'b', value_name = "FILE")]
    pub binary: Option<PathBuf>,

    /// Override the target triple declared by the project
    #[arg(long, short = 't')]
    pub target: Option<String>,

    /// Output detached signature file (default: manifest.sig in the input directory).
    #[arg(long, short = 'o', value_name = "FILE")]
    pub output: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct PkgVerifyArgs {
    /// Path to the .actr archive to verify.
    #[arg(long, short = 'p', value_name = "FILE")]
    pub package: PathBuf,

    /// Public key file (default: derive from the configured Publisher keychain)
    #[arg(long, value_name = "FILE")]
    pub pubkey: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct PkgKeygenArgs {
    /// Key output file path (default: ~/.actr/dev-key.json)
    #[arg(long, short = 'o', value_name = "FILE")]
    pub output: Option<PathBuf>,
    /// Force overwrite existing key
    #[arg(long)]
    pub force: bool,
    /// Bind this keychain to a publisher; signing packages for
    /// any other publisher will then be rejected (issue #425).
    #[arg(long, value_name = "NAME")]
    pub publisher: Option<String>,
    /// With --output, keep the generated key out of the global CLI configuration.
    #[arg(long, requires = "output")]
    pub no_register: bool,
    /// Write a separate verification-only JSON file.
    #[arg(long, value_name = "FILE")]
    pub public_key_output: Option<PathBuf>,
}

#[async_trait]
impl Command for PkgArgs {
    async fn execute(&self, _ctx: &CommandContext) -> Result<CommandResult> {
        match &self.command {
            PkgCommand::Publish(a) => {
                let keychain = keychain_fallback(a.pubkey.is_some())?;
                return publish::execute(a, keychain.as_deref()).await;
            }
            PkgCommand::Pack(a) => execute_pack(a, keychain_fallback(a.key.is_some())?.as_deref())?,
            PkgCommand::Sign(a) => {
                execute_sign(a, keychain_fallback(a.key.is_some())?.as_deref()).await?
            }
            PkgCommand::Verify(a) => {
                execute_verify(a, keychain_fallback(a.pubkey.is_some())?.as_deref()).await?
            }
            PkgCommand::Keygen(a) => execute_keygen(a)?,
        }
        Ok(CommandResult::Success(String::new()))
    }

    fn required_components(&self) -> Vec<ComponentType> {
        vec![]
    }

    fn name(&self) -> &str {
        "pkg"
    }

    fn description(&self) -> &str {
        "Package operations (pack, publish, sign, verify, keygen)"
    }
}

fn keychain_fallback(explicit: bool) -> Result<Option<String>> {
    if explicit {
        return Ok(None);
    }
    Ok(crate::config::resolver::resolve_effective_cli_config()?
        .publisher
        .keychain)
}

fn execute_pack(args: &PkgPackArgs, config_keychain: Option<&str>) -> Result<()> {
    let key_path = resolve_key_path(args.key.as_deref(), config_keychain)?;
    let (signing_key, keychain_publisher) = load_signing_key_with_publisher(&key_path)?;
    let manifest_source = std::fs::read_to_string(&args.manifest_path)
        .with_context(|| format!("Failed to read manifest: {}", args.manifest_path.display()))?;
    let manifest = actr_pack::ActrPackageManifest::from_toml(&manifest_source)?;
    ensure_publisher_matches(keychain_publisher.as_deref(), &manifest.actr.publisher)?;
    let output = output_target(&args.output)?;
    ensure!(
        !same_output(&output, &key_path)? && !same_output(&output, &args.manifest_path)?,
        "package output must differ from the signing key and manifest paths"
    );

    let canonical_root = args.payload_root.canonicalize().with_context(|| {
        format!(
            "Failed to resolve payload root: {}",
            args.payload_root.display()
        )
    })?;
    if manifest.workload.profile == actr_pack::oci::CONTAINER_PROFILE {
        for entry in &manifest.files {
            ensure!(
                !same_output(&output, &canonical_root.join(&entry.path))?,
                "package output must differ from payload {}",
                entry.path
            );
        }
        let mut staged = stage_output(&output, OutputPermissions::Package)?;
        actr_pack::oci::pack_oci_package(
            manifest,
            &canonical_root,
            &signing_key,
            staged.as_file_mut(),
            actr_pack::oci::OciLimits::default(),
        )?;
        staged.as_file().sync_all()?;
        staged
            .persist(&output)
            .with_context(|| format!("Failed to write {}", output.display()))?;
        println!("Actr package created: {}", args.output.display());
        return Ok(());
    }
    let mut payloads = BTreeMap::new();
    let mut remaining = actr_pack::DEFAULT_MAX_VERIFIED_ENTRY_BYTES;
    for file in &manifest.files {
        let path = &file.path;
        let canonical_path = canonical_root
            .join(path)
            .canonicalize()
            .with_context(|| format!("Failed to resolve payload {path}"))?;
        ensure!(
            canonical_path.starts_with(&canonical_root) && canonical_path.is_file(),
            "Payload {path} must be a regular file below {}",
            canonical_root.display()
        );
        ensure!(
            !same_output(&output, &canonical_path)?,
            "package output must differ from payload {path}"
        );
        let mut bytes = Vec::new();
        std::fs::File::open(&canonical_path)?
            .take((remaining + 1) as u64)
            .read_to_end(&mut bytes)
            .with_context(|| format!("Failed to read payload: {}", canonical_path.display()))?;
        ensure!(
            bytes.len() <= remaining,
            "package payloads exceed the {}-byte verification limit",
            actr_pack::DEFAULT_MAX_VERIFIED_ENTRY_BYTES
        );
        remaining -= bytes.len();
        payloads.insert(path.clone(), bytes);
    }

    let package = pack_verified_package(&actr_pack::ActrPackOptions {
        manifest,
        payloads,
        signing_key,
    })?;
    write_atomic(&output, &package, true, OutputPermissions::Package)?;
    println!("Actr package created: {}", args.output.display());
    Ok(())
}

fn output_target(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().context("expected an output file path")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("Failed to create {}", parent.display()))?;
    Ok(parent.canonicalize()?.join(file_name))
}

fn output_identity(path: &Path) -> Result<Option<same_file::Handle>> {
    match same_file::Handle::from_path(path) {
        Ok(handle) => Ok(Some(handle)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Failed to inspect {}", path.display())),
    }
}

fn same_output(left: &Path, right: &Path) -> Result<bool> {
    if left == right {
        return Ok(true);
    }
    let Some(left) = output_identity(left)? else {
        return Ok(false);
    };
    Ok(output_identity(right)?.is_some_and(|right| left == right))
}

enum OutputPermissions {
    Private,
    Package,
}

fn stage_output(path: &Path, permissions: OutputPermissions) -> Result<tempfile::NamedTempFile> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = tempfile::Builder::new();
    let existing_metadata = if matches!(permissions, OutputPermissions::Package) {
        match std::fs::metadata(path) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // New packages use ordinary file permissions, restricted by the umask.
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    builder.permissions(std::fs::Permissions::from_mode(0o666));
                }
                None
            }
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to inspect {}", path.display()));
            }
        }
    } else {
        None
    };
    let file = builder.tempfile_in(path.parent().context("missing output directory")?)?;
    if let Some(existing) = existing_metadata {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, fchown};

            let staged = file.as_file().metadata()?;
            let uid = (staged.uid() != existing.uid()).then(|| existing.uid());
            let gid = (staged.gid() != existing.gid()).then(|| existing.gid());
            if uid.is_some() || gid.is_some() {
                fchown(file.as_file(), uid, gid).with_context(|| {
                    format!("Failed to preserve ownership of {}", path.display())
                })?;
            }
        }
        // Apply the replacement mode before any package bytes are written.
        file.as_file().set_permissions(existing.permissions())?;
    }
    Ok(file)
}

fn write_atomic(
    path: &Path,
    bytes: &[u8],
    overwrite: bool,
    permissions: OutputPermissions,
) -> Result<()> {
    let mut file = stage_output(path, permissions)?;
    file.write_all(bytes)?;
    let result = if overwrite {
        file.persist(path)
    } else {
        file.persist_noclobber(path)
    };
    result.with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

// ── keygen ───────────────────────────────────────────────────────────────────

struct KeygenOutput<'a> {
    path: &'a Path,
    staged: Option<tempfile::NamedTempFile>,
    original: same_file::Handle,
    reserved: bool,
    backup: Option<tempfile::TempDir>,
    installed: Option<same_file::Handle>,
}

impl<'a> KeygenOutput<'a> {
    fn prepare(path: &'a Path, bytes: &[u8], overwrite: bool) -> Result<Self> {
        let original = match std::fs::metadata(path) {
            Ok(metadata) => {
                ensure!(
                    !metadata.is_dir(),
                    "Key output path is a directory: {}\nSpecify a file name inside it.",
                    path.display()
                );
                ensure!(
                    metadata.is_file(),
                    "Key output is not a regular file: {}",
                    path.display()
                );
                ensure!(
                    overwrite,
                    "Key file already exists: {}\nUse --force to overwrite, or choose a different output path.",
                    path.display()
                );
                Some(same_file::Handle::from_path(path)?)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to inspect {}", path.display()));
            }
        };

        let mut staged = stage_output(path, OutputPermissions::Private)?;
        staged.write_all(bytes)?;
        let reserved = original.is_none();
        let original = match original {
            Some(original) => original,
            None => {
                // Reserve the actual filename so the filesystem can resolve
                // aliases, including when neither spelling existed before.
                let reservation = stage_output(path, OutputPermissions::Private)?;
                let identity = same_file::Handle::from_file(reservation.as_file().try_clone()?)?;
                reservation.persist_noclobber(path)?;
                identity
            }
        };

        Ok(Self {
            path,
            staged: Some(staged),
            original,
            reserved,
            backup: None,
            installed: None,
        })
    }

    fn publish(&mut self) -> Result<()> {
        ensure!(
            output_identity(self.path)?.as_ref() == Some(&self.original),
            "Key output changed while preparing the files: {}",
            self.path.display()
        );
        let staged = self.staged.take().expect("output is published only once");
        let identity = same_file::Handle::from_file(staged.as_file().try_clone()?)?;
        if self.reserved {
            staged.persist(self.path)?;
        } else {
            let backup =
                tempfile::tempdir_in(self.path.parent().context("missing output directory")?)?;
            std::fs::rename(self.path, backup.path().join("previous"))?;
            self.backup = Some(backup);
            staged.persist_noclobber(self.path)?;
        }
        self.installed = Some(identity);
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        if let Some(backup) = self.backup.take() {
            let previous = backup.path().join("previous");
            let restored = output_identity(self.path).and_then(|current| {
                ensure!(
                    current == self.installed,
                    "Key output changed during rollback: {}",
                    self.path.display()
                );
                Ok(std::fs::rename(previous, self.path)?)
            });
            if let Err(error) = restored {
                let saved = backup.keep().join("previous");
                return Err(error)
                    .with_context(|| format!("Previous file saved at {}", saved.display()));
            }
        } else if let Some(installed) = &self.installed
            && output_identity(self.path)?.as_ref() == Some(installed)
        {
            std::fs::remove_file(self.path)?;
        }
        Ok(())
    }
}

impl Drop for KeygenOutput<'_> {
    fn drop(&mut self) {
        if self.reserved
            && output_identity(self.path).ok().flatten().as_ref() == Some(&self.original)
        {
            let _ = std::fs::remove_file(self.path);
        }
    }
}

fn publish_keygen_outputs(outputs: &mut [KeygenOutput<'_>]) -> Result<()> {
    // Keep the old private key available until the other outputs are ready.
    for index in (0..outputs.len()).rev() {
        if let Err(error) = outputs[index].publish() {
            let mut error =
                error.context(format!("Failed to write {}", outputs[index].path.display()));
            for output in &mut outputs[index..] {
                if let Err(rollback) = output.rollback() {
                    error = error.context(format!("Rollback failed: {rollback:#}"));
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

fn write_keygen_outputs(
    private: (&Path, &[u8]),
    public: Option<(&Path, &[u8])>,
    config: Option<(&Path, &[u8])>,
    overwrite: bool,
) -> Result<()> {
    let mut outputs = vec![KeygenOutput::prepare(private.0, private.1, overwrite)?];
    if let Some((path, bytes)) = public {
        ensure!(
            !same_output(path, private.0)?,
            "the public and private key outputs must be different files"
        );
        outputs.push(KeygenOutput::prepare(path, bytes, overwrite)?);
    }
    if let Some((path, bytes)) = config {
        for output in &outputs {
            ensure!(
                !same_output(path, output.path)?,
                "key outputs must differ from the global CLI configuration"
            );
        }
        outputs.push(KeygenOutput::prepare(path, bytes, true)?);
    }
    publish_keygen_outputs(&mut outputs)
}

pub(super) struct GeneratedKeyFiles {
    key_path: PathBuf,
    public_path: Option<PathBuf>,
    pub(super) public_key: [u8; 32],
}

pub(super) fn generate_key_files(args: &PkgKeygenArgs, note: &str) -> Result<GeneratedKeyFiles> {
    let requested_key = match args.output {
        Some(ref path) => path.clone(),
        None => {
            let home = dirs::home_dir()
                .ok_or_else(|| anyhow::anyhow!("Unable to determine home directory"))?;
            home.join(".actr").join("dev-key.json")
        }
    };

    let key_path = output_target(&requested_key)?;
    let public_path = args
        .public_key_output
        .as_deref()
        .map(output_target)
        .transpose()?;
    let global = if args.no_register {
        None
    } else {
        let path = crate::config::loader::global_config_path()?;
        let mut config = crate::config::loader::load_cli_config(&path)?.unwrap_or_default();
        config.publisher.keychain = Some(key_path.display().to_string());
        let content = toml::to_string_pretty(&config)
            .context("Failed to serialize global CLI configuration")?;
        Some((output_target(&path)?, content))
    };

    let signing_key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut rand::rngs::OsRng));
    let public_key = signing_key.verifying_key().to_bytes();

    let private_b64 = base64::engine::general_purpose::STANDARD.encode(signing_key.to_bytes());
    let public_b64 = base64::engine::general_purpose::STANDARD.encode(public_key);

    let now = chrono::Utc::now().to_rfc3339();
    let mut key_json = serde_json::json!({
        "private_key": private_b64,
        "public_key": public_b64,
        "created_at": now,
        "note": note
    });
    if let Some(ref publisher) = args.publisher {
        if publisher.trim().is_empty() {
            anyhow::bail!("--publisher cannot be empty");
        }
        key_json["publisher"] = serde_json::Value::String(publisher.clone());
    }

    let private_json = serde_json::to_vec_pretty(&key_json)?;
    let public_json = public_path
        .as_ref()
        .map(|_| serde_json::to_vec_pretty(&serde_json::json!({ "public_key": public_b64 })))
        .transpose()?;
    write_keygen_outputs(
        (&key_path, &private_json),
        public_path.as_deref().zip(public_json.as_deref()),
        global
            .as_ref()
            .map(|(path, content)| (path.as_path(), content.as_bytes())),
        args.force,
    )?;

    Ok(GeneratedKeyFiles {
        key_path,
        public_path,
        public_key,
    })
}

fn execute_keygen(args: &PkgKeygenArgs) -> Result<()> {
    let GeneratedKeyFiles {
        key_path,
        public_path,
        public_key,
    } = generate_key_files(
        args,
        "Development signing key, for StaticTrust use only, not for production use",
    )?;
    let public_b64 = base64::engine::general_purpose::STANDARD.encode(public_key);

    println!("Key pair generated: {}", key_path.display());
    println!();
    println!("Public key (base64, Ed25519 verifying key — 32 bytes):");
    println!("  {}", public_b64);
    println!();
    println!("Use it as a StaticTrust anchor in your actr.toml:");
    println!("  [[trust]]");
    println!("  kind = \"static\"");
    println!("  pubkey_b64 = \"{}\"", public_b64);
    if let Some(path) = public_path.as_deref().and_then(Path::to_str) {
        println!();
        println!("Or reference the exported public key file in your actr.toml:");
        println!("  [[trust]]");
        println!("  kind = \"static\"");
        println!("  pubkey_file = {}", toml::Value::String(path.to_owned()));
    }

    if !args.no_register {
        println!(
            "\nGlobal config updated: publisher.keychain = {}",
            key_path.display()
        );
    }

    Ok(())
}

// ── sign ─────────────────────────────────────────────────────────────────────
//
// Emit the same signed manifest and payload inventory used by actr build.
async fn execute_sign(args: &PkgSignArgs, config_keychain: Option<&str>) -> Result<()> {
    let key_path = resolve_key_path(args.key.as_deref(), config_keychain)?;
    ensure!(
        args.manifest_path.is_file(),
        "manifest.toml not found: {}",
        args.manifest_path.display()
    );
    let config = actr_config::ConfigParser::from_manifest_file(&args.manifest_path)
        .context("Invalid manifest.toml package configuration")?;
    let target = super::build::resolve_effective_target(args.target.as_deref(), &config)?;
    let binary_path = args
        .binary
        .clone()
        .or_else(|| config.binary.map(|binary| binary.path))
        .context("Specify --binary or [binary].path to sign the complete package manifest")?;
    let manifest_path = args.manifest_path.with_file_name("manifest.toml");
    let sig_path = args
        .output
        .clone()
        .unwrap_or_else(|| args.manifest_path.with_file_name("manifest.sig"));
    ensure!(
        !same_output(&manifest_path, &sig_path)?
            && !same_output(&manifest_path, &key_path)?
            && !same_output(&sig_path, &key_path)?
            && !same_output(&manifest_path, &binary_path)?
            && !same_output(&sig_path, &binary_path)?,
        "signed manifest and signature must differ from each other and from the key and binary paths"
    );
    let resources = super::build::authenticated_wasm_bindgen_resources(&binary_path, &target)?;
    for (_, path) in &resources {
        ensure!(
            !same_output(&manifest_path, path)? && !same_output(&sig_path, path)?,
            "signed manifest and signature must differ from package resources"
        );
    }
    let package = prepare_package(&PackageBuildInput {
        binary_path,
        config_path: args.manifest_path.clone(),
        key_path,
        output_path: manifest_path.clone(),
        target: target.clone(),
        resources,
    })?;
    let bytes = pack_verified_package(&package)?;
    let manifest = actr_pack::read_manifest_raw(&bytes)?;
    let signature = actr_pack::read_signature(&bytes)?;
    std::fs::write(&manifest_path, manifest.as_bytes())
        .with_context(|| format!("Failed to write {}", manifest_path.display()))?;
    std::fs::write(&sig_path, signature)
        .with_context(|| format!("Failed to write {}", sig_path.display()))?;

    println!("Manifest signed successfully");
    println!("  manifest:  {}", manifest_path.display());
    println!("  sig file:  {}", sig_path.display());
    println!("  key_id:    {}", package.manifest.signature.key_id);
    println!("  actr_type: {}", package.manifest.actr_type());
    println!("  target:    {target}");
    Ok(())
}

// ── verify ───────────────────────────────────────────────────────────────────

fn print_verified_actr_package(manifest: &actr_pack::ActrPackageManifest) {
    println!("Package verification passed (single archive)");
    println!();
    println!("  publisher:   {}", manifest.actr.publisher);
    println!("  type:        {}", manifest.actr_type());
    println!("  workload_entry: {}", manifest.workload.entry);
    println!("  profile:     {}", manifest.workload.profile);
    println!("  signing_key: {}", manifest.signature.key_id);
    println!("  files:       {}", manifest.files.len());
}

async fn execute_verify(args: &PkgVerifyArgs, config_keychain: Option<&str>) -> Result<()> {
    let mut package = std::fs::File::open(&args.package)
        .with_context(|| format!("Failed to read package: {}", args.package.display()))?;
    ensure!(
        package.metadata()?.is_file(),
        "Failed to read package: {} is not a regular file",
        args.package.display()
    );
    let pubkey = if let Some(pubkey_path) = &args.pubkey {
        load_verifying_key(pubkey_path)?
    } else {
        let key_path = resolve_key_path(None, config_keychain)?;
        load_verifying_key_from_dev_key(&key_path)?
    };

    let (oci_manifest, package) = tokio::task::spawn_blocking(move || -> Result<_> {
        let probe = actr_pack::oci::read_open_file_manifest(&mut package);
        package.rewind()?;
        if matches!(
            probe,
            Ok(actr_pack::RuntimePackageManifest::V2(manifest))
                if manifest.workload.profile == actr_pack::oci::CONTAINER_PROFILE
        ) {
            let archive = actr_pack::oci::OciArchive::snapshot(
                &mut package,
                actr_pack::oci::OciLimits::default(),
            )?;
            let verified = archive.verify(&pubkey, None)?;
            return Ok((Some(verified.manifest().clone()), package));
        }
        Ok((None, package))
    })
    .await??;
    if let Some(manifest) = oci_manifest {
        print_verified_actr_package(&manifest);
        return Ok(());
    }

    let limit = actr_pack::DEFAULT_MAX_VERIFIED_ENTRY_BYTES + 8 * 1024 * 1024;
    let mut package_bytes = Vec::new();
    package
        .take(limit as u64 + 1)
        .read_to_end(&mut package_bytes)?;
    ensure!(
        package_bytes.len() <= limit,
        "Non-OCI archive exceeds its size limit"
    );
    let verified = actr_pack::verify_runtime_package_bounded(
        &package_bytes,
        &pubkey,
        actr_pack::DEFAULT_MAX_VERIFIED_ENTRY_BYTES,
    )?;
    let actr_pack::RuntimePackageManifest::V2(manifest) = verified.manifest;
    manifest.validate_workload_payload(&package_bytes)?;
    print_verified_actr_package(&manifest);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        KeygenOutput, PkgKeygenArgs, execute_keygen, publish_keygen_outputs, write_keygen_outputs,
    };
    #[cfg(unix)]
    use super::{OutputPermissions, stage_output, write_atomic};
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};

    #[cfg(unix)]
    #[test]
    fn atomic_package_output_uses_regular_modes_and_preserves_existing_permissions() {
        let directory = tempfile::tempdir().unwrap();
        let ordinary = directory.path().join("ordinary");
        std::fs::write(&ordinary, b"ordinary").unwrap();
        let package = directory.path().join("package.actr");
        write_atomic(&package, b"first", true, OutputPermissions::Package).unwrap();
        assert_eq!(
            std::fs::metadata(&package).unwrap().permissions().mode(),
            std::fs::metadata(&ordinary).unwrap().permissions().mode()
        );
        for mode in [0o600, 0o640, 0o644] {
            std::fs::set_permissions(&package, std::fs::Permissions::from_mode(mode)).unwrap();
            let staged = stage_output(&package, OutputPermissions::Package).unwrap();
            let metadata = staged.as_file().metadata().unwrap();
            assert_eq!(metadata.len(), 0);
            assert_eq!(metadata.permissions().mode() & 0o777, mode);

            write_atomic(&package, b"replacement", true, OutputPermissions::Package).unwrap();
            assert_eq!(std::fs::read(&package).unwrap(), b"replacement");
            assert_eq!(
                std::fs::metadata(&package).unwrap().permissions().mode() & 0o777,
                mode
            );
        }

        let key = directory.path().join("key.json");
        std::fs::write(&key, b"old").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_atomic(&key, b"private", true, OutputPermissions::Private).unwrap();
        assert_eq!(
            std::fs::metadata(&key).unwrap().permissions().mode() & 0o077,
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_package_output_preserves_group_before_writing() {
        let directory = tempfile::tempdir().unwrap();
        let package = directory.path().join("package.actr");
        write_atomic(&package, b"first", true, OutputPermissions::Package).unwrap();
        let original = std::fs::File::open(&package).unwrap();
        let default_gid = original.metadata().unwrap().gid();
        let groups = std::process::Command::new("id").arg("-G").output().unwrap();
        assert!(groups.status.success());
        let groups = String::from_utf8(groups.stdout).unwrap();
        let Some(gid) = groups
            .split_whitespace()
            .map(|group| group.parse::<u32>().unwrap())
            .find(|&gid| gid != default_gid && fchown(&original, None, Some(gid)).is_ok())
        else {
            // A process with only one writable group cannot set up this fixture.
            return;
        };
        original
            .set_permissions(std::fs::Permissions::from_mode(0o640))
            .unwrap();

        let staged = stage_output(&package, OutputPermissions::Package).unwrap();
        let metadata = staged.as_file().metadata().unwrap();
        assert_eq!(metadata.len(), 0);
        assert_eq!(metadata.gid(), gid);
        assert_eq!(metadata.permissions().mode() & 0o777, 0o640);

        write_atomic(&package, b"replacement", true, OutputPermissions::Package).unwrap();
        let metadata = std::fs::metadata(&package).unwrap();
        assert_eq!(metadata.gid(), gid);
        assert_eq!(metadata.permissions().mode() & 0o777, 0o640);
        assert_eq!(std::fs::read(&package).unwrap(), b"replacement");
    }

    fn is_case_insensitive(directory: &std::path::Path) -> bool {
        let probe = directory.join("CaseProbe");
        std::fs::write(&probe, []).unwrap();
        let insensitive = directory.join("caseprobe").exists();
        std::fs::remove_file(probe).unwrap();
        insensitive
    }

    #[test]
    fn keygen_rejects_case_alias_without_changing_private_output() {
        let directory = tempfile::tempdir().unwrap();
        if !is_case_insensitive(directory.path()) {
            return;
        }

        let private = directory.path().join("Key.json");
        let public = directory.path().join("key.json");
        let args = PkgKeygenArgs {
            output: Some(private.clone()),
            force: true,
            publisher: None,
            no_register: true,
            public_key_output: Some(public),
        };

        let error = execute_keygen(&args).unwrap_err().to_string();
        assert!(error.contains("outputs must be different files"), "{error}");
        assert!(!private.exists());

        std::fs::write(&private, b"old private key").unwrap();
        let error = execute_keygen(&args).unwrap_err().to_string();
        assert!(error.contains("outputs must be different files"), "{error}");
        assert_eq!(std::fs::read(&private).unwrap(), b"old private key");
    }

    #[test]
    fn keygen_rejects_case_alias_of_missing_global_config_before_publishing() {
        let directory = tempfile::tempdir().unwrap();
        if !is_case_insensitive(directory.path()) {
            return;
        }

        let private = directory.path().join("key.json");
        let public = directory.path().join("CONFIG.toml");
        let config = directory.path().join("config.toml");
        let error = write_keygen_outputs(
            (&private, b"private key"),
            Some((&public, b"public key")),
            Some((&config, b"config")),
            false,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("differ from the global CLI configuration")
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn keygen_keeps_previous_pair_when_public_output_cannot_be_staged() {
        let directory = tempfile::tempdir().unwrap();
        let private = directory.path().join("private.json");
        let public_dir = directory.path().join("public");
        std::fs::create_dir(&public_dir).unwrap();
        let public = public_dir.join("public.json");
        std::fs::write(&private, b"old private key").unwrap();
        std::fs::write(&public, b"old public key").unwrap();
        std::fs::set_permissions(&public_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let can_write = tempfile::NamedTempFile::new_in(&public_dir).is_ok();
        let result = execute_keygen(&PkgKeygenArgs {
            output: Some(private.clone()),
            force: true,
            publisher: None,
            no_register: true,
            public_key_output: Some(public.clone()),
        });
        std::fs::set_permissions(&public_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !can_write {
            assert!(result.is_err());
            assert_eq!(std::fs::read(&private).unwrap(), b"old private key");
            assert_eq!(std::fs::read(&public).unwrap(), b"old public key");
        }
    }

    #[test]
    fn keygen_restores_replaced_outputs_and_removes_new_ones_on_publish_failure() {
        let directory = tempfile::tempdir().unwrap();
        let private = directory.path().join("private.json");
        let public = directory.path().join("public.json");
        let config = directory.path().join("config.toml");
        std::fs::write(&private, b"old private key").unwrap();
        std::fs::write(&public, b"old public key").unwrap();
        let mut outputs = [
            KeygenOutput::prepare(&private, b"new private key", true).unwrap(),
            KeygenOutput::prepare(&public, b"new public key", true).unwrap(),
            KeygenOutput::prepare(&config, b"new config", true).unwrap(),
        ];
        let moved_private = directory.path().join("moved.json");
        std::fs::rename(&private, &moved_private).unwrap();
        assert!(publish_keygen_outputs(&mut outputs).is_err());
        drop(outputs);
        assert_eq!(std::fs::read(&moved_private).unwrap(), b"old private key");
        assert_eq!(std::fs::read(&public).unwrap(), b"old public key");
        assert!(!config.exists());
    }
}
