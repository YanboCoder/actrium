//! Realm domain signing keys and helpers for signed management requests.

use actr_protocol::app_profile::sign_document;
use actr_protocol::realm_management::{ManagementOp, ManagementRequest};
use actr_protocol::{KeyStatus, RealmSigningKey, RealmSigningKeys, SIGNATURE_ALGORITHM};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use clap::{Args, Subcommand};
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

use crate::core::{Command, CommandContext, CommandResult, ComponentType};

#[derive(Args, Debug)]
pub struct RealmArgs {
    #[command(subcommand)]
    pub command: RealmCommand,
}

#[derive(Subcommand, Debug)]
pub enum RealmCommand {
    /// Create a Realm signing key and print its self-signed
    /// `app_signing_keys` member for the domain's authority descriptor.
    Keygen(KeygenArgs),
}

#[derive(Args, Debug)]
pub struct KeygenArgs {
    /// Key id listed in `app_signing_keys`
    #[arg(long, value_name = "ID")]
    pub key_id: String,
    /// Key file to write
    #[arg(long, short = 'o', value_name = "FILE")]
    pub output: PathBuf,
    /// Overwrite an existing key file
    #[arg(long)]
    pub force: bool,
}

/// A Realm signing key file.
#[derive(Serialize, Deserialize)]
pub struct RealmKeyFile {
    pub key_id: String,
    /// Base64 Ed25519 private key (32 bytes).
    pub private_key: String,
    /// Base64 Ed25519 public key.
    pub public_key: String,
}

impl RealmKeyFile {
    pub(super) fn load(path: &Path) -> Result<(String, SigningKey)> {
        let text =
            actr_protocol::realm_membership::read_private_key_file(path, "Realm signing key")
                .map_err(anyhow::Error::msg)?;
        let file: RealmKeyFile = serde_json::from_str(&text)
            .with_context(|| format!("Not a Realm signing key file: {}", path.display()))?;
        let bytes: [u8; 32] = BASE64
            .decode(&file.private_key)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .context("private_key is not a base64 Ed25519 key")?;
        Ok((file.key_id, SigningKey::from_bytes(&bytes)))
    }
}

#[async_trait]
impl Command for RealmArgs {
    async fn execute(&self, _ctx: &CommandContext) -> Result<CommandResult> {
        let RealmCommand::Keygen(args) = &self.command;
        Ok(CommandResult::Success(serde_json::to_string_pretty(
            &keygen(args)?,
        )?))
    }

    fn required_components(&self) -> Vec<ComponentType> {
        vec![]
    }

    fn name(&self) -> &str {
        "realm"
    }

    fn description(&self) -> &str {
        "Manage Realm signing keys"
    }
}

pub(super) fn keygen(args: &KeygenArgs) -> Result<Value> {
    if args.output.exists() && !args.force {
        bail!(
            "Key file already exists: {}\nUse --force to overwrite.",
            args.output.display()
        );
    }
    if let Some(parent) = args.output.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    let key = SigningKey::from_bytes(&rand::random::<[u8; 32]>());
    let public_key = BASE64.encode(key.verifying_key().to_bytes());
    let file = RealmKeyFile {
        key_id: args.key_id.clone(),
        private_key: BASE64.encode(key.to_bytes()),
        public_key: public_key.clone(),
    };
    write_private(
        &args.output,
        serde_json::to_string_pretty(&file)?.as_bytes(),
    )
    .with_context(|| format!("Failed to write key file: {}", args.output.display()))?;
    eprintln!(
        "Realm signing key written to {}; publish the member below as \
         `app_signing_keys` in the domain's /.well-known/actr",
        args.output.display()
    );

    let member = RealmSigningKeys {
        sequence: 1,
        keys: vec![RealmSigningKey {
            id: args.key_id.clone(),
            algorithm: SIGNATURE_ALGORITHM.to_string(),
            public_key,
            status: KeyStatus::Active,
        }],
        rotations: None,
        signature: actr_protocol::DetachedSignature {
            key_id: args.key_id.clone(),
            algorithm: SIGNATURE_ALGORITHM.to_string(),
            value: String::new(),
        },
    };
    let mut member = serde_json::to_value(member)?;
    sign_document(&mut member, &args.key_id, &key);
    Ok(member)
}

/// Write `contents` to a file only its owner can read, from its creation on.
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    // An existing file keeps its mode on open.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(contents)
}

pub(super) fn new_request(op: ManagementOp, realm: &str, provider: &str) -> ManagementRequest {
    let nonce = hex::encode(rand::random::<[u8; 16]>());
    ManagementRequest::new(op, realm, provider, &nonce)
}
