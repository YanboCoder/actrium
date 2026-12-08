//! Application membership, package management and signed App Profile requests.

use std::path::{Path, PathBuf};

use actr_protocol::app_profile::{
    APP_PROFILE_SCHEMA, AppPackageSelection, AppProfile, MAX_APP_PROFILE_BYTES, MembershipMode,
    RealmPolicy, check_application_template_id, sign_document,
};
use actr_protocol::realm_management::ManagementOp;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use clap::{Args, Subcommand};
use serde::Deserialize;
use serde_json::Value;

use super::{
    realm::{RealmKeyFile, new_request},
    realm_members::{
        self, InviteArgs, InviteIdArgs, JoinArgs, KeyArgs, MemberArgs, RevokeClientArgs,
        SetRoleArgs, TransferOwnerArgs, UpdateArgs,
    },
    realm_packages::{self, CheckArgs, FetchArgs},
};
use crate::core::{Command, CommandContext, CommandResult, ComponentType};

#[derive(Args, Debug)]
pub struct AppArgs {
    #[command(subcommand)]
    pub command: AppCommand,
}

#[derive(Subcommand, Debug)]
pub enum AppCommand {
    /// Join an app by invitation or App ID, saving a key for this device.
    Join(JoinArgs),
    /// Invite a new app member or add a device for an existing member.
    Invite(InviteArgs),
    /// List app members, devices and open invites (non-owners see their own).
    Members(KeyArgs),
    /// Revoke an unused invite.
    RevokeInvite(InviteIdArgs),
    /// Revoke one device, defaulting to the device identified by the key file.
    RevokeClient(RevokeClientArgs),
    /// Remove an app member and revoke all their devices (Owner only).
    RemoveMember(MemberArgs),
    /// Change an app member's role (Owner only).
    SetRole(SetRoleArgs),
    /// Transfer app ownership to another member (Owner only).
    TransferOwner(TransferOwnerArgs),
    /// Leave the app and revoke all your devices.
    Leave(KeyArgs),
    /// Release or roll back selected packages for an app in the AFP's domain.
    Update(UpdateArgs),
    /// Download and verify the app's selected Front and Service packages.
    FetchPackages(FetchArgs),
    /// Verify a proposed app package selection and optionally probe Service readiness.
    CheckSelection(CheckArgs),
    /// Sign an application creation request for an external domain.
    CreateRequest(CreateRequestArgs),
    /// Sign an App Profile (the draft from `create_realm`, or the current
    /// one to update) into a `publish_profile` request.
    SignProfile(SignProfileArgs),
    /// Sign an application retirement request.
    RetireRequest(RetireRequestArgs),
    /// Sign a request for a new app Owner invite.
    ReissueRequest(ReissueRequestArgs),
    /// Sign a `draft_profile` request for the next App Profile, with the
    /// Actr Facility Provider's current issuer keys; sign its reply with
    /// `sign-profile`.
    DraftRequest(ReissueRequestArgs),
}

#[derive(Args, Debug)]
pub struct CreateRequestArgs {
    /// Realm signing key file from `actr realm keygen`
    #[arg(long, value_name = "FILE")]
    pub key: PathBuf,
    /// App ID in `<realm_id>@<domain>` form
    #[arg(long, value_name = "APP_ID")]
    pub app: String,
    /// Actr Facility Provider ID of the receiving Actr Facility Provider
    #[arg(long, value_name = "ID")]
    pub provider: String,
    /// JSON file containing primary_package, front_package and the complete packages map
    #[arg(long, value_name = "FILE")]
    pub selection: PathBuf,
    /// How members join the app (invite-only or open).
    #[arg(long, value_name = "MODE", default_value = "invite-only")]
    pub membership: MembershipMode,
    /// Maximum new invite-free members in a rolling minute (default 10).
    #[arg(long)]
    pub open_joins_per_minute: Option<std::num::NonZeroU32>,
    /// App member cap, subject to the Provider's limit.
    #[arg(long)]
    pub max_members: Option<std::num::NonZeroU32>,
    /// Opaque id of whom the request is signed for
    #[arg(long, value_name = "ID")]
    pub requester: Option<String>,
}

#[derive(Args, Debug)]
pub struct SignProfileArgs {
    /// Realm signing key file from `actr realm keygen`
    #[arg(long, value_name = "FILE")]
    pub key: PathBuf,
    /// App Profile JSON, or a `create_realm` reply carrying one (`-` reads
    /// stdin). A signed Profile is updated with the next sequence.
    #[arg(value_name = "PROFILE")]
    pub profile: PathBuf,
    /// New display name
    #[arg(long, value_name = "NAME")]
    pub display_name: Option<String>,
    /// Package selection JSON. First activation also requires application_template_id.
    #[arg(long, value_name = "FILE")]
    pub selection: Option<PathBuf>,
    /// Operation ID (32 lowercase hex digits) for a conditional Front-only publish.
    #[arg(long, requires = "selection", conflicts_with = "display_name")]
    pub front_operation: Option<String>,
}

#[derive(Args, Debug)]
pub struct RetireRequestArgs {
    /// Realm signing key file from `actr realm keygen`
    #[arg(long, value_name = "FILE")]
    pub key: PathBuf,
    /// Current signed App Profile JSON (`-` reads stdin)
    #[arg(value_name = "PROFILE")]
    pub profile: PathBuf,
}

#[derive(Args, Debug)]
pub struct ReissueRequestArgs {
    /// Realm signing key file from `actr realm keygen`
    #[arg(long, value_name = "FILE")]
    pub key: PathBuf,
    /// App ID in `<realm_id>@<domain>` form
    #[arg(long, value_name = "APP_ID")]
    pub app: String,
    /// Actr Facility Provider ID of the receiving Actr Facility Provider
    #[arg(long, value_name = "ID")]
    pub provider: String,
}

#[async_trait]
impl Command for AppArgs {
    async fn execute(&self, _ctx: &CommandContext) -> Result<CommandResult> {
        let output = match &self.command {
            AppCommand::CreateRequest(args) => {
                let (key_id, key) = RealmKeyFile::load(&args.key)?;
                let mut request = new_request(ManagementOp::CreateRealm, &args.app, &args.provider);
                request.selection = Some(read_selection(&args.selection)?);
                request.policy = Some(RealmPolicy {
                    membership: args.membership,
                    open_joins_per_minute: args.open_joins_per_minute,
                    max_members: args.max_members,
                });
                request.requester = args.requester.clone();
                request.sign(&key_id, &key)
            }
            AppCommand::SignProfile(args) => {
                let selection = args
                    .selection
                    .as_deref()
                    .map(read_selection_file)
                    .transpose()?;
                let profile = read_profile(&args.profile)?;
                if let Some(operation_id) = &args.front_operation {
                    sign_front_profile(
                        &args.key,
                        profile,
                        selection.context("missing selection")?,
                        operation_id,
                    )?
                } else {
                    sign_profile(&args.key, profile, args.display_name.as_deref(), selection)?
                }
            }
            AppCommand::RetireRequest(args) => {
                retire_request(&args.key, read_profile(&args.profile)?)?
            }
            AppCommand::ReissueRequest(args) => {
                let (key_id, key) = RealmKeyFile::load(&args.key)?;
                new_request(ManagementOp::ReissueOwnerInvite, &args.app, &args.provider)
                    .sign(&key_id, &key)
            }
            AppCommand::DraftRequest(args) => {
                let (key_id, key) = RealmKeyFile::load(&args.key)?;
                new_request(ManagementOp::DraftProfile, &args.app, &args.provider)
                    .sign(&key_id, &key)
            }
            AppCommand::Join(args) => realm_members::join(args).await?,
            AppCommand::Invite(args) => realm_members::invite(args).await?,
            AppCommand::Members(args) => realm_members::members(args).await?,
            AppCommand::RevokeInvite(args) => realm_members::revoke_invite(args).await?,
            AppCommand::RevokeClient(args) => realm_members::revoke_client(args).await?,
            AppCommand::RemoveMember(args) => realm_members::remove_member(args).await?,
            AppCommand::SetRole(args) => realm_members::set_role(args).await?,
            AppCommand::TransferOwner(args) => realm_members::transfer_owner(args).await?,
            AppCommand::Leave(args) => realm_members::leave(args).await?,
            AppCommand::Update(args) => realm_members::update(args).await?,
            AppCommand::FetchPackages(args) => realm_packages::fetch(args).await?,
            AppCommand::CheckSelection(args) => match realm_packages::check_selection(args).await {
                Ok(report) => report,
                Err(error) => {
                    tracing::debug!(?error, "Package selection check failed");
                    return Ok(CommandResult::Error(error.to_string()));
                }
            },
        };
        Ok(CommandResult::Success(serde_json::to_string_pretty(
            &output,
        )?))
    }

    fn required_components(&self) -> Vec<ComponentType> {
        vec![]
    }

    fn name(&self) -> &str {
        "app"
    }

    fn description(&self) -> &str {
        "Manage applications, members, packages and signed App Profiles"
    }
}

#[derive(Deserialize)]
struct SelectionFile {
    /// Template ID supplied by the Realm domain holder at first activation.
    application_template_id: Option<String>,
    #[serde(flatten)]
    selection: AppPackageSelection,
}

pub(super) fn read_selection(path: &Path) -> Result<AppPackageSelection> {
    Ok(read_selection_file(path)?.selection)
}

fn read_selection_file(path: &Path) -> Result<SelectionFile> {
    let bytes =
        std::fs::read(path).with_context(|| format!("read selection {}", path.display()))?;
    anyhow::ensure!(
        bytes.len() <= MAX_APP_PROFILE_BYTES,
        "package selection exceeds 64 KiB"
    );
    let input: SelectionFile = serde_json::from_value(actr_protocol::signed_json::parse(&bytes)?)?;
    input.selection.check().map_err(anyhow::Error::msg)?;
    Ok(input)
}

/// Read an App Profile or the `profile` field from a creation reply.
fn read_profile(path: &Path) -> Result<Value> {
    let text = if path == Path::new("-") {
        std::io::read_to_string(std::io::stdin())?
    } else {
        std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?
    };
    let mut value: Value =
        actr_protocol::signed_json::parse(text.as_bytes()).context("invalid App Profile JSON")?;
    if value.get("schema").is_none()
        && let Some(profile) = value.get_mut("profile")
    {
        value = profile.take();
    }
    if value.get("schema").and_then(Value::as_str) != Some(APP_PROFILE_SCHEMA) {
        bail!("not an {APP_PROFILE_SCHEMA} App Profile");
    }
    Ok(value)
}

/// Sign `profile` into a `publish_profile` request. A signed Profile is the
/// previous one: the new one takes the next sequence. An unsigned draft
/// keeps its own.
fn sign_profile(
    key_path: &Path,
    mut profile: Value,
    display_name: Option<&str>,
    selection: Option<SelectionFile>,
) -> Result<Value> {
    if profile.get("signature").is_some() {
        let sequence = profile["sequence"]
            .as_u64()
            .context("App Profile has no sequence")?;
        profile["sequence"] = sequence
            .checked_add(1)
            .context("App Profile sequence overflow")?
            .into();
    }
    if let Some(name) = display_name {
        profile["app"]["display_name"] = name.into();
    }
    if profile["sequence"] == 1 && profile.get("signature").is_none() {
        let expected = selection
            .as_ref()
            .context("first activation requires --selection to check the draft")?;
        let id = expected
            .application_template_id
            .as_deref()
            .context("first activation requires application_template_id in the --selection JSON")?;
        check_application_template_id(id).map_err(anyhow::Error::msg)?;
        let drafted: AppPackageSelection = serde_json::from_value(profile.clone())?;
        anyhow::ensure!(
            expected.selection == drafted,
            "first draft differs from the requested package selection"
        );
        profile["app"]["application_template_id"] = id.into();
    }
    if let Some(SelectionFile { selection, .. }) = selection {
        selection.check().map_err(anyhow::Error::msg)?;
        if let Some(fields) = profile.as_object_mut() {
            fields.remove("package");
        }
        profile["primary_package"] = selection.primary_package.into();
        profile["front_package"] = selection.front_package.into();
        profile["packages"] = serde_json::to_value(selection.packages)?;
    }
    profile["issued_at"] = chrono::Utc::now()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        .into();

    let (key_id, key) = RealmKeyFile::load(key_path)?;
    let realm = profile["app"]["name"]
        .as_str()
        .context("App Profile has no app.name")?
        .to_string();
    let provider = profile["provider"]["id"]
        .as_str()
        .context("App Profile has no provider.id")?
        .to_string();
    sign_document(&mut profile, &key_id, &key);
    let bytes = serde_json::to_vec(&profile)?;
    anyhow::ensure!(
        bytes.len() <= MAX_APP_PROFILE_BYTES,
        "App Profile exceeds 64 KiB"
    );
    let checked: AppProfile = serde_json::from_value(profile.clone())?;
    checked
        .validate_fields(&realm)
        .map_err(anyhow::Error::msg)?;
    let mut request = new_request(ManagementOp::PublishProfile, &realm, &provider);
    request.profile = Some(profile);
    Ok(request.sign(&key_id, &key))
}

fn sign_front_profile(
    key_path: &Path,
    profile: Value,
    selection: SelectionFile,
    operation_id: &str,
) -> Result<Value> {
    use actr_protocol::app_profile::FrontUpdate;
    anyhow::ensure!(
        profile.get("signature").is_some(),
        "use the current signed App Profile"
    );
    let previous: AppProfile = serde_json::from_value(profile.clone())?;
    let previous_selection = previous
        .selection
        .as_ref()
        .context("Profile has no selection")?;
    previous_selection
        .check_unchanged_service(&selection.selection)
        .map_err(anyhow::Error::msg)?;
    previous_selection
        .check_successor(&selection.selection)
        .map_err(anyhow::Error::msg)?;
    let update = FrontUpdate {
        operation_id: operation_id.to_owned(),
        expected_sequence: previous.sequence,
        rollback: false,
    };
    update.check().map_err(anyhow::Error::msg)?;
    let signed = sign_profile(key_path, profile, None, Some(selection))?;
    let mut request = new_request(
        ManagementOp::PublishFrontProfile,
        &previous.app.name,
        &previous.provider.id,
    );
    request.profile = Some(signed["profile"].clone());
    request.front_update = Some(update);
    let (key_id, key) = RealmKeyFile::load(key_path)?;
    Ok(request.sign(&key_id, &key))
}

/// The retired successor of the signed `profile`, as a `publish_profile`
/// request.
fn retire_request(key_path: &Path, mut profile: Value) -> Result<Value> {
    if profile.get("signature").is_none() {
        bail!("retire-request needs the current signed App Profile");
    }
    profile["app"]["status"] = "retired".into();
    if let Value::Object(members) = &mut profile {
        for field in ["primary_package", "front_package", "packages", "package"] {
            members.remove(field);
        }
    }
    sign_profile(key_path, profile, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::realm::{KeygenArgs, keygen};
    use actr_protocol::RealmSigningKeys;
    use actr_protocol::realm_management::ManagementRequest;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use serde_json::json;

    fn draft() -> Value {
        json!({
            "schema": "actr.app/v1",
            "sequence": 1,
            "app": { "name": "k7m2q9xh@acme.com", "display_name": "k7m2q9xh", "status": "active" },
            "primary_package": "service",
            "front_package": "ui",
            "packages": {
                "service": {
                "href": "https://cdn.example/a.actr", "sha256": "ab".repeat(32),
                "type": "acme.com/notes@1.0.0",
            },
                "ui": {"href":"https://cdn.example/front.actr", "sha256":"cd".repeat(32), "type":"acme.com/ui@1.0.0"}
            },
            "issuer": { "url": "https://p.example/issuer", "keys": [{
                "id": "7", "algorithm": "Ed25519", "status": "active",
                "public_key": BASE64.encode([2u8; 32]),
            }] },
            "provider": { "id": "p.example", "signaling": [], "ice": [] },
            "policy": { "membership": "invite-only" },
            "issued_at": "2026-09-25T00:00:00Z",
        })
    }

    #[test]
    fn signs_requests_and_profiles_the_actr_facility_provider_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("realm-key.json");
        let member = keygen(&KeygenArgs {
            key_id: "rs-1".into(),
            output: key_path.clone(),
            force: false,
        })
        .unwrap();
        let keys: RealmSigningKeys = serde_json::from_value(member).unwrap();
        keys.validate().unwrap();

        let reply = json!({ "realm": "k7m2q9xh@acme.com", "profile": draft() });
        let reply_path = dir.path().join("reply.json");
        std::fs::write(&reply_path, reply.to_string()).unwrap();
        let profile = read_profile(&reply_path).unwrap();
        let expected: AppPackageSelection = serde_json::from_value(profile.clone()).unwrap();
        let selection_path = dir.path().join("selection.json");
        let mut selection_json = serde_json::to_value(&expected).unwrap();
        for (id, error) in [
            (None, "application_template_id in the --selection JSON"),
            (
                Some(Value::Null),
                "application_template_id in the --selection JSON",
            ),
            (Some(json!("invalid/id")), "Template ID must start"),
        ] {
            if let Some(id) = id {
                selection_json["application_template_id"] = id;
            }
            std::fs::write(&selection_path, selection_json.to_string()).unwrap();
            let selection = read_selection_file(&selection_path).unwrap();
            let rejected =
                sign_profile(&key_path, profile.clone(), None, Some(selection)).unwrap_err();
            assert!(rejected.to_string().contains(error), "{rejected:#}");
        }
        selection_json["application_template_id"] = json!("notes");
        std::fs::write(&selection_path, selection_json.to_string()).unwrap();
        assert_eq!(read_selection(&selection_path).unwrap(), expected);
        let request = sign_profile(
            &key_path,
            profile,
            Some("Notes"),
            Some(read_selection_file(&selection_path).unwrap()),
        )
        .unwrap();

        let parsed = ManagementRequest::parse(request.to_string().as_bytes()).unwrap();
        parsed.verify(&keys.keys).unwrap();
        assert_eq!(parsed.op, ManagementOp::PublishProfile);
        assert_eq!(parsed.provider_id, "p.example");
        let signed = parsed.profile.unwrap();
        let first =
            AppProfile::verify(signed.to_string().as_bytes(), "k7m2q9xh@acme.com", &keys).unwrap();
        assert_eq!(
            (first.sequence, first.app.display_name.as_str()),
            (1, "Notes")
        );
        assert_eq!(first.app.application_template_id, "notes");

        selection_json["application_template_id"] = json!("other-template");
        std::fs::write(&selection_path, selection_json.to_string()).unwrap();
        let updated = sign_profile(
            &key_path,
            signed,
            None,
            Some(read_selection_file(&selection_path).unwrap()),
        )
        .unwrap()["profile"]
            .clone();
        let second =
            AppProfile::verify(updated.to_string().as_bytes(), "k7m2q9xh@acme.com", &keys).unwrap();
        first.check_successor(&second).unwrap();
        assert_eq!(second.app.application_template_id, "notes");

        // Retiring the signed Profile moves to the next sequence.
        let request = retire_request(&key_path, updated).unwrap();
        let parsed = ManagementRequest::parse(request.to_string().as_bytes()).unwrap();
        let last = AppProfile::verify(
            parsed.profile.unwrap().to_string().as_bytes(),
            "k7m2q9xh@acme.com",
            &keys,
        )
        .unwrap();
        second.check_successor(&last).unwrap();
        assert_eq!(last.sequence, 3);
        assert_eq!(
            last.app.application_template_id,
            first.app.application_template_id
        );
        assert!(last.selection.is_none());

        // The key file is not overwritten by accident.
        assert!(
            keygen(&KeygenArgs {
                key_id: "rs-1".into(),
                output: key_path.clone(),
                force: false,
            })
            .is_err()
        );
        // Only its owner can read it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&key_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
