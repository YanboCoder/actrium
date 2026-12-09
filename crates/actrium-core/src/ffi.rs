use actr_protocol::app_profile::{
    APP_PROFILE_PROTOCOL, APP_PROFILE_RELATION, AppProfile, AppProfileError, AppStatus,
};
use actr_protocol::authority::{
    AuthorityDescriptor, AuthorityDescriptorError, KeyPinOutcome, KeyPins, KeyStatus,
    MAX_SIGNING_KEYS, PinnedKey, PinnedStatus, RealmSigningKeys,
};
use actr_protocol::realm_membership::RealmInvite;
use actr_protocol::uri::{ActrUri, ActrUriError};
use ed25519_dalek::{PUBLIC_KEY_LENGTH, VerifyingKey};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

use crate::actr_package::{
    self, ActrPackageManifest, ContractGateStatus as DomainContractGateStatus, ManifestError,
};
use crate::auth;
use crate::bridge;
use crate::browser;
use crate::browser_data;
use crate::domain::{AppSourceType, Contract, SystemAppType, Tag as DomainTag};
use crate::persistence;
use crate::realm_link;
use crate::runtime_persistence;
use crate::speech;

#[derive(Debug, Clone)]
pub struct ActrPackageManifestInfo {
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub app_id: Option<String>,
    pub icon: Option<String>,
    pub entry: String,
    pub left_panel_default_visible: bool,
    pub right_panel_default_visible: bool,
    pub contract_name: Option<String>,
    pub contract_version: Option<u32>,
    pub permissions: Vec<String>,
    pub capabilities: Option<String>,
    pub system_app_type: Option<String>,
    pub theme_color: Option<String>,
}

impl From<ActrPackageManifest> for ActrPackageManifestInfo {
    fn from(manifest: ActrPackageManifest) -> Self {
        let extension = manifest.extensions.actrium.as_ref();
        let is_keel_guest = manifest.workload.profile == actr_pack::KEEL_GUEST_PROFILE_V1;
        let capabilities = manifest
            .workload
            .keel
            .as_ref()
            .and_then(|keel| keel.capabilities.clone());

        Self {
            name: extension
                .and_then(|value| value.title.clone())
                .unwrap_or_else(|| manifest.actr.name.clone()),
            version: manifest.actr.version.clone(),
            description: extension.and_then(|value| value.description.clone()),
            app_id: Some(format!(
                "{}/{}@{}",
                manifest.actr.publisher, manifest.actr.name, manifest.actr.version
            )),
            icon: extension.and_then(|value| value.icon.clone()),
            entry: manifest.workload.entry,
            left_panel_default_visible: extension
                .is_some_and(|value| value.left_panel_default_visible),
            right_panel_default_visible: extension
                .is_some_and(|value| value.right_panel_default_visible),
            contract_name: is_keel_guest.then(|| "keel.guest".to_string()),
            contract_version: is_keel_guest.then_some(1),
            permissions: manifest.host.required_capabilities,
            capabilities,
            system_app_type: None,
            theme_color: extension.and_then(|value| value.theme_color.clone()),
        }
    }
}

#[derive(Debug)]
pub struct VerifiedActrPackageInfo {
    pub manifest: ActrPackageManifestInfo,
    pub workload_profile: String,
    pub workload_bytes: Vec<u8>,
}

#[derive(Debug, Error)]
pub enum ActrPackageVerificationError {
    #[error("invalid Ed25519 public key: {0}")]
    InvalidPublicKey(String),
    #[error(transparent)]
    InvalidPackage(#[from] actr_pack::PackError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractGateStatus {
    Ok,
    Compat,
    Blocked,
}

impl From<DomainContractGateStatus> for ContractGateStatus {
    fn from(status: DomainContractGateStatus) -> Self {
        match status {
            DomainContractGateStatus::Ok => Self::Ok,
            DomainContractGateStatus::Compat => Self::Compat,
            DomainContractGateStatus::Blocked => Self::Blocked,
        }
    }
}

impl From<browser::BrowserSearchEngine> for BrowserSearchEngineInfo {
    fn from(engine: browser::BrowserSearchEngine) -> Self {
        Self {
            id: engine.id.to_string(),
            display_name: engine.display_name.to_string(),
            search_url_prefix: engine.search_url_prefix.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ContractGateInfo {
    pub status: ContractGateStatus,
    pub blocked_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SystemAppInfo {
    pub kind: String,
    pub title: String,
    pub about_url: String,
}

#[derive(Debug, Clone)]
pub struct AppSourceTypeInfo {
    pub kind: String,
    pub display_name: String,
}

#[derive(Debug, Clone)]
pub struct BrowserSearchEngineInfo {
    pub id: String,
    pub display_name: String,
    pub search_url_prefix: String,
}

#[derive(Debug, Clone)]
pub struct BrowserDataContractInfo {
    pub schema_version: u32,
    pub max_history_items: u32,
    pub max_bookmark_items: u32,
    pub max_session_tabs: u32,
    pub max_title_length: u32,
    pub home_address: String,
    pub history_address: String,
    pub bookmarks_address: String,
}

#[derive(Debug, Clone)]
pub struct BrowserStorageSchemaInfo {
    pub schema_version: u32,
    pub database_name: String,
    pub table_names: Vec<String>,
    pub statements: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct BrowserStorageRepositorySqlInfo {
    pub upsert_history_page: String,
    pub insert_history_visit: String,
    pub select_history_recent: String,
    pub delete_history_by_address: String,
    pub delete_all_history: String,
    pub upsert_bookmark: String,
    pub select_bookmarks_recent: String,
    pub delete_bookmark_by_address: String,
    pub delete_bookmark_by_id: String,
    pub delete_all_bookmarks: String,
    pub upsert_session: String,
    pub select_session: String,
    pub delete_session_tabs: String,
    pub insert_session_tab: String,
    pub select_session_tabs: String,
}

#[derive(Debug, Clone)]
pub struct BrowserStorageSyncSqlInfo {
    pub select_dirty_history_pages: String,
    pub select_dirty_history_visits: String,
    pub select_dirty_bookmark_folders: String,
    pub select_dirty_bookmarks: String,
    pub select_dirty_sessions: String,
    pub select_dirty_session_tabs: String,
    pub apply_remote_history_page: String,
    pub apply_remote_history_visit: String,
    pub apply_remote_bookmark_folder: String,
    pub apply_remote_bookmark: String,
    pub apply_remote_session: String,
    pub apply_remote_session_tab: String,
    pub mark_history_page_synced: String,
    pub mark_history_visit_synced: String,
    pub mark_bookmark_folder_synced: String,
    pub mark_bookmark_synced: String,
    pub mark_session_synced: String,
    pub mark_session_tab_synced: String,
    pub upsert_sync_cursor: String,
    pub select_sync_cursors_for_scope: String,
}

#[derive(Debug, Clone)]
pub struct DefaultTagInfo {
    pub name: String,
    pub color: String,
    pub is_system: bool,
}

#[derive(Debug, Clone)]
pub struct AsrSegmentInfo {
    pub word: String,
    pub nature: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AsrModelPlanInfo {
    pub language_dir: String,
    pub asset_path: String,
    pub storage_relative_path: String,
    pub ready_marker: String,
}

#[derive(Debug, Clone)]
pub struct AsrBridgeContractInfo {
    pub module_name: String,
    pub result_event_name: String,
    pub error_event_name: String,
    pub error_init: String,
    pub error_feed: String,
    pub error_stop: String,
    pub key_text: String,
    pub key_is_final: String,
}

#[derive(Debug, Clone)]
pub struct TtsBridgeContractInfo {
    pub module_name: String,
    pub event_start: String,
    pub event_pause: String,
    pub event_resume: String,
    pub event_finish: String,
    pub event_error: String,
    pub key_rate: String,
    pub key_pitch_multiplier: String,
    pub key_volume: String,
    pub key_language: String,
    pub key_voice_identifier: String,
    pub key_cancelled: String,
    pub key_message: String,
}

#[derive(Debug, Clone)]
pub struct EmailBridgeContractInfo {
    pub module_name: String,
    pub method_compose_email: String,
    pub uri_scheme_mailto: String,
    pub error_invalid_recipients: String,
    pub error_open_failed: String,
}

#[derive(Debug, Clone)]
pub struct UserInfoBridgeContractInfo {
    pub module_name: String,
    pub method_get_current_user_info: String,
    pub method_login_with_type: String,
    pub event_user_info_changed: String,
    pub event_login_status_changed: String,
    pub event_user_logout: String,
    pub key_id: String,
    pub key_login_api_url: String,
    pub key_user_info: String,
    pub key_user_identity: String,
    pub key_session_token: String,
    pub key_created_at: String,
    pub key_updated_at: String,
    pub key_request_context: String,
    pub key_is_logged_in: String,
}

#[derive(Debug, Clone)]
pub struct ActrBridgeContractInfo {
    pub module_name: String,
    pub stream_event_name: String,
    pub status_connected: String,
    pub stream_type_text: String,
    pub stream_type_voice: String,
    pub stream_status_ok: i32,
    pub stream_status_error: i32,
    pub stream_metadata_eos_key: String,
    pub stream_metadata_aos_key: String,
    pub stream_metadata_terminal_value: String,
    pub ask_service_prompt_route_key: String,
    pub ask_service_attach_route_key: String,
    pub ask_local_service_send_text_route_key: String,
    pub ask_local_service_start_send_voice_route_key: String,
    pub ask_local_service_send_voice_chunk_route_key: String,
    pub ios_ask_service_prompt_timeout_ms: u32,
    pub android_ask_service_prompt_timeout_ms: u32,
    pub android_ask_service_attach_timeout_ms: u32,
    pub android_ask_local_service_rpc_timeout_ms: u32,
    pub error_invalid_input: String,
    pub error_unknown: String,
    pub error_prompt_request: String,
    pub error_not_connected: String,
    pub error_actr: String,
    pub error_generic: String,
    pub key_tab_id: String,
    pub key_actr_type: String,
    pub key_path: String,
    pub key_status: String,
    pub key_message_id: String,
    pub key_session_id: String,
    pub key_text: String,
    pub key_message: String,
    pub key_stream_id: String,
    pub key_stream_id_upper: String,
    pub key_text_response_stream_id: String,
    pub key_voice_response_stream_id: String,
    pub key_attachment_ids: String,
    pub key_location: String,
    pub key_latitude: String,
    pub key_longitude: String,
    pub key_address: String,
    pub key_place_name: String,
    pub key_file_data: String,
    pub key_attachment_id: String,
    pub key_checksum: String,
    pub key_checksum_algorithm: String,
    pub key_size_bytes: String,
    pub key_result_stream_id: String,
    pub key_id: String,
    pub key_filename: String,
    pub key_type: String,
    pub key_status_code: String,
    pub key_error_message: String,
    pub key_question_id: String,
    pub key_chunk_id: String,
    pub key_metadata: String,
    pub key_metadata_key: String,
    pub key_metadata_value: String,
    pub key_sequence: String,
    pub key_timestamp_ms: String,
}

#[derive(Debug, Clone)]
pub struct ActrTypeInfo {
    pub publisher: String,
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone)]
pub struct CoreSqlValueInfo {
    pub kind: String,
    pub text: Option<String>,
    pub integer: Option<i64>,
    pub real: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct CoreHistoryRepositorySqlInfo {
    pub insert_visit: String,
    pub select_recent: String,
    pub select_all: String,
    pub search_by_title: String,
    pub delete_by_id: String,
    pub delete_all: String,
}

#[derive(Debug, Clone)]
pub struct CoreHistoryItemRowInfo {
    pub id: String,
    pub title: String,
    pub app_url: Option<String>,
    pub app_id: Option<String>,
    pub visit_time_seconds: i64,
}

#[derive(Debug, Clone)]
pub struct CoreHistoryItemInfo {
    pub id: String,
    pub title: String,
    pub app_url: Option<String>,
    pub app_id: Option<String>,
    pub visit_time_seconds: i64,
}

#[derive(Debug, Clone)]
pub struct CoreTagRepositorySqlInfo {
    pub count_all: String,
    pub select_all: String,
    pub select_user: String,
    pub insert_tag: String,
    pub update_tag: String,
    pub delete_user_tag_by_id: String,
    pub select_by_bookmark_id: String,
    pub delete_bookmark_tags_by_bookmark_id: String,
    pub insert_bookmark_tag: String,
    pub insert_or_ignore_bookmark_tag: String,
    pub delete_bookmark_tag: String,
}

#[derive(Debug, Clone)]
pub struct CoreTagRowInfo {
    pub id: String,
    pub name: String,
    pub color: Option<String>,
    pub is_system_value: i64,
}

#[derive(Debug, Clone)]
pub struct CoreTagInfo {
    pub id: String,
    pub name: String,
    pub color: Option<String>,
    pub is_system: bool,
}

#[derive(Debug, Clone)]
pub struct CoreBookmarkRepositorySqlInfo {
    pub insert_bookmark: String,
    pub update_bookmark: String,
    pub delete_by_id: String,
    pub select_all: String,
    pub select_by_tag: String,
    pub search_by_title_or_notes: String,
    pub count_by_app_url: String,
    pub select_by_app_url: String,
    pub update_last_used: String,
    pub delete_null_app_url: String,
    pub delete_duplicates_by_app_url: String,
    pub delete_bookmark_tags: String,
    pub delete_all: String,
    pub vacuum: String,
}

#[derive(Debug, Clone)]
pub struct CoreBookmarkRowInfo {
    pub id: String,
    pub title: String,
    pub app_url: Option<String>,
    pub app_id: Option<String>,
    pub created_at_seconds: i64,
    pub last_used_at_seconds: Option<i64>,
    pub publisher: Option<String>,
    pub notes: Option<String>,
    pub favicon: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CoreBookmarkInfo {
    pub id: String,
    pub title: String,
    pub app_url: Option<String>,
    pub app_id: Option<String>,
    pub created_at_seconds: i64,
    pub last_used_at_seconds: Option<i64>,
    pub publisher: Option<String>,
    pub notes: Option<String>,
    pub favicon: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CoreAppRepositorySqlInfo {
    pub insert_or_replace_app: String,
    pub update_app: String,
    pub delete_by_id: String,
    pub delete_by_bundle_id: String,
    pub select_all: String,
    pub select_by_source_type: String,
    pub select_pinned: String,
    pub select_by_bundle_id: String,
    pub select_by_id: String,
    pub count_by_bundle_id: String,
    pub update_last_used_by_bundle_id: String,
    pub toggle_pinned_by_id: String,
    pub search_by_name_description_or_bundle_id: String,
    pub delete_all: String,
    pub vacuum: String,
}

#[derive(Debug, Clone)]
pub struct CoreInstalledAppRowInfo {
    pub id: Option<String>,
    pub name: Option<String>,
    pub bundle_id: Option<String>,
    pub version: Option<String>,
    pub description: Option<String>,
    pub source_type: Option<String>,
    pub source_path: Option<String>,
    pub icon: Option<String>,
    pub installed_at_seconds: Option<i64>,
    pub last_used_at_seconds: Option<i64>,
    pub is_pinned_value: i64,
}

#[derive(Debug, Clone)]
pub struct CoreInstalledAppInfo {
    pub id: String,
    pub name: String,
    pub bundle_id: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub source_type: String,
    pub source_path: String,
    pub icon: Option<String>,
    pub installed_at_seconds: i64,
    pub last_used_at_seconds: Option<i64>,
    pub is_pinned: bool,
}

#[derive(Debug, Clone)]
pub struct PackageIntegrityFilePlanInfo {
    pub path: String,
    pub expected_hash: String,
}

impl From<actr_package::ManifestIntegrityFilePlan> for PackageIntegrityFilePlanInfo {
    fn from(plan: actr_package::ManifestIntegrityFilePlan) -> Self {
        Self {
            path: plan.path,
            expected_hash: plan.expected_hash,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PackageIntegrityPlanInfo {
    pub algorithm: String,
    pub files: Vec<PackageIntegrityFilePlanInfo>,
}

impl From<actr_package::ManifestIntegrityPlan> for PackageIntegrityPlanInfo {
    fn from(plan: actr_package::ManifestIntegrityPlan) -> Self {
        Self {
            algorithm: plan.algorithm,
            files: plan
                .files
                .into_iter()
                .map(PackageIntegrityFilePlanInfo::from)
                .collect(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActiveTabInfo {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub screenshot: String,
    pub has_unread: bool,
    pub url: String,
    pub is_marked: bool,
    pub panel_visible: bool,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct ActiveTabRowInfo {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub screenshot: String,
    pub has_unread: bool,
    pub url: String,
    pub is_marked: bool,
    pub status: String,
    pub sort_order: i32,
}

#[derive(Debug, Clone)]
pub struct RuntimeTabUpdateInfo {
    pub tab_id: String,
    pub title: Option<String>,
    pub icon: Option<String>,
    pub app_url: Option<String>,
    pub status: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RuntimeTabUnreadInfo {
    pub tab_id: String,
    pub unread: bool,
}

#[derive(Debug, Clone)]
pub struct RuntimeTabBookmarkStatusInfo {
    pub tab_id: String,
    pub marked: bool,
}

#[derive(Debug, Clone)]
pub struct RuntimeTabBookmarkEventInfo {
    pub tab_id: String,
    pub is_bookmarked: bool,
}

#[derive(Debug, Clone)]
pub struct RuntimeTabFullscreenEventInfo {
    pub tab_id: String,
}

#[derive(Debug, Clone)]
pub struct RuntimeExtensionPanelVisibleEventInfo {
    pub tab_id: String,
    pub visible: bool,
}

#[derive(Debug, Clone)]
pub struct RuntimeContainerSizeChangeEventInfo {
    pub container_width: i32,
    pub container_height: i32,
}

#[derive(Debug, Clone)]
pub struct RuntimeTabInfo {
    pub unified_script: String,
    pub right_panel_default_visible: bool,
    pub id: String,
    pub background_color: String,
    pub reload_key: i32,
    pub html_content: String,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct RuntimeRootPropsInfo {
    pub tab: RuntimeTabInfo,
    pub is_left_panel_visible: bool,
    pub tabs: Vec<RuntimeTabInfo>,
    pub single_tab_mode: bool,
    pub is_right_panel_visible: bool,
    pub current_tab_id: String,
    pub container_height: i32,
    pub container_width: i32,
    pub app_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RuntimeSystemTabInfo {
    pub system_app_type: String,
}

#[derive(Debug, Clone)]
pub struct RuntimeSystemRootPropsInfo {
    pub tab: RuntimeSystemTabInfo,
    pub single_tab_mode: bool,
}

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("manifest is invalid: {0}")]
    InvalidJson(String),
    #[error("manifest is missing required field `{0}`")]
    MissingField(String),
    #[error("unsupported contract `{actual}`, expected `{expected}`")]
    UnsupportedContract { actual: String, expected: String },
    #[error("contract `{name}` version {actual} is newer than supported version {supported}")]
    ContractTooNew {
        name: String,
        actual: u32,
        supported: u32,
    },
    #[error("unknown system app type `{0}`")]
    UnknownSystemAppType(String),
    #[error("unknown app source type `{0}`")]
    UnknownAppSourceType(String),
    #[error("invalid Actr type `{0}`, expected `publisher/program@version`")]
    InvalidActrType(String),
    #[error("invalid actr URI scheme: {0}")]
    UriSchemeInvalid(String),
    #[error("invalid actr URI Realm domain: {0}")]
    UriDomainInvalid(String),
    #[error("invalid actr URI RealmId or ActrId: {0}")]
    UriLabelInvalid(String),
    #[error("legacy actr URI form is not supported: {0}")]
    UriLegacyForm(String),
    #[error("local actr Realm does not belong to this installation: {0}")]
    UriLocalRealmForeign(String),
    #[error("invalid installation id, expected 26 lowercase base32 characters")]
    InvalidInstallationId,
    #[error("authority descriptor is invalid: {0}")]
    AuthorityDescriptorInvalid(String),
    #[error("App Profile is invalid: {0}")]
    AppProfileInvalid(String),
    #[error("Realm '{0}' is retired")]
    RealmRetired(String),
}

impl From<AuthorityDescriptorError> for CoreError {
    fn from(error: AuthorityDescriptorError) -> Self {
        Self::AuthorityDescriptorInvalid(error.to_string())
    }
}

impl From<ActrUriError> for CoreError {
    fn from(error: ActrUriError) -> Self {
        Self::AuthorityDescriptorInvalid(error.to_string())
    }
}

impl From<AppProfileError> for CoreError {
    fn from(error: AppProfileError) -> Self {
        match error {
            AppProfileError::Retired(name) => Self::RealmRetired(name),
            other => Self::AppProfileInvalid(other.to_string()),
        }
    }
}

impl From<ManifestError> for CoreError {
    fn from(error: ManifestError) -> Self {
        match error {
            ManifestError::InvalidManifest(message) => Self::InvalidJson(message),
            ManifestError::UnsupportedContract { actual, expected } => {
                Self::UnsupportedContract { actual, expected }
            }
            ManifestError::ContractTooNew {
                name,
                actual,
                supported,
            } => Self::ContractTooNew {
                name,
                actual,
                supported,
            },
        }
    }
}

pub fn parse_actr_package_manifest(source: String) -> Result<ActrPackageManifestInfo, CoreError> {
    actr_package::parse_manifest_toml(&source)
        .map(ActrPackageManifestInfo::from)
        .map_err(CoreError::from)
}

pub fn validate_actr_package_manifest(source: String) -> Result<(), CoreError> {
    actr_package::parse_manifest_toml(&source)
        .map(|_| ())
        .map_err(CoreError::from)
}

pub fn actr_package_optional_capabilities(source: String) -> Result<Vec<String>, CoreError> {
    actr_package::parse_manifest_toml(&source)
        .map(|manifest| manifest.host.optional_capabilities)
        .map_err(CoreError::from)
}

pub fn verify_actr_package(
    archive: Vec<u8>,
    trusted_public_key: Vec<u8>,
) -> Result<VerifiedActrPackageInfo, ActrPackageVerificationError> {
    let public_key_bytes = <&[u8; PUBLIC_KEY_LENGTH]>::try_from(trusted_public_key.as_slice())
        .map_err(|_| {
            ActrPackageVerificationError::InvalidPublicKey(format!(
                "expected {PUBLIC_KEY_LENGTH} bytes, got {}",
                trusted_public_key.len()
            ))
        })?;
    let public_key = VerifyingKey::from_bytes(public_key_bytes)
        .map_err(|error| ActrPackageVerificationError::InvalidPublicKey(error.to_string()))?;

    let verified = actr_pack::verify_actr_package(&archive, &public_key)?;
    let workload_bytes = actr_pack::read_actr_workload(&archive, &verified)?;
    Ok(VerifiedActrPackageInfo {
        workload_profile: verified.manifest.workload.profile.clone(),
        manifest: verified.manifest.into(),
        workload_bytes,
    })
}

/// Parsed `actr://` Realm link or Actr address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActrUriInfo {
    /// Lowercase IDNA A-label domain, or `<installation-id>.actr.alt`.
    pub domain: String,
    pub realm_id: Option<String>,
    pub serial: Option<String>,
    /// Whether the link targets this installation's local Realm.
    pub is_local: bool,
    /// `https://<domain>/.well-known/actr`; `None` for a local Realm.
    pub discovery_url: Option<String>,
}

/// A trusted realm signing key from an accepted authority descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealmSigningKeyInfo {
    pub id: String,
    /// Base64 Ed25519 public key, as listed by the descriptor.
    pub public_key_base64: String,
    /// `active` or `retired`.
    pub status: String,
}

/// Validated authority descriptor for a Realm domain: the trusted realm
/// signing keys and the apps service location that feeds App Profile
/// discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorityDiscoveryInfo {
    pub apps_href: String,
    /// Sequence of the accepted `app_signing_keys` member.
    pub keys_sequence: u64,
    pub signing_keys: Vec<RealmSigningKeyInfo>,
    /// The accepted member serialized; pass back to `accept_app_profile`.
    pub signing_keys_json: String,
}

pub struct PinnedAuthorityInfo {
    pub descriptor: AuthorityDiscoveryInfo,
    pub pins_json: String,
}

pub struct AppProfileUpdateInfo {
    pub profile: Option<AppProfileInfo>,
    pub state_json: String,
    pub service_selection_key: String,
    pub front_selection_key: String,
    pub signing_key_id: String,
}

pub struct PinnedPublisherInfo {
    pub profile: PublisherProfileInfo,
    pub pins_json: String,
}

/// A dependency alias selected by the verified App Profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealmDependencyInfo {
    pub alias: String,
    pub target_package: String,
}

/// One archive entry in the verified App Profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalRealmFront {
    pub signing_key_id: String,
    pub allow_rebuild: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealmPackageInfo {
    pub reference: String,
    pub href: String,
    pub sha256: String,
    pub actr_type: String,
    pub dependencies: Vec<RealmDependencyInfo>,
    pub local_path: Option<LocalRealmFront>,
}

/// A verified App Profile: the package selection and endpoints that feed
/// package acquisition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppProfileInfo {
    /// Canonical Realm name `<realm_id>@<domain>`.
    pub realm_name: String,
    pub application_template_id: String,
    pub display_name: String,
    /// Always `active`; retired Realms are rejected.
    pub status: String,
    pub sequence: u64,
    pub primary_package: String,
    pub front_package: String,
    pub packages: Vec<RealmPackageInfo>,
    /// Front package: the archive this shell fetches and loads.
    pub package_href: String,
    /// Lowercase hex SHA-256 the Front package must match.
    pub package_sha256: String,
    /// Actr type `publisher/program@version` of the Front package.
    pub package_type: String,
    /// Service package: deployed and verified by the Service Host.
    pub service_href: String,
    pub service_sha256: String,
    pub service_type: String,
    /// Issuer endpoint that serves Actr credentials.
    pub issuer_url: String,
    /// Actr Facility Provider ID; a membership client binds to it.
    pub provider_id: String,
}

/// The Realm name carried by a `ri_` invite text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActrInviteInfo {
    pub realm_name: String,
}

/// A package signing key from a verified Publisher Profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublisherPackageKeyInfo {
    /// `actr-pub-` + 16 lowercase hex characters of the key digest.
    pub id: String,
    /// Base64 Ed25519 public key.
    pub public_key_base64: String,
    /// `active` or `retired`.
    pub status: String,
}

/// Verified Publisher Profile for a publisher domain: the package signing
/// keys that step 5 verifies the `.actr` package signature with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublisherProfileInfo {
    pub domain: String,
    pub storage_identity: Option<String>,
    pub profile_sequence: u64,
    /// RFC 3339; past this point the profile must be re-fetched.
    pub profile_expires_at: String,
    pub package_signing_keys: Vec<PublisherPackageKeyInfo>,
}

/// Generate a fresh installation id: 16 bytes from the OS CSPRNG encoded as
/// 26 unpadded lowercase RFC 4648 base32 characters.
pub fn generate_installation_id() -> String {
    use rand::RngCore;

    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    encode_base32_lowercase(&bytes)
}

/// Validate an installation id against the `.actr.alt` domain rules.
pub fn validate_installation_id(id: String) -> Result<(), CoreError> {
    let valid = id.len() == 26
        && id
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'2'..=b'7'));
    if valid {
        Ok(())
    } else {
        Err(CoreError::InvalidInstallationId)
    }
}

/// Lowercase RFC 4648 base32 without padding. 16 bytes yield exactly 26
/// characters, matching the shape `ActrUri::normalize_domain` accepts.
fn encode_base32_lowercase(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut output = String::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for &byte in bytes {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            output.push(ALPHABET[((buffer >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        output.push(ALPHABET[((buffer << (5 - bits)) & 0x1f) as usize] as char);
    }
    output
}

/// Parse and validate an `actr://` Realm link or Actr address.
///
/// Layer-0 verification-funnel step: zero network access. Delegates to
/// `realm_link::open_realm_link`, which validates installation ownership
/// and rejects authority-only URIs, then dispatches a matching local Realm
/// to `open_local` and a DNS Realm to `discover_remote`.
pub fn parse_actr_uri(uri: String, installation_id: String) -> Result<ActrUriInfo, CoreError> {
    realm_link::open_realm_link::<ActrUriInfo, CoreError>(
        &uri,
        &installation_id,
        |parsed| {
            Ok(ActrUriInfo {
                domain: parsed.domain().to_string(),
                realm_id: parsed.realm_id().map(ToOwned::to_owned),
                serial: parsed.serial().map(ToOwned::to_owned),
                is_local: parsed.is_local(),
                discovery_url: parsed.discovery_url(),
            })
        },
        |parsed| {
            Ok(ActrUriInfo {
                domain: parsed.domain().to_string(),
                realm_id: parsed.realm_id().map(ToOwned::to_owned),
                serial: parsed.serial().map(ToOwned::to_owned),
                is_local: false,
                discovery_url: parsed.discovery_url(),
            })
        },
    )
}

/// Validate an authority descriptor response for `domain` and extract the
/// trusted realm signing keys plus the realms service href.
pub fn accept_authority_descriptor(
    body: String,
    domain: String,
) -> Result<AuthorityDiscoveryInfo, CoreError> {
    Ok(accept_realm_authority(body, domain, None, None)?.descriptor)
}

pub fn pin_realm_authority(
    body: String,
    domain: String,
    previous_pins_json: Option<String>,
) -> Result<PinnedAuthorityInfo, CoreError> {
    let accepted = accept_realm_authority(body, domain, previous_pins_json, None)?;
    let mut descriptor = accepted.descriptor;
    descriptor.signing_keys_json = accepted.signed_keys_json;
    Ok(PinnedAuthorityInfo {
        descriptor,
        pins_json: accepted.pins_json,
    })
}

pub struct RealmAuthorityAcceptance {
    pub descriptor: AuthorityDiscoveryInfo,
    pub pins_json: String,
    pub signed_keys_json: String,
}

/// Apply the domain's persisted key pins before using its Realm signing keys.
pub fn accept_realm_authority(
    body: String,
    domain: String,
    previous_pins_json: Option<String>,
    legacy_signing_keys_json: Option<String>,
) -> Result<RealmAuthorityAcceptance, CoreError> {
    let invalid = CoreError::AuthorityDescriptorInvalid;

    let value = actr_protocol::signed_json::parse(body.as_bytes())
        .map_err(|error| invalid(format!("not valid JSON: {error}")))?;
    let descriptor: AuthorityDescriptor = serde_json::from_value(value.clone())
        .map_err(|error| invalid(format!("malformed descriptor: {error}")))?;

    let requested = ActrUri::from_domain(&domain)
        .map_err(|error| invalid(format!("invalid discovery domain: {error}")))?;
    descriptor.validate_for(&requested)?;

    let apps_href = descriptor
        .services
        .iter()
        .find(|link| {
            link.rel == APP_PROFILE_RELATION
                && link.protocol.as_deref() == Some(APP_PROFILE_PROTOCOL)
        })
        .ok_or_else(|| invalid("descriptor carries no compatible App Profile location".into()))?
        .href
        .clone();

    let member = value
        .get("app_signing_keys")
        .ok_or_else(|| invalid("descriptor carries no app_signing_keys".to_string()))?;
    let previous: Option<KeyPins> = match (previous_pins_json, legacy_signing_keys_json) {
        (Some(pins), _) => Some(
            serde_json::from_str(&pins)
                .map_err(|error| invalid(format!("malformed Realm signing key pins: {error}")))?,
        ),
        (None, Some(saved)) => legacy_realm_key_pins(&saved, member)?,
        (None, None) => None,
    };
    let (mut keys, outcome) = RealmSigningKeys::accept(member, previous.as_ref())?;
    let KeyPinOutcome::Accepted(pins) = outcome else {
        return Err(invalid("Realm signing identity changed".into()));
    };
    keys.keys = pins.signing_keys();
    Ok(RealmAuthorityAcceptance {
        signed_keys_json: member.to_string(),
        pins_json: serde_json::to_string(&pins).map_err(|error| {
            invalid(format!("cannot serialize Realm signing key pins: {error}"))
        })?,
        descriptor: AuthorityDiscoveryInfo {
            apps_href,
            keys_sequence: keys.sequence,
            signing_keys_json: serde_json::to_string(&keys)
                .map_err(|error| invalid(format!("cannot serialize signing keys: {error}")))?,
            signing_keys: keys
                .keys
                .iter()
                .map(|key| RealmSigningKeyInfo {
                    id: key.id.clone(),
                    public_key_base64: key.public_key.clone(),
                    status: format!("{:?}", key.status).to_lowercase(),
                })
                .collect(),
        },
    })
}

fn legacy_realm_key_pins(
    saved: &str,
    candidate: &serde_json::Value,
) -> Result<Option<KeyPins>, CoreError> {
    let invalid =
        |error: serde_json::Error| CoreError::AuthorityDescriptorInvalid(error.to_string());
    let saved = actr_protocol::signed_json::parse(saved.as_bytes()).map_err(invalid)?;
    if let Ok((_, KeyPinOutcome::Accepted(pins))) = RealmSigningKeys::accept(&saved, None) {
        return Ok(Some(pins));
    }

    // The old Host stored typed keys after verification. This can omit signed
    // extension members, so preserve the cached trust and sequence for migration.
    let saved: RealmSigningKeys = serde_json::from_value(saved).map_err(invalid)?;
    saved.validate()?;
    let candidate: RealmSigningKeys = serde_json::from_value(candidate.clone()).map_err(invalid)?;
    if candidate.sequence == saved.sequence {
        if candidate == saved {
            return Ok(None); // Verify the exact saved signature on the full candidate.
        }
        return Err(CoreError::AuthorityDescriptorInvalid(
            "Realm signing keys changed at the saved sequence".into(),
        ));
    }
    Ok(Some(KeyPins {
        sequence: saved.sequence,
        digest: String::new(), // Equal sequences were handled using the saved signature.
        keys: saved
            .keys
            .into_iter()
            .map(|key| PinnedKey {
                id: key.id,
                public_key: key.public_key,
                status: match key.status {
                    KeyStatus::Active => PinnedStatus::Active,
                    KeyStatus::Retired => PinnedStatus::Retired,
                },
            })
            .collect(),
    }))
}

fn decode_key_pins(pins: Option<&str>) -> Result<Option<KeyPins>, CoreError> {
    pins.map(serde_json::from_str)
        .transpose()
        .map_err(|e| CoreError::AuthorityDescriptorInvalid(format!("invalid saved key pins: {e}")))
}

fn encode_key_pins(outcome: KeyPinOutcome) -> Result<String, CoreError> {
    let KeyPinOutcome::Accepted(pins) = outcome else {
        return Err(CoreError::AuthorityDescriptorInvalid(
            "signing identity changed".into(),
        ));
    };
    serde_json::to_string(&pins).map_err(|e| CoreError::AuthorityDescriptorInvalid(e.to_string()))
}

/// Validate an App Profile response for `realm_name` and extract the
/// package selection.
pub fn accept_app_profile(
    body: String,
    realm_name: String,
    signing_keys_json: String,
) -> Result<AppProfileInfo, CoreError> {
    let profile = verify_app_profile(&body, &realm_name, &signing_keys_json)?.0;
    if profile.app.status != AppStatus::Active {
        return Err(CoreError::RealmRetired(profile.app.name.clone()));
    }
    app_profile_info(&profile)
}

fn verify_app_profile(
    body: &str,
    realm_name: &str,
    signing_keys_json: &str,
) -> Result<(AppProfile, RealmSigningKeys), CoreError> {
    let keys: RealmSigningKeys = serde_json::from_str(signing_keys_json).map_err(|error| {
        CoreError::AppProfileInvalid(format!("malformed signing keys: {error}"))
    })?;
    let profile = AppProfile::verify(body.as_bytes(), realm_name, &keys)?;
    Ok((profile, keys))
}

pub struct AppProfileAcceptance {
    /// A valid retired Profile has no package selection to load.
    pub profile: Option<AppProfileInfo>,
    pub body: String,
    pub signing_key_id: String,
    /// The newest accepted document for each still-trusted signer.
    pub baseline_documents: Vec<String>,
}

/// Verify the next Profile against the newest baseline whose signer remains
/// trusted by the currently pinned authority. Revoked signers lose their
/// Profile baselines, including retirement and sequence information.
pub fn accept_app_profile_successor(
    body: String,
    realm_name: String,
    signing_keys_json: String,
    previous_documents: Vec<String>,
) -> Result<AppProfileAcceptance, CoreError> {
    let invalid = |error: serde_json::Error| CoreError::AppProfileInvalid(error.to_string());
    let keys: RealmSigningKeys = serde_json::from_str(&signing_keys_json).map_err(invalid)?;
    let profile = AppProfile::verify(body.as_bytes(), &realm_name, &keys)?;
    let mut verified = trusted_realm_baselines(previous_documents, &realm_name, &keys)?;
    if let Some((previous, _)) = verified.values().max_by_key(|(doc, _)| doc.sequence) {
        previous.check_successor(&profile)?;
    }
    verified.insert(
        profile.signature.key_id.clone(),
        (profile.clone(), body.clone()),
    );
    app_profile_acceptance(&profile, body, verified)
}

/// Reconcile cached Profiles immediately after a pinned authority update.
/// A revoked signer is discarded even when no replacement Profile is available.
pub fn recover_app_profile_baseline(
    realm_name: String,
    signing_keys_json: String,
    previous_documents: Vec<String>,
) -> Result<Option<AppProfileAcceptance>, CoreError> {
    let keys: RealmSigningKeys = serde_json::from_str(&signing_keys_json)
        .map_err(|error| CoreError::AppProfileInvalid(error.to_string()))?;
    let verified = trusted_realm_baselines(previous_documents, &realm_name, &keys)?;
    let Some((profile, body)) = verified
        .values()
        .max_by_key(|(doc, _)| doc.sequence)
        .cloned()
    else {
        return Ok(None);
    };
    app_profile_acceptance(&profile, body, verified).map(Some)
}

type RealmBaselines = std::collections::BTreeMap<String, (AppProfile, String)>;

fn trusted_realm_baselines(
    previous_documents: Vec<String>,
    realm_name: &str,
    keys: &RealmSigningKeys,
) -> Result<RealmBaselines, CoreError> {
    let invalid = |error: serde_json::Error| CoreError::AppProfileInvalid(error.to_string());
    let mut verified = RealmBaselines::new();
    for document in previous_documents {
        let value = actr_protocol::signed_json::parse(document.as_bytes()).map_err(invalid)?;
        let signer = value["signature"]["key_id"]
            .as_str()
            .ok_or_else(|| CoreError::AppProfileInvalid("missing saved Profile signer".into()))?;
        if keys.keys.iter().any(|key| key.id == signer) {
            let accepted = AppProfile::verify(document.as_bytes(), realm_name, keys)?;
            if verified
                .get(signer)
                .is_none_or(|(saved, _)| accepted.sequence > saved.sequence)
            {
                verified.insert(signer.into(), (accepted, document));
            }
        }
    }
    Ok(verified)
}

fn app_profile_acceptance(
    profile: &AppProfile,
    body: String,
    verified: RealmBaselines,
) -> Result<AppProfileAcceptance, CoreError> {
    let info = (profile.app.status == AppStatus::Active)
        .then(|| app_profile_info(profile))
        .transpose()?;
    Ok(AppProfileAcceptance {
        profile: info,
        body,
        signing_key_id: profile.signature.key_id.clone(),
        baseline_documents: verified
            .into_values()
            .map(|(_, document)| document)
            .collect(),
    })
}

fn app_profile_info(profile: &AppProfile) -> Result<AppProfileInfo, CoreError> {
    let selection = profile.selection.as_ref().ok_or_else(|| {
        CoreError::AppProfileInvalid("active Realm has no package selection".to_string())
    })?;
    let (service, front) = selection
        .selected()
        .map_err(|error| CoreError::AppProfileInvalid(format!("package selection: {error}")))?;

    Ok(AppProfileInfo {
        realm_name: profile.app.name.clone(),
        application_template_id: profile.app.application_template_id.clone(),
        display_name: profile.app.display_name.clone(),
        status: "active".to_string(),
        sequence: profile.sequence,
        primary_package: selection.primary_package.clone(),
        front_package: selection.front_package.clone(),
        packages: selection
            .packages
            .iter()
            .map(|(reference, package)| RealmPackageInfo {
                reference: reference.clone(),
                href: package.href.clone(),
                sha256: package.sha256.clone(),
                actr_type: package.r#type.clone(),
                dependencies: package
                    .dependencies
                    .iter()
                    .map(|(alias, target)| RealmDependencyInfo {
                        alias: alias.clone(),
                        target_package: target.clone(),
                    })
                    .collect(),
                local_path: package.local_path.as_ref().map(|local| LocalRealmFront {
                    signing_key_id: local.signing_key_id.clone(),
                    allow_rebuild: local.allow_rebuild,
                }),
            })
            .collect(),
        package_href: front.href.clone(),
        package_sha256: front.sha256.clone(),
        package_type: front.r#type.clone(),
        service_href: service.href.clone(),
        service_sha256: service.sha256.clone(),
        service_type: service.r#type.clone(),
        issuer_url: profile.issuer.url.clone(),
        provider_id: profile.provider.id.clone(),
    })
}

#[derive(serde::Deserialize, serde::Serialize)]
struct AppProfileSnapshot {
    document: String,
    digests: BTreeMap<String, String>,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct AppProfileTrust {
    #[serde(flatten)]
    current: AppProfileSnapshot,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    history: Vec<AppProfileSnapshot>,
}

fn verify_profile_authority_pins(signing_keys_json: &str, pins: &KeyPins) -> Result<(), CoreError> {
    let invalid = CoreError::AuthorityDescriptorInvalid;
    let member = actr_protocol::signed_json::parse(signing_keys_json.as_bytes())
        .map_err(|error| invalid(format!("malformed signing keys: {error}")))?;
    let (_, outcome) = RealmSigningKeys::accept(&member, Some(pins))?;
    if !matches!(outcome, KeyPinOutcome::Accepted(verified) if &verified == pins) {
        return Err(invalid(
            "the signing keys do not match the pinned Realm authority".into(),
        ));
    }
    Ok(())
}

fn trusted_app_profile_snapshots(
    saved: AppProfileTrust,
    realm_name: &str,
    keys: &RealmSigningKeys,
    pins: Option<&KeyPins>,
    installed_profile_json: Option<String>,
) -> Result<BTreeMap<String, (AppProfile, AppProfileSnapshot)>, CoreError> {
    let invalid = CoreError::AppProfileInvalid;
    if saved.history.len() >= MAX_SIGNING_KEYS {
        return Err(invalid("too many saved App Profile snapshots".into()));
    }
    let mut signers = BTreeSet::new();
    let mut trusted = BTreeMap::new();
    let mut current_was_revoked = false;
    for (index, snapshot) in std::iter::once(saved.current)
        .chain(saved.history)
        .enumerate()
    {
        if snapshot.digests.values().any(|digest| {
            digest.len() != 64
                || !digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }) {
            return Err(invalid(
                "invalid package digest in a saved App Profile snapshot".into(),
            ));
        }
        let document = snapshot.document.as_bytes();
        let value = actr_protocol::signed_json::parse(document)
            .map_err(|error| invalid(format!("invalid saved App Profile: {error}")))?;
        let signer = value["signature"]["key_id"]
            .as_str()
            .ok_or_else(|| invalid("the saved App Profile has no signing key".into()))?;
        if !signers.insert(signer.to_owned()) {
            return Err(invalid(
                "duplicate signer in saved App Profile history".into(),
            ));
        }
        if let Some(pins) = pins {
            let pinned = pins.keys.iter().find(|key| key.id == signer).ok_or_else(|| {
                invalid("the accepted App Profile is no longer verifiable under the pinned authority".into())
            })?;
            if pinned.status == PinnedStatus::Removed {
                AppProfile::verify_revoked_snapshot(document, realm_name, pinned).map_err(
                    |error| invalid(format!("invalid revoked App Profile snapshot: {error}")),
                )?;
                if index == 0 {
                    current_was_revoked = true;
                }
                continue;
            }
        }
        let profile =
            AppProfile::verify_saved_snapshot(document, realm_name, keys).map_err(|error| {
                invalid(format!(
                    "the accepted App Profile is no longer verifiable: {error}"
                ))
            })?;
        trusted.insert(signer.to_owned(), (profile, snapshot));
    }
    // Older Hosts kept only the latest acceptance and the installed Profile.
    // The installed snapshot is a usable fallback only under a still-trusted key.
    if current_was_revoked
        && let Some(document) = installed_profile_json
        && let Ok(profile) =
            AppProfile::verify_saved_snapshot(document.as_bytes(), realm_name, keys)
        && pins.is_some_and(|pins| {
            pins.keys.iter().any(|key| {
                key.id == profile.signature.key_id && key.status != PinnedStatus::Removed
            })
        })
        && trusted
            .get(&profile.signature.key_id)
            .is_none_or(|(accepted, _)| accepted.sequence < profile.sequence)
    {
        let digests = profile
            .selection
            .as_ref()
            .into_iter()
            .flat_map(|selection| selection.packages.values())
            .filter_map(|package| {
                package
                    .fixed_digest()
                    .map(|digest| (package.r#type.clone(), digest.to_owned()))
            })
            .collect();
        trusted.insert(
            profile.signature.key_id.clone(),
            (profile, AppProfileSnapshot { document, digests }),
        );
    }
    Ok(trusted)
}

/// Accept a signed revision without changing the package currently running.
/// The caller persists the returned state before attempting to load the Front.
/// Revocation recovery requires the current confirmed pins from `pin_realm_authority`.
/// A previously installed Profile can supply a fallback for older saved state.
pub fn accept_app_profile_update(
    body: String,
    realm_name: String,
    signing_keys_json: String,
    previous_state_json: Option<String>,
    authority_pins_json: Option<String>,
    installed_profile_json: Option<String>,
) -> Result<AppProfileUpdateInfo, CoreError> {
    let invalid = CoreError::AppProfileInvalid;
    let (candidate, keys) = verify_app_profile(&body, &realm_name, &signing_keys_json)?;
    let pins = decode_key_pins(authority_pins_json.as_deref())?;
    if let Some(pins) = &pins {
        verify_profile_authority_pins(&signing_keys_json, pins)?;
        if !pins
            .keys
            .iter()
            .any(|key| key.id == candidate.signature.key_id && key.status != PinnedStatus::Removed)
        {
            return Err(invalid(
                "App Profile signer is not trusted by the pinned authority".into(),
            ));
        }
    }
    let mut snapshots = if let Some(saved) = previous_state_json {
        let previous: AppProfileTrust = serde_json::from_str(&saved)
            .map_err(|e| invalid(format!("invalid saved App Profile: {e}")))?;
        trusted_app_profile_snapshots(
            previous,
            &realm_name,
            &keys,
            pins.as_ref(),
            installed_profile_json,
        )?
    } else {
        BTreeMap::new()
    };
    let mut digests = if let Some((baseline, snapshot)) = snapshots
        .values()
        .max_by_key(|(profile, _)| profile.sequence)
    {
        baseline.check_successor(&candidate)?;
        snapshot.digests.clone()
    } else {
        BTreeMap::new()
    };
    let (profile, service_selection_key, front_selection_key) =
        if candidate.app.status == AppStatus::Active {
            let selection = candidate
                .selection
                .as_ref()
                .ok_or_else(|| invalid("active Realm has no package selection".into()))?;
            for package in selection.packages.values() {
                let Some(digest) = package.fixed_digest() else {
                    continue;
                };
                let pinned = digests
                    .entry(package.r#type.clone())
                    .or_insert_with(|| digest.to_owned());
                if pinned.as_str() != digest {
                    return Err(invalid(format!(
                        "digest changed for immutable package {}",
                        package.r#type
                    )));
                }
            }
            (
                Some(app_profile_info(&candidate)?),
                selected_package_key(selection, &selection.primary_package)?,
                selected_package_key(selection, &selection.front_package)?,
            )
        } else {
            (None, String::new(), String::new())
        };
    snapshots.remove(&candidate.signature.key_id);
    let state_json = serde_json::to_string(&AppProfileTrust {
        current: AppProfileSnapshot {
            document: body,
            digests,
        },
        history: snapshots
            .into_values()
            .map(|(_, snapshot)| snapshot)
            .collect(),
    })
    .map_err(|e| invalid(e.to_string()))?;
    Ok(AppProfileUpdateInfo {
        profile,
        state_json,
        service_selection_key,
        front_selection_key,
        signing_key_id: candidate.signature.key_id,
    })
}

fn selected_package_key(
    selection: &actr_protocol::app_profile::AppPackageSelection,
    root: &str,
) -> Result<String, CoreError> {
    let mut pending = vec![root];
    let mut packages = std::collections::BTreeMap::new();
    while let Some(reference) = pending.pop() {
        if packages.contains_key(reference) {
            continue;
        }
        let package = selection
            .packages
            .get(reference)
            .ok_or_else(|| CoreError::AppProfileInvalid(format!("unknown package {reference}")))?;
        let local_source = package
            .local_path
            .as_ref()
            .map(|policy| (&package.href, policy));
        packages.insert(
            reference,
            (
                &package.r#type,
                &package.sha256,
                &package.dependencies,
                local_source,
            ),
        );
        pending.extend(package.dependencies.values().map(String::as_str));
    }
    let bytes = serde_json::to_vec(&(root, packages))
        .map_err(|e| CoreError::AppProfileInvalid(e.to_string()))?;
    Ok(hex_digest(&bytes))
}

/// Verify the Publisher's inline Profile and key continuity before trusting
/// any signing keys for a candidate Front.
pub fn pin_realm_front_publisher(
    body: String,
    domain: String,
    previous_pins_json: Option<String>,
) -> Result<PinnedPublisherInfo, CoreError> {
    let invalid = CoreError::AuthorityDescriptorInvalid;
    let value = actr_protocol::signed_json::parse(body.as_bytes())
        .map_err(|e| invalid(format!("not valid JSON: {e}")))?;
    let descriptor: AuthorityDescriptor = serde_json::from_value(value)
        .map_err(|e| invalid(format!("malformed Publisher descriptor: {e}")))?;
    let uri = ActrUri::from_domain(&domain).map_err(|e| invalid(e.to_string()))?;
    descriptor.validate_for(&uri)?;
    let publisher = descriptor
        .publisher
        .ok_or_else(|| invalid("missing Publisher Profile".into()))?;
    let previous = decode_key_pins(previous_pins_json.as_deref())?;
    let (keys, outcome) = publisher.accept(
        &domain,
        std::time::SystemTime::now().into(),
        previous.as_ref(),
    )?;
    let package_signing_keys = keys
        .keys
        .iter()
        .filter(|key| key.verification_key().is_ok())
        .map(|key| PublisherPackageKeyInfo {
            id: key.id.clone(),
            public_key_base64: key.public_key.clone(),
            status: format!("{:?}", key.status).to_lowercase(),
        })
        .collect();
    Ok(PinnedPublisherInfo {
        profile: PublisherProfileInfo {
            domain,
            storage_identity: None,
            profile_sequence: keys.sequence,
            profile_expires_at: keys.profile_expires_at,
            package_signing_keys,
        },
        pins_json: encode_key_pins(outcome)?,
    })
}

/// Legacy field parser; this does not establish signature or key-history trust.
/// Storage callers use `GuestLocalStorage::accept_publisher_profile` instead.
pub fn accept_publisher_profile(
    body: String,
    domain: String,
) -> Result<PublisherProfileInfo, CoreError> {
    let invalid = |reason: String| {
        CoreError::AuthorityDescriptorInvalid(format!(
            "publisher information for '{domain}' is unusable: {reason}"
        ))
    };

    let value: serde_json::Value =
        serde_json::from_str(&body).map_err(|error| invalid(format!("not valid JSON: {error}")))?;
    let publisher = value
        .get("publisher")
        .ok_or_else(|| invalid("descriptor carries no publisher profile".into()))?;
    let keys = publisher
        .get("keys")
        .and_then(|keys| keys.as_array())
        .ok_or_else(|| invalid("publisher profile carries no signing keys".into()))?;

    let package_signing_keys: Vec<PublisherPackageKeyInfo> = keys
        .iter()
        .filter_map(|key| {
            Some(PublisherPackageKeyInfo {
                id: key.get("id")?.as_str()?.to_string(),
                public_key_base64: key.get("public_key")?.as_str()?.to_string(),
                status: key.get("status")?.as_str()?.to_string(),
            })
        })
        .collect();

    Ok(PublisherProfileInfo {
        domain,
        storage_identity: None,
        profile_sequence: publisher
            .get("sequence")
            .and_then(|value| value.as_u64())
            .unwrap_or(0),
        profile_expires_at: publisher
            .get("profile_expires_at")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string(),
        package_signing_keys,
    })
}

/// Authenticate Publisher keys used for a locally selected Realm archive.
pub fn verify_realm_package_publisher(
    body: String,
    domain: String,
) -> Result<PublisherProfileInfo, CoreError> {
    Ok(accept_realm_package_publisher(body, domain, None)?.profile)
}

pub struct PublisherProfileAcceptance {
    pub profile: PublisherProfileInfo,
    pub pins_json: String,
}

/// Authenticate the Publisher Profile and advance the Host's pins only when
/// the sequence and Profile signing key transitions are valid.
pub fn accept_realm_package_publisher(
    body: String,
    domain: String,
    previous_pins_json: Option<String>,
) -> Result<PublisherProfileAcceptance, CoreError> {
    let invalid = |error: &dyn std::fmt::Display| {
        CoreError::AuthorityDescriptorInvalid(format!("invalid Publisher {domain}: {error}"))
    };
    let value = actr_protocol::signed_json::parse(body.as_bytes()).map_err(|e| invalid(&e))?;
    let descriptor: AuthorityDescriptor = serde_json::from_value(value).map_err(|e| invalid(&e))?;
    let uri = ActrUri::from_domain(&domain).map_err(|e| invalid(&e))?;
    descriptor.validate_for(&uri).map_err(|e| invalid(&e))?;
    let publisher = descriptor
        .publisher
        .ok_or_else(|| invalid(&"missing Publisher Profile"))?;
    let previous: Option<KeyPins> = previous_pins_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| invalid(&e))?;
    let (keys, outcome) = publisher
        .accept(
            &domain,
            std::time::SystemTime::now().into(),
            previous.as_ref(),
        )
        .map_err(|e| invalid(&e))?;
    let KeyPinOutcome::Accepted(pins) = outcome else {
        return Err(invalid(&"Publisher signing identity changed"));
    };
    let pins_json = serde_json::to_string(&pins).map_err(|e| invalid(&e))?;
    let package_signing_keys = keys
        .keys
        .into_iter()
        .filter(|key| key.verification_key().is_ok())
        .map(|key| PublisherPackageKeyInfo {
            id: key.id,
            public_key_base64: key.public_key,
            status: match key.status {
                actr_protocol::KeyStatus::Active => "active",
                actr_protocol::KeyStatus::Retired => "retired",
            }
            .into(),
        })
        .collect();
    Ok(PublisherProfileAcceptance {
        profile: PublisherProfileInfo {
            domain,
            storage_identity: None,
            profile_sequence: keys.sequence,
            profile_expires_at: keys.profile_expires_at,
            package_signing_keys,
        },
        pins_json,
    })
}

pub fn decode_actr_invite(invite_text: String) -> Result<ActrInviteInfo, CoreError> {
    let invite = RealmInvite::decode(&invite_text).map_err(|error| {
        CoreError::AuthorityDescriptorInvalid(format!("invalid invite: {error}"))
    })?;
    Ok(ActrInviteInfo {
        realm_name: invite.realm,
    })
}

/// Verify a downloaded or user-authorized Front archive against its dependency selections.
/// The Profile metadata must come from `accept_app_profile`. Supply local bytes
/// only after obtaining the user's file grant.
pub fn verify_realm_front_package(
    archive: Vec<u8>,
    trusted_public_key: Vec<u8>,
    profile: AppProfileInfo,
) -> Result<VerifiedActrPackageInfo, ActrPackageVerificationError> {
    verify_realm_front(archive, trusted_public_key, profile, None).map(|(front, _)| front)
}

pub struct VerifiedLocalRealmFrontInfo {
    pub front: VerifiedActrPackageInfo,
    pub service_public_key: Vec<u8>,
}

/// A local Front is verified against the authenticated Service archive as well
/// as its own Publisher. The caller supplies bytes from the user's file grant.
pub fn verify_local_realm_front_package(
    archive: Vec<u8>,
    trusted_public_key: Vec<u8>,
    profile: AppProfileInfo,
    service_archive: Vec<u8>,
    service_public_keys: Vec<Vec<u8>>,
) -> Result<VerifiedLocalRealmFrontInfo, ActrPackageVerificationError> {
    let (front, service_key) = verify_realm_front(
        archive,
        trusted_public_key,
        profile,
        Some((service_archive, service_public_keys)),
    )?;
    Ok(VerifiedLocalRealmFrontInfo {
        front,
        service_public_key: service_key.expect("verified local Front has a verified Service"),
    })
}

fn realm_verifying_key(bytes: &[u8]) -> Result<VerifyingKey, ActrPackageVerificationError> {
    let bytes = <&[u8; PUBLIC_KEY_LENGTH]>::try_from(bytes)
        .map_err(|_| ActrPackageVerificationError::InvalidPublicKey("expected 32 bytes".into()))?;
    VerifyingKey::from_bytes(bytes)
        .map_err(|error| ActrPackageVerificationError::InvalidPublicKey(error.to_string()))
}

fn verify_realm_front(
    archive: Vec<u8>,
    trusted_public_key: Vec<u8>,
    profile: AppProfileInfo,
    local_service: Option<(Vec<u8>, Vec<Vec<u8>>)>,
) -> Result<(VerifiedActrPackageInfo, Option<Vec<u8>>), ActrPackageVerificationError> {
    use actr_protocol::app_profile::{AppPackageSelection, AppProfilePackage};
    use std::collections::BTreeMap;
    let invalid = |message: String| actr_pack::PackError::InvalidPackage(message);
    let public_key = realm_verifying_key(&trusted_public_key)?;
    let selection = AppPackageSelection {
        primary_package: profile.primary_package,
        front_package: profile.front_package,
        packages: profile
            .packages
            .into_iter()
            .map(|package| {
                (
                    package.reference,
                    AppProfilePackage {
                        href: package.href,
                        sha256: package.sha256,
                        r#type: package.actr_type,
                        dependencies: package
                            .dependencies
                            .into_iter()
                            .map(|dep| (dep.alias, dep.target_package))
                            .collect(),
                        local_path: package.local_path.map(|local| {
                            actr_protocol::app_profile::LocalRealmFront {
                                signing_key_id: local.signing_key_id,
                                allow_rebuild: local.allow_rebuild,
                            }
                        }),
                        extensions: BTreeMap::new(),
                    },
                )
            })
            .collect(),
    };
    selection.check().map_err(invalid)?;
    let reference = &selection.packages[&selection.front_package];
    if local_service.is_some() && reference.local_path.is_none() {
        return Err(
            invalid("Front archive source differs from the verified App Profile".into()).into(),
        );
    }
    if reference
        .fixed_digest()
        .is_some_and(|digest| hex_digest(&archive) != digest)
    {
        return Err(
            invalid("Front archive digest differs from the verified App Profile".into()).into(),
        );
    }
    let verified = actr_pack::verify_actr_package(&archive, &public_key)?;
    if let Some(local) = &reference.local_path
        && verified.manifest.signature.key_id != local.signing_key_id
    {
        return Err(
            invalid("Front signing key differs from the verified App Profile".into()).into(),
        );
    }
    let service_key = if let Some((service_bytes, service_public_keys)) = local_service {
        let service = &selection.packages[&selection.primary_package];
        if hex_digest(&service_bytes) != service.sha256 {
            return Err(invalid(
                "Service archive digest differs from the verified App Profile".into(),
            )
            .into());
        }
        let manifest = actr_pack::read_runtime_manifest(&service_bytes)?;
        let service_public_key = service_public_keys
            .iter()
            .find(|key| manifest.signing_key_id() == Some(actr_pack::compute_key_id(key).as_str()))
            .ok_or_else(|| invalid("Service signing key is not trusted by its Publisher".into()))?;
        let service_key = realm_verifying_key(service_public_key)?;
        let verified_service = actr_pack::verify_actr_package(&service_bytes, &service_key)?;
        if verified_service.manifest.actr_type() != service.r#type {
            return Err(
                invalid("Service type differs from the verified App Profile".into()).into(),
            );
        }
        actr_pack::realm::check_realm_pair(&verified_service.manifest, &verified.manifest)?;
        if service
            .dependencies
            .values()
            .any(|target| target == &selection.front_package)
        {
            let service_lock = realm_locked_types(&service_bytes, &verified_service.manifest)?;
            actr_pack::realm::check_realm_dependencies_to(
                &selection,
                &selection.primary_package,
                &verified_service.manifest,
                &selection.front_package,
                &verified.manifest,
                &service_lock,
            )?;
        }
        Some(service_public_key.clone())
    } else {
        None
    };
    let locked_types = realm_locked_types(&archive, &verified.manifest)?;
    actr_pack::realm::check_realm_package_dependencies(
        &selection,
        &selection.front_package,
        &verified.manifest,
        &locked_types,
    )?;
    let workload_bytes = actr_pack::read_actr_workload(&archive, &verified)?;
    Ok((
        VerifiedActrPackageInfo {
            workload_profile: verified.manifest.workload.profile.clone(),
            manifest: verified.manifest.into(),
            workload_bytes,
        },
        service_key,
    ))
}

fn realm_locked_types(
    archive: &[u8],
    manifest: &actr_pack::ActrPackageManifest,
) -> Result<std::collections::BTreeMap<String, String>, ActrPackageVerificationError> {
    let invalid = actr_pack::PackError::InvalidPackage;
    let mut locked_types = std::collections::BTreeMap::new();
    for file in &manifest.files {
        if file.role != "lock" {
            continue;
        }
        if file.path != "manifest.lock.toml" {
            return Err(invalid("dependency lock must be manifest.lock.toml".into()).into());
        }
        let raw = manifest.read_declared_file(archive, &file.path, 1024 * 1024)?;
        let source = std::str::from_utf8(&raw).map_err(|error| invalid(error.to_string()))?;
        let lock = source
            .parse::<actr_config::LockFile>()
            .map_err(|error| invalid(error.to_string()))?;
        lock.validate_aliases()
            .map_err(|error| invalid(error.to_string()))?;
        locked_types.extend(
            lock.dependencies
                .into_iter()
                .map(|entry| (entry.alias, entry.actr_type)),
        );
    }
    Ok(locked_types)
}

fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn evaluate_contract(name: Option<String>, version: u32) -> ContractGateInfo {
    let contract = name.map(|name| Contract { name, version });
    let gate = actr_package::evaluate_contract(contract.as_ref());

    ContractGateInfo {
        status: gate.status.into(),
        blocked_reason: gate.blocked_reason,
    }
}

pub fn extract_app_id_from_url(url: String) -> Option<String> {
    actr_package::extract_app_id_from_url(&url)
}

pub fn normalize_path(path: String) -> String {
    actr_package::normalize_path(&path)
}

pub fn relative_path_from(absolute_path: String, base_dir: String) -> String {
    actr_package::relative_path_from(&absolute_path, &base_dir)
}

pub fn is_asset_path(path: String) -> bool {
    actr_package::is_asset_path(&path)
}

pub fn normalize_integrity_algorithm(raw: String) -> Option<String> {
    actr_package::normalize_integrity_algorithm(&raw).map(ToOwned::to_owned)
}

pub fn normalize_integrity_path(path: String) -> Option<String> {
    actr_package::normalize_integrity_path(&path)
}

pub fn normalize_sha256_hex(hash: String) -> Option<String> {
    actr_package::normalize_sha256_hex(&hash)
}

pub fn stable_content_fingerprint(input: String) -> String {
    let digest = Sha256::digest(input.as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn create_actr_integrity_plan(
    manifest_toml: String,
) -> Result<Option<PackageIntegrityPlanInfo>, CoreError> {
    let manifest = actr_package::parse_manifest_toml(&manifest_toml).map_err(CoreError::from)?;
    actr_package::build_integrity_plan(&manifest)
        .map(PackageIntegrityPlanInfo::from)
        .map(Some)
        .map_err(CoreError::from)
}

pub fn parse_system_app_type(raw: String) -> Option<String> {
    SystemAppType::try_from(raw.as_str())
        .ok()
        .map(|kind| kind.as_str().to_string())
}

pub fn system_app_info(raw: String) -> Result<SystemAppInfo, CoreError> {
    let kind = SystemAppType::try_from(raw.as_str())
        .map_err(|_| CoreError::UnknownSystemAppType(raw.clone()))?;

    Ok(SystemAppInfo {
        kind: kind.as_str().to_string(),
        title: kind.title().to_string(),
        about_url: kind.about_url().to_string(),
    })
}

pub fn system_app_type_bookmarks() -> String {
    SystemAppType::Bookmarks.as_str().to_string()
}

pub fn system_app_type_settings() -> String {
    SystemAppType::Settings.as_str().to_string()
}

pub fn system_app_type_global_search() -> String {
    SystemAppType::GlobalSearch.as_str().to_string()
}

pub fn parse_app_source_type(raw: String) -> Option<String> {
    AppSourceType::try_from(raw.as_str())
        .ok()
        .map(|kind| kind.as_str().to_string())
}

pub fn app_source_type_info(raw: String) -> Result<AppSourceTypeInfo, CoreError> {
    let kind = AppSourceType::try_from(raw.as_str())
        .map_err(|_| CoreError::UnknownAppSourceType(raw.clone()))?;

    Ok(AppSourceTypeInfo {
        kind: kind.as_str().to_string(),
        display_name: kind.display_name().to_string(),
    })
}

pub fn app_source_type_downloaded() -> String {
    AppSourceType::Downloaded.as_str().to_string()
}

pub fn app_source_type_local_dev() -> String {
    AppSourceType::LocalDev.as_str().to_string()
}

pub fn browser_search_engine_default_id() -> String {
    browser::DEFAULT_SEARCH_ENGINE_ID.to_string()
}

pub fn browser_search_engines() -> Vec<BrowserSearchEngineInfo> {
    browser::SEARCH_ENGINES
        .iter()
        .copied()
        .map(BrowserSearchEngineInfo::from)
        .collect()
}

pub fn browser_search_engine_info(engine_id: Option<String>) -> BrowserSearchEngineInfo {
    browser::search_engine_info(engine_id.as_deref()).into()
}

pub fn browser_search_engine_normalize_id(engine_id: Option<String>) -> String {
    browser::normalize_search_engine_id(engine_id.as_deref()).to_string()
}

pub fn browser_search_url(query: String, engine_id: Option<String>) -> String {
    browser::browser_search_url(&query, engine_id.as_deref())
}

pub fn browser_data_contract() -> BrowserDataContractInfo {
    BrowserDataContractInfo {
        schema_version: browser_data::BROWSER_DATA_SCHEMA_VERSION,
        max_history_items: browser_data::MAX_HISTORY_ITEMS as u32,
        max_bookmark_items: browser_data::MAX_BOOKMARK_ITEMS as u32,
        max_session_tabs: browser_data::MAX_SESSION_TABS as u32,
        max_title_length: browser_data::MAX_TITLE_LENGTH as u32,
        home_address: browser_data::HOME_ADDRESS.to_string(),
        history_address: browser_data::HISTORY_ADDRESS.to_string(),
        bookmarks_address: browser_data::BOOKMARKS_ADDRESS.to_string(),
    }
}

pub fn browser_history_snapshot_normalize_json(snapshot_json: String) -> String {
    browser_data::normalize_history_snapshot_json(&snapshot_json)
}

pub fn browser_bookmark_snapshot_normalize_json(snapshot_json: String) -> String {
    browser_data::normalize_bookmark_snapshot_json(&snapshot_json)
}

pub fn browser_session_snapshot_normalize_json(snapshot_json: String) -> String {
    browser_data::normalize_session_snapshot_json(&snapshot_json)
}

pub fn browser_session_home_snapshot_json() -> String {
    browser_data::home_session_snapshot_json()
}

pub fn browser_storage_schema() -> BrowserStorageSchemaInfo {
    BrowserStorageSchemaInfo {
        schema_version: browser_data::BROWSER_STORAGE_SCHEMA_VERSION,
        database_name: browser_data::BROWSER_STORAGE_DATABASE_NAME.to_string(),
        table_names: browser_storage_table_names(),
        statements: browser_storage_schema_statements(),
    }
}

pub fn browser_storage_schema_version() -> u32 {
    browser_data::BROWSER_STORAGE_SCHEMA_VERSION
}

pub fn browser_storage_database_name() -> String {
    browser_data::BROWSER_STORAGE_DATABASE_NAME.to_string()
}

pub fn browser_storage_schema_statements() -> Vec<String> {
    browser_data::browser_storage_schema_statements()
        .into_iter()
        .map(|statement| statement.trim().to_string())
        .collect()
}

pub fn browser_storage_schema_migration_plan_json() -> String {
    browser_data::browser_storage_schema_migration_plan_json()
}

pub fn browser_storage_table_names() -> Vec<String> {
    browser_data::browser_storage_table_names()
        .into_iter()
        .map(ToOwned::to_owned)
        .collect()
}

pub fn browser_storage_repository_sql() -> BrowserStorageRepositorySqlInfo {
    let sql = browser_data::browser_storage_repository_sql();
    BrowserStorageRepositorySqlInfo {
        upsert_history_page: sql.upsert_history_page.trim().to_string(),
        insert_history_visit: sql.insert_history_visit.trim().to_string(),
        select_history_recent: sql.select_history_recent.trim().to_string(),
        delete_history_by_address: sql.delete_history_by_address.to_string(),
        delete_all_history: sql.delete_all_history.to_string(),
        upsert_bookmark: sql.upsert_bookmark.trim().to_string(),
        select_bookmarks_recent: sql.select_bookmarks_recent.trim().to_string(),
        delete_bookmark_by_address: sql.delete_bookmark_by_address.to_string(),
        delete_bookmark_by_id: sql.delete_bookmark_by_id.to_string(),
        delete_all_bookmarks: sql.delete_all_bookmarks.to_string(),
        upsert_session: sql.upsert_session.trim().to_string(),
        select_session: sql.select_session.to_string(),
        delete_session_tabs: sql.delete_session_tabs.to_string(),
        insert_session_tab: sql.insert_session_tab.trim().to_string(),
        select_session_tabs: sql.select_session_tabs.trim().to_string(),
    }
}

pub fn browser_storage_sync_sql() -> BrowserStorageSyncSqlInfo {
    let sql = browser_data::browser_storage_sync_sql();
    BrowserStorageSyncSqlInfo {
        select_dirty_history_pages: sql.select_dirty_history_pages.trim().to_string(),
        select_dirty_history_visits: sql.select_dirty_history_visits.trim().to_string(),
        select_dirty_bookmark_folders: sql.select_dirty_bookmark_folders.trim().to_string(),
        select_dirty_bookmarks: sql.select_dirty_bookmarks.trim().to_string(),
        select_dirty_sessions: sql.select_dirty_sessions.trim().to_string(),
        select_dirty_session_tabs: sql.select_dirty_session_tabs.trim().to_string(),
        apply_remote_history_page: sql.apply_remote_history_page.trim().to_string(),
        apply_remote_history_visit: sql.apply_remote_history_visit.trim().to_string(),
        apply_remote_bookmark_folder: sql.apply_remote_bookmark_folder.trim().to_string(),
        apply_remote_bookmark: sql.apply_remote_bookmark.trim().to_string(),
        apply_remote_session: sql.apply_remote_session.trim().to_string(),
        apply_remote_session_tab: sql.apply_remote_session_tab.trim().to_string(),
        mark_history_page_synced: sql.mark_history_page_synced.to_string(),
        mark_history_visit_synced: sql.mark_history_visit_synced.to_string(),
        mark_bookmark_folder_synced: sql.mark_bookmark_folder_synced.to_string(),
        mark_bookmark_synced: sql.mark_bookmark_synced.to_string(),
        mark_session_synced: sql.mark_session_synced.to_string(),
        mark_session_tab_synced: sql.mark_session_tab_synced.to_string(),
        upsert_sync_cursor: sql.upsert_sync_cursor.trim().to_string(),
        select_sync_cursors_for_scope: sql.select_sync_cursors_for_scope.to_string(),
    }
}

pub fn browser_storage_sync_conflict_policy_json() -> String {
    browser_data::browser_storage_sync_conflict_policy_json()
}

pub fn browser_storage_sync_merge_policy_json() -> String {
    browser_data::browser_storage_sync_merge_policy_json()
}

pub fn browser_storage_address_canonicalization_policy_json() -> String {
    browser_data::browser_storage_address_canonicalization_policy_json()
}

pub fn browser_storage_canonicalize_addresses_json(addresses_json: String) -> String {
    browser_data::browser_storage_canonicalize_addresses_json(&addresses_json)
}

pub fn browser_storage_bookmark_folder_tree_integrity_policy_json() -> String {
    browser_data::browser_storage_bookmark_folder_tree_integrity_policy_json()
}

pub fn browser_storage_bookmark_folder_tree_integrity_plan_json(folders_json: String) -> String {
    browser_data::browser_storage_bookmark_folder_tree_integrity_plan_json(&folders_json)
}

pub fn browser_storage_bookmark_restore_placement_policy_json() -> String {
    browser_data::browser_storage_bookmark_restore_placement_policy_json()
}

pub fn browser_storage_bookmark_restore_placement_plan_json(bookmarks_json: String) -> String {
    browser_data::browser_storage_bookmark_restore_placement_plan_json(&bookmarks_json)
}

pub fn browser_storage_bookmark_ownership_policy_json() -> String {
    browser_data::browser_storage_bookmark_ownership_policy_json()
}

pub fn browser_storage_bookmark_ownership_plan_json(bookmarks_json: String) -> String {
    browser_data::browser_storage_bookmark_ownership_plan_json(&bookmarks_json)
}

pub fn browser_storage_history_visit_aggregation_policy_json() -> String {
    browser_data::browser_storage_history_visit_aggregation_policy_json()
}

pub fn browser_storage_history_visit_aggregation_plan_json(visits_json: String) -> String {
    browser_data::browser_storage_history_visit_aggregation_plan_json(&visits_json)
}

pub fn browser_storage_session_tab_ordering_policy_json() -> String {
    browser_data::browser_storage_session_tab_ordering_policy_json()
}

pub fn browser_storage_session_tab_ordering_plan_json(tabs_json: String) -> String {
    browser_data::browser_storage_session_tab_ordering_plan_json(&tabs_json)
}

pub fn browser_storage_session_tab_id_plan_json(tabs_json: String) -> String {
    browser_data::browser_storage_session_tab_id_plan_json(&tabs_json)
}

pub fn browser_storage_session_active_tab_consistency_policy_json() -> String {
    browser_data::browser_storage_session_active_tab_consistency_policy_json()
}

pub fn browser_storage_session_active_tab_consistency_plan_json(sessions_json: String) -> String {
    browser_data::browser_storage_session_active_tab_consistency_plan_json(&sessions_json)
}

pub fn browser_storage_retention_pruning_policy_json() -> String {
    browser_data::browser_storage_retention_pruning_policy_json()
}

pub fn browser_storage_retention_pruning_plan_json(records_json: String) -> String {
    browser_data::browser_storage_retention_pruning_plan_json(&records_json)
}

pub fn browser_storage_data_model_json() -> String {
    browser_data::browser_storage_data_model_json()
}

pub fn normalize_browser_storage_sync_batch_json(batch_json: String) -> String {
    browser_data::normalize_browser_storage_sync_batch_json(&batch_json)
}

pub fn browser_storage_sync_batch_from_dirty_rows_json(
    scope: String,
    device_id: String,
    generated_at_unix_seconds: i64,
    rows_json: String,
) -> String {
    browser_data::browser_storage_sync_batch_from_dirty_rows_json(
        &scope,
        &device_id,
        generated_at_unix_seconds,
        &rows_json,
    )
}

pub fn browser_storage_sync_push_request_from_dirty_rows_json(
    scope: String,
    device_id: String,
    generated_at_unix_seconds: i64,
    rows_json: String,
) -> String {
    browser_data::browser_storage_sync_push_request_from_dirty_rows_json(
        &scope,
        &device_id,
        generated_at_unix_seconds,
        &rows_json,
    )
}

pub fn normalize_browser_storage_sync_ack_batch_json(ack_json: String) -> String {
    browser_data::normalize_browser_storage_sync_ack_batch_json(&ack_json)
}

pub fn normalize_browser_storage_sync_cursors_json(cursors_json: String) -> String {
    browser_data::normalize_browser_storage_sync_cursors_json(&cursors_json)
}

pub fn empty_browser_storage_sync_batch_json(
    scope: String,
    device_id: String,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::empty_browser_storage_sync_batch_json(
        &scope,
        &device_id,
        generated_at_unix_seconds,
    )
}

pub fn browser_storage_sync_push_request_json(batch_json: String) -> String {
    browser_data::browser_storage_sync_push_request_json(&batch_json)
}

pub fn browser_storage_sync_pull_request_json(
    scope: String,
    device_id: String,
    generated_at_unix_seconds: i64,
    cursors_json: String,
    max_records_per_collection: u32,
) -> String {
    browser_data::browser_storage_sync_pull_request_json(
        &scope,
        &device_id,
        generated_at_unix_seconds,
        &cursors_json,
        max_records_per_collection,
    )
}

pub fn browser_storage_sync_cycle_response_json(
    remote_batch_json: String,
    ack_json: String,
) -> String {
    browser_data::browser_storage_sync_cycle_response_json(&remote_batch_json, &ack_json)
}

pub fn normalize_browser_storage_sync_cycle_response_json(response_json: String) -> String {
    browser_data::normalize_browser_storage_sync_cycle_response_json(&response_json)
}

pub fn browser_storage_sync_client_cycle_plan_json(response_json: String) -> String {
    browser_data::browser_storage_sync_client_cycle_plan_json(&response_json)
}

pub fn browser_storage_sync_client_ack_batch_after_remote_apply_json(
    response_json: String,
    remote_apply_result_json: String,
) -> String {
    browser_data::browser_storage_sync_client_ack_batch_after_remote_apply_json(
        &response_json,
        &remote_apply_result_json,
    )
}

pub fn browser_storage_sync_client_cycle_apply_result_json(
    response_json: String,
    remote_apply_result_json: String,
    ack_applied: bool,
) -> String {
    browser_data::browser_storage_sync_client_cycle_apply_result_json(
        &response_json,
        &remote_apply_result_json,
        ack_applied,
    )
}

pub fn browser_storage_sync_transport_contract_json() -> String {
    browser_data::browser_storage_sync_transport_contract_json()
}

pub fn browser_storage_sync_cloud_store_contract_json() -> String {
    browser_data::browser_storage_sync_cloud_store_contract_json()
}

pub fn browser_storage_sync_cloud_provider_adapter_contract_json() -> String {
    browser_data::browser_storage_sync_cloud_provider_adapter_contract_json()
}

pub fn browser_storage_sync_cloud_provider_connection_contract_json() -> String {
    browser_data::browser_storage_sync_cloud_provider_connection_contract_json()
}

pub fn browser_storage_sync_cloud_provider_error_policy_json() -> String {
    browser_data::browser_storage_sync_cloud_provider_error_policy_json()
}

pub fn browser_storage_sync_cloud_provider_adapter_plan_json(
    adapter_snapshot_json: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_provider_adapter_plan_json(
        &adapter_snapshot_json,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_store_capability_preflight_json(
    capabilities_json: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_store_capability_preflight_json(
        &capabilities_json,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_provider_connection_status_policy_json(
    provider_snapshot_json: String,
    retry_attempt: u32,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_provider_connection_status_policy_json(
        &provider_snapshot_json,
        retry_attempt,
        observed_at_unix_seconds,
    )
}

pub fn normalize_browser_sync_provider_settings_json(
    settings_json: String,
    is_root_absolute: bool,
    observed_at_unix_seconds: i64,
    fresh_device_id: String,
) -> String {
    browser_data::normalize_browser_sync_provider_settings_json(
        &settings_json,
        is_root_absolute,
        observed_at_unix_seconds,
        &fresh_device_id,
    )
}

pub fn browser_storage_sync_cloud_provider_error_classification_json(
    provider_errors_json: String,
    retry_attempt: u32,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_provider_error_classification_json(
        &provider_errors_json,
        retry_attempt,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_local_folder_capabilities_json() -> String {
    browser_data::browser_storage_sync_cloud_local_folder_capabilities_json()
}

pub fn browser_storage_sync_cloud_local_folder_capability_preflight_json(
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_local_folder_capability_preflight_json(
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_local_folder_compatibility_preflight_json(
    root_dir: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_local_folder_compatibility_preflight_json(
        &root_dir,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_data_model_json() -> String {
    browser_data::browser_storage_sync_cloud_data_model_json()
}

pub fn browser_storage_sync_cloud_default_manifest_json(
    scope: String,
    device_id: String,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_default_manifest_json(
        &scope,
        &device_id,
        generated_at_unix_seconds,
    )
}

pub fn normalize_browser_storage_sync_cloud_manifest_json(
    manifest_json: String,
    fallback_scope: String,
    fallback_device_id: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::normalize_browser_storage_sync_cloud_manifest_json(
        &manifest_json,
        &fallback_scope,
        &fallback_device_id,
        observed_at_unix_seconds,
    )
}

pub fn normalize_browser_storage_sync_cloud_device_json(
    device_json: String,
    fallback_scope: String,
    fallback_device_id: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::normalize_browser_storage_sync_cloud_device_json(
        &device_json,
        &fallback_scope,
        &fallback_device_id,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_log_object_json(
    collection: String,
    sequence: i64,
    batch_json: String,
) -> String {
    browser_data::browser_storage_sync_cloud_log_object_json(&collection, sequence, &batch_json)
}

pub fn normalize_browser_storage_sync_cloud_log_object_json(log_json: String) -> String {
    browser_data::normalize_browser_storage_sync_cloud_log_object_json(&log_json)
}

pub fn browser_storage_sync_cloud_snapshot_object_json(
    collection: String,
    generated_at_unix_seconds: i64,
    batch_json: String,
) -> String {
    browser_data::browser_storage_sync_cloud_snapshot_object_json(
        &collection,
        generated_at_unix_seconds,
        &batch_json,
    )
}

pub fn normalize_browser_storage_sync_cloud_snapshot_object_json(snapshot_json: String) -> String {
    browser_data::normalize_browser_storage_sync_cloud_snapshot_object_json(&snapshot_json)
}

pub fn browser_storage_sync_cloud_compatibility_status_json(
    document_kind: String,
    document_json: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_compatibility_status_json(
        &document_kind,
        &document_json,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_compatibility_preflight_json(
    documents_json: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_compatibility_preflight_json(
        &documents_json,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_schema_rollout_plan_json(
    compatibility_preflight_json: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_schema_rollout_plan_json(
        &compatibility_preflight_json,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_schema_migration_playbook_json(
    schema_rollout_plan_json: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_schema_migration_playbook_json(
        &schema_rollout_plan_json,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_recovery_snapshot_plan_json(
    schema_migration_playbook_json: String,
    compatibility_preflight_json: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_recovery_snapshot_plan_json(
        &schema_migration_playbook_json,
        &compatibility_preflight_json,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_recovery_snapshot_result_plan_json(
    recovery_snapshot_plan_json: String,
    write_results_json: String,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_recovery_snapshot_result_plan_json(
        &recovery_snapshot_plan_json,
        &write_results_json,
        generated_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_local_folder_recovery_snapshot_round_json(
    root_dir: String,
    schema_migration_playbook_json: String,
    compatibility_preflight_json: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_local_folder_recovery_snapshot_round_json(
        &root_dir,
        &schema_migration_playbook_json,
        &compatibility_preflight_json,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_membership_plan_json(request_json: String) -> String {
    browser_data::browser_storage_sync_cloud_membership_plan_json(&request_json)
}

pub fn browser_storage_sync_cloud_membership_result_plan_json(
    membership_plan_json: String,
    write_results_json: String,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_membership_result_plan_json(
        &membership_plan_json,
        &write_results_json,
        generated_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_local_folder_membership_round_json(
    root_dir: String,
    request_json: String,
) -> String {
    browser_data::browser_storage_sync_cloud_local_folder_membership_round_json(
        &root_dir,
        &request_json,
    )
}

pub fn browser_storage_sync_cloud_local_folder_compaction_round_json(
    root_dir: String,
    device_id: String,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_local_folder_compaction_round_json(
        &root_dir,
        &device_id,
        generated_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_local_folder_cleanup_round_json(
    root_dir: String,
    cursors_json: String,
    device_id: String,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_local_folder_cleanup_round_json(
        &root_dir,
        &cursors_json,
        &device_id,
        generated_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_local_folder_recovery_retention_round_json(
    root_dir: String,
    retain_snapshots: u32,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_local_folder_recovery_retention_round_json(
        &root_dir,
        retain_snapshots,
        generated_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_push_plan_json(
    manifest_json: String,
    manifest_revision: String,
    device_json: String,
    device_revision: String,
    push_request_json: String,
) -> String {
    browser_data::browser_storage_sync_cloud_push_plan_json(
        &manifest_json,
        &manifest_revision,
        &device_json,
        &device_revision,
        &push_request_json,
    )
}

pub fn browser_storage_sync_cloud_push_result_plan_json(
    push_plan_json: String,
    write_results_json: String,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_push_result_plan_json(
        &push_plan_json,
        &write_results_json,
        generated_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_pull_plan_json(
    manifest_json: String,
    device_id: String,
    cursors_json: String,
    generated_at_unix_seconds: i64,
    max_log_objects_per_collection: u32,
) -> String {
    browser_data::browser_storage_sync_cloud_pull_plan_json(
        &manifest_json,
        &device_id,
        &cursors_json,
        generated_at_unix_seconds,
        max_log_objects_per_collection,
    )
}

pub fn browser_storage_sync_cloud_pull_apply_plan_json(
    manifest_json: String,
    device_id: String,
    cursors_json: String,
    snapshots_json: String,
    logs_json: String,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_pull_apply_plan_json(
        &manifest_json,
        &device_id,
        &cursors_json,
        &snapshots_json,
        &logs_json,
        generated_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_pull_continuation_plan_json(
    pull_plan_json: String,
    read_results_json: String,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_pull_continuation_plan_json(
        &pull_plan_json,
        &read_results_json,
        generated_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_high_watermark_policy_json() -> String {
    browser_data::browser_storage_sync_cloud_high_watermark_policy_json()
}

pub fn browser_storage_sync_cloud_high_watermark_plan_json(
    manifest_json: String,
    snapshots_json: String,
    logs_json: String,
    cursors_json: String,
    device_id: String,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_high_watermark_plan_json(
        &manifest_json,
        &snapshots_json,
        &logs_json,
        &cursors_json,
        &device_id,
        generated_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_cleanup_result_plan_json(
    high_watermark_plan_json: String,
    delete_results_json: String,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_cleanup_result_plan_json(
        &high_watermark_plan_json,
        &delete_results_json,
        generated_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_compaction_plan_json(
    manifest_json: String,
    manifest_revision: String,
    snapshots_json: String,
    logs_json: String,
    device_id: String,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_compaction_plan_json(
        &manifest_json,
        &manifest_revision,
        &snapshots_json,
        &logs_json,
        &device_id,
        generated_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_compaction_result_plan_json(
    compaction_plan_json: String,
    write_results_json: String,
    delete_results_json: String,
    generated_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_compaction_result_plan_json(
        &compaction_plan_json,
        &write_results_json,
        &delete_results_json,
        generated_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_cycle_client_plan_json(cycle_round_json: String) -> String {
    browser_data::browser_storage_sync_cloud_cycle_client_plan_json(&cycle_round_json)
}

pub fn browser_storage_sync_cloud_cycle_client_apply_result_json(
    cycle_round_json: String,
    step_results_json: String,
    remote_apply_result_json: String,
) -> String {
    browser_data::browser_storage_sync_cloud_cycle_client_apply_result_json(
        &cycle_round_json,
        &step_results_json,
        &remote_apply_result_json,
    )
}

pub fn browser_storage_sync_cloud_cycle_status_policy_json(
    cycle_round_json: String,
    retry_attempt: u32,
) -> String {
    browser_data::browser_storage_sync_cloud_cycle_status_policy_json(
        &cycle_round_json,
        retry_attempt,
    )
}

pub fn browser_storage_sync_cloud_membership_status_policy_json(
    membership_round_json: String,
    retry_attempt: u32,
) -> String {
    browser_data::browser_storage_sync_cloud_membership_status_policy_json(
        &membership_round_json,
        retry_attempt,
    )
}

pub fn browser_storage_sync_cloud_cycle_schedule_state_json(
    status_policy_json: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_cycle_schedule_state_json(
        &status_policy_json,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_membership_schedule_state_json(
    status_policy_json: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_membership_schedule_state_json(
        &status_policy_json,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_provider_diagnostics_json(
    capability_preflight_json: String,
    compatibility_preflight_json: String,
    provider_error_classification_json: String,
    cycle_status_policy_json: String,
    schedule_state_json: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_provider_diagnostics_json(
        &capability_preflight_json,
        &compatibility_preflight_json,
        &provider_error_classification_json,
        &cycle_status_policy_json,
        &schedule_state_json,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_observability_event_json(
    provider_diagnostics_json: String,
    attempt_plan_json: String,
    loop_plan_json: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_observability_event_json(
        &provider_diagnostics_json,
        &attempt_plan_json,
        &loop_plan_json,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_cycle_attempt_plan_json(
    cycle_round_json: String,
    retry_attempt: u32,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_cycle_attempt_plan_json(
        &cycle_round_json,
        retry_attempt,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_membership_attempt_plan_json(
    membership_round_json: String,
    retry_attempt: u32,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_cloud_membership_attempt_plan_json(
        &membership_round_json,
        retry_attempt,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_cloud_membership_loop_plan_json(
    membership_rounds_json: String,
    retry_attempt: u32,
    observed_at_unix_seconds: i64,
    max_attempts: u32,
) -> String {
    browser_data::browser_storage_sync_cloud_membership_loop_plan_json(
        &membership_rounds_json,
        retry_attempt,
        observed_at_unix_seconds,
        max_attempts,
    )
}

pub fn browser_storage_sync_cloud_cycle_loop_plan_json(
    cycle_rounds_json: String,
    retry_attempt: u32,
    observed_at_unix_seconds: i64,
    max_attempts: u32,
) -> String {
    browser_data::browser_storage_sync_cloud_cycle_loop_plan_json(
        &cycle_rounds_json,
        retry_attempt,
        observed_at_unix_seconds,
        max_attempts,
    )
}

pub fn browser_storage_sync_cloud_local_folder_cycle_round_json(
    root_dir: String,
    push_request_json: String,
    cursors_json: String,
    device_id: String,
    generated_at_unix_seconds: i64,
    max_log_objects_per_collection: u32,
) -> String {
    browser_data::browser_storage_sync_cloud_local_folder_cycle_round_json(
        &root_dir,
        &push_request_json,
        &cursors_json,
        &device_id,
        generated_at_unix_seconds,
        max_log_objects_per_collection,
    )
}

pub fn browser_storage_sync_cycle_request_plan_json(
    base_url: String,
    access_token: String,
    push_request_json: String,
    cursors_json: String,
) -> String {
    browser_data::browser_storage_sync_cycle_request_plan_json(
        &base_url,
        &access_token,
        &push_request_json,
        &cursors_json,
    )
}

pub fn browser_storage_sync_cycle_transport_result_json(
    status_code: i32,
    response_json: String,
    error_message: String,
) -> String {
    browser_data::browser_storage_sync_cycle_transport_result_json(
        status_code,
        &response_json,
        &error_message,
    )
}

pub fn browser_storage_sync_status_policy_json(
    classification: String,
    should_retry: bool,
    client_action: String,
    retry_attempt: u32,
) -> String {
    browser_data::browser_storage_sync_status_policy_json(
        &classification,
        should_retry,
        &client_action,
        retry_attempt,
    )
}

pub fn browser_storage_sync_schedule_state_json(
    status_policy_json: String,
    observed_at_unix_seconds: i64,
) -> String {
    browser_data::browser_storage_sync_schedule_state_json(
        &status_policy_json,
        observed_at_unix_seconds,
    )
}

pub fn browser_storage_sync_scheduler_status_json(scheduler_snapshot_json: String) -> String {
    browser_data::browser_storage_sync_scheduler_status_json(&scheduler_snapshot_json)
}

pub fn browser_storage_sync_ack_plan_json(ack_json: String) -> String {
    browser_data::browser_storage_sync_ack_plan_json(&ack_json)
}

pub fn browser_storage_sync_remote_apply_plan_json(batch_json: String) -> String {
    browser_data::browser_storage_sync_remote_apply_plan_json(&batch_json)
}

pub fn browser_storage_sync_remote_apply_result_json(
    plan_json: String,
    result_json: String,
) -> String {
    browser_data::browser_storage_sync_remote_apply_result_json(&plan_json, &result_json)
}

pub fn browser_storage_sync_server_merge_plan_json(push_request_json: String) -> String {
    browser_data::browser_storage_sync_server_merge_plan_json(&push_request_json)
}

pub fn browser_storage_sync_server_merge_result_json(
    plan_json: String,
    result_json: String,
) -> String {
    browser_data::browser_storage_sync_server_merge_result_json(&plan_json, &result_json)
}

pub fn supported_contract_name() -> String {
    actr_package::SUPPORTED_CONTRACT_NAME.to_string()
}

pub fn supported_contract_version() -> u32 {
    actr_package::SUPPORTED_CONTRACT_VERSION
}

pub fn core_schema_version() -> u32 {
    persistence::CORE_SCHEMA_VERSION
}

pub fn core_schema_statements() -> Vec<String> {
    persistence::schema_statements()
        .into_iter()
        .map(|statement| statement.trim().to_string())
        .collect()
}

pub fn core_schema_table_names() -> Vec<String> {
    persistence::table_names()
        .into_iter()
        .map(ToOwned::to_owned)
        .collect()
}

pub fn default_tags() -> Vec<DefaultTagInfo> {
    persistence::DEFAULT_TAGS
        .iter()
        .map(|tag| DefaultTagInfo {
            name: tag.name.to_string(),
            color: tag.color.to_string(),
            is_system: tag.is_system,
        })
        .collect()
}

pub fn default_system_tags() -> Vec<DefaultTagInfo> {
    persistence::DEFAULT_TAGS
        .iter()
        .filter(|tag| tag.is_system)
        .map(|tag| DefaultTagInfo {
            name: tag.name.to_string(),
            color: tag.color.to_string(),
            is_system: tag.is_system,
        })
        .collect()
}

pub fn default_tag_colors() -> Vec<String> {
    DomainTag::DEFAULT_COLORS
        .iter()
        .map(ToString::to_string)
        .collect()
}

pub fn core_history_repository_sql() -> CoreHistoryRepositorySqlInfo {
    CoreHistoryRepositorySqlInfo {
        insert_visit: persistence::query::history::INSERT_VISIT.to_string(),
        select_recent: persistence::query::history::SELECT_RECENT.to_string(),
        select_all: persistence::query::history::SELECT_ALL.to_string(),
        search_by_title: persistence::query::history::SEARCH_BY_TITLE.to_string(),
        delete_by_id: persistence::query::history::DELETE_BY_ID.to_string(),
        delete_all: persistence::query::history::DELETE_ALL.to_string(),
    }
}

pub fn core_history_item_from_row(row: CoreHistoryItemRowInfo) -> CoreHistoryItemInfo {
    CoreHistoryItemInfo {
        id: row.id,
        title: row.title,
        app_url: row.app_url,
        app_id: row.app_id,
        visit_time_seconds: row.visit_time_seconds,
    }
}

pub fn core_history_insert_visit_params(
    id: String,
    title: String,
    app_url: Option<String>,
    app_id: Option<String>,
    visit_time_seconds: i64,
) -> Vec<CoreSqlValueInfo> {
    vec![
        sql_text(id),
        sql_text(title),
        sql_optional_text(app_url),
        sql_optional_text(app_id),
        sql_integer(visit_time_seconds),
    ]
}

pub fn core_history_search_title_param(query: String) -> Option<String> {
    search_like_param(&query)
}

pub fn core_tag_repository_sql() -> CoreTagRepositorySqlInfo {
    CoreTagRepositorySqlInfo {
        count_all: persistence::query::tags::COUNT_ALL.to_string(),
        select_all: persistence::query::tags::SELECT_ALL.to_string(),
        select_user: persistence::query::tags::SELECT_USER.to_string(),
        insert_tag: persistence::query::tags::INSERT_TAG.to_string(),
        update_tag: persistence::query::tags::UPDATE_TAG.to_string(),
        delete_user_tag_by_id: persistence::query::tags::DELETE_USER_TAG_BY_ID.to_string(),
        select_by_bookmark_id: persistence::query::tags::SELECT_BY_BOOKMARK_ID
            .trim()
            .to_string(),
        delete_bookmark_tags_by_bookmark_id:
            persistence::query::tags::DELETE_BOOKMARK_TAGS_BY_BOOKMARK_ID.to_string(),
        insert_bookmark_tag: persistence::query::tags::INSERT_BOOKMARK_TAG.to_string(),
        insert_or_ignore_bookmark_tag: persistence::query::tags::INSERT_OR_IGNORE_BOOKMARK_TAG
            .to_string(),
        delete_bookmark_tag: persistence::query::tags::DELETE_BOOKMARK_TAG.to_string(),
    }
}

pub fn core_tag_from_row(row: CoreTagRowInfo) -> CoreTagInfo {
    CoreTagInfo {
        id: row.id,
        name: row.name,
        color: row.color,
        is_system: row.is_system_value != 0,
    }
}

pub fn core_tag_insert_params(
    id: String,
    name: String,
    color: Option<String>,
    is_system: bool,
) -> Vec<CoreSqlValueInfo> {
    vec![
        sql_text(id),
        sql_text(name),
        sql_optional_text(color),
        sql_bool(is_system),
    ]
}

pub fn core_tag_update_params(
    name: String,
    color: Option<String>,
    id: String,
) -> Vec<CoreSqlValueInfo> {
    vec![sql_text(name), sql_optional_text(color), sql_text(id)]
}

fn search_like_param(query: &str) -> Option<String> {
    if query.is_empty() {
        None
    } else {
        Some(format!("%{}%", query.to_lowercase()))
    }
}

pub fn core_bookmark_repository_sql() -> CoreBookmarkRepositorySqlInfo {
    CoreBookmarkRepositorySqlInfo {
        insert_bookmark: persistence::query::bookmarks::INSERT_BOOKMARK
            .trim()
            .to_string(),
        update_bookmark: persistence::query::bookmarks::UPDATE_BOOKMARK
            .trim()
            .to_string(),
        delete_by_id: persistence::query::bookmarks::DELETE_BY_ID.to_string(),
        select_all: persistence::query::bookmarks::SELECT_ALL.to_string(),
        select_by_tag: persistence::query::bookmarks::SELECT_BY_TAG
            .trim()
            .to_string(),
        search_by_title_or_notes: persistence::query::bookmarks::SEARCH_BY_TITLE_OR_NOTES
            .trim()
            .to_string(),
        count_by_app_url: persistence::query::bookmarks::COUNT_BY_APP_URL.to_string(),
        select_by_app_url: persistence::query::bookmarks::SELECT_BY_APP_URL.to_string(),
        update_last_used: persistence::query::bookmarks::UPDATE_LAST_USED.to_string(),
        delete_null_app_url: persistence::query::bookmarks::DELETE_NULL_APP_URL.to_string(),
        delete_duplicates_by_app_url: persistence::query::bookmarks::DELETE_DUPLICATES_BY_APP_URL
            .trim()
            .to_string(),
        delete_bookmark_tags: persistence::query::bookmarks::DELETE_BOOKMARK_TAGS.to_string(),
        delete_all: persistence::query::bookmarks::DELETE_ALL.to_string(),
        vacuum: persistence::query::bookmarks::VACUUM.to_string(),
    }
}

pub fn core_bookmark_from_row(row: CoreBookmarkRowInfo) -> CoreBookmarkInfo {
    CoreBookmarkInfo {
        id: row.id,
        title: row.title,
        app_url: row.app_url,
        app_id: row.app_id,
        created_at_seconds: row.created_at_seconds,
        last_used_at_seconds: row.last_used_at_seconds,
        publisher: row.publisher,
        notes: row.notes,
        favicon: row.favicon,
    }
}

pub fn core_bookmark_insert_params(bookmark: CoreBookmarkInfo) -> Vec<CoreSqlValueInfo> {
    vec![
        sql_text(bookmark.id),
        sql_text(bookmark.title),
        sql_optional_text(bookmark.app_url),
        sql_optional_text(bookmark.app_id),
        sql_integer(bookmark.created_at_seconds),
        sql_optional_integer(bookmark.last_used_at_seconds),
        sql_optional_text(bookmark.publisher),
        sql_optional_text(bookmark.notes),
        sql_optional_text(bookmark.favicon),
    ]
}

pub fn core_bookmark_update_params(bookmark: CoreBookmarkInfo) -> Vec<CoreSqlValueInfo> {
    vec![
        sql_text(bookmark.title),
        sql_optional_text(bookmark.app_url),
        sql_optional_text(bookmark.app_id),
        sql_optional_integer(bookmark.last_used_at_seconds),
        sql_optional_text(bookmark.publisher),
        sql_optional_text(bookmark.notes),
        sql_optional_text(bookmark.favicon),
        sql_text(bookmark.id),
    ]
}

pub fn core_bookmark_search_params(query: String) -> Vec<String> {
    search_like_param(&query)
        .map(|param| vec![param.clone(), param])
        .unwrap_or_default()
}

pub fn core_app_repository_sql() -> CoreAppRepositorySqlInfo {
    CoreAppRepositorySqlInfo {
        insert_or_replace_app: persistence::query::apps::INSERT_OR_REPLACE_APP
            .trim()
            .to_string(),
        update_app: persistence::query::apps::UPDATE_APP.trim().to_string(),
        delete_by_id: persistence::query::apps::DELETE_BY_ID.to_string(),
        delete_by_bundle_id: persistence::query::apps::DELETE_BY_BUNDLE_ID.to_string(),
        select_all: persistence::query::apps::SELECT_ALL.to_string(),
        select_by_source_type: persistence::query::apps::SELECT_BY_SOURCE_TYPE.to_string(),
        select_pinned: persistence::query::apps::SELECT_PINNED.to_string(),
        select_by_bundle_id: persistence::query::apps::SELECT_BY_BUNDLE_ID.to_string(),
        select_by_id: persistence::query::apps::SELECT_BY_ID.to_string(),
        count_by_bundle_id: persistence::query::apps::COUNT_BY_BUNDLE_ID.to_string(),
        update_last_used_by_bundle_id: persistence::query::apps::UPDATE_LAST_USED_BY_BUNDLE_ID
            .to_string(),
        toggle_pinned_by_id: persistence::query::apps::TOGGLE_PINNED_BY_ID.to_string(),
        search_by_name_description_or_bundle_id:
            persistence::query::apps::SEARCH_BY_NAME_DESCRIPTION_OR_BUNDLE_ID
                .trim()
                .to_string(),
        delete_all: persistence::query::apps::DELETE_ALL.to_string(),
        vacuum: persistence::query::apps::VACUUM.to_string(),
    }
}

pub fn core_installed_app_from_row(row: CoreInstalledAppRowInfo) -> Option<CoreInstalledAppInfo> {
    let id = row.id?;
    let name = row.name?;
    let bundle_id = row.bundle_id?;
    let source_type = AppSourceType::try_from(row.source_type?.as_str())
        .ok()?
        .as_str()
        .to_string();
    let source_path = row.source_path?;
    let installed_at_seconds = row.installed_at_seconds?;

    Some(CoreInstalledAppInfo {
        id,
        name,
        bundle_id,
        version: row.version,
        description: row.description,
        source_type,
        source_path,
        icon: row.icon,
        installed_at_seconds,
        last_used_at_seconds: row.last_used_at_seconds,
        is_pinned: row.is_pinned_value != 0,
    })
}

pub fn core_installed_app_insert_params(
    app: CoreInstalledAppInfo,
) -> Result<Vec<CoreSqlValueInfo>, CoreError> {
    let source_type = canonical_app_source_type(&app.source_type)?;

    Ok(vec![
        sql_text(app.id),
        sql_text(app.name),
        sql_text(app.bundle_id),
        sql_optional_text(app.version),
        sql_optional_text(app.description),
        sql_text(source_type),
        sql_text(app.source_path),
        sql_optional_text(app.icon),
        sql_integer(app.installed_at_seconds),
        sql_optional_integer(app.last_used_at_seconds),
        sql_bool(app.is_pinned),
    ])
}

pub fn core_installed_app_update_params(
    app: CoreInstalledAppInfo,
) -> Result<Vec<CoreSqlValueInfo>, CoreError> {
    canonical_app_source_type(&app.source_type)?;

    Ok(vec![
        sql_text(app.name),
        sql_optional_text(app.version),
        sql_optional_text(app.description),
        sql_text(app.source_path),
        sql_optional_text(app.icon),
        sql_optional_integer(app.last_used_at_seconds),
        sql_bool(app.is_pinned),
        sql_text(app.id),
    ])
}

pub fn core_app_search_params(query: String) -> Vec<String> {
    search_like_param(&query)
        .map(|param| vec![param.clone(), param.clone(), param])
        .unwrap_or_default()
}

fn canonical_app_source_type(source_type: &str) -> Result<String, CoreError> {
    AppSourceType::try_from(source_type)
        .map(|kind| kind.as_str().to_string())
        .map_err(|_| CoreError::UnknownAppSourceType(source_type.to_string()))
}

fn sql_null() -> CoreSqlValueInfo {
    CoreSqlValueInfo {
        kind: "null".to_string(),
        text: None,
        integer: None,
        real: None,
    }
}

fn sql_text(value: String) -> CoreSqlValueInfo {
    CoreSqlValueInfo {
        kind: "text".to_string(),
        text: Some(value),
        integer: None,
        real: None,
    }
}

fn sql_optional_text(value: Option<String>) -> CoreSqlValueInfo {
    value.map(sql_text).unwrap_or_else(sql_null)
}

fn sql_integer(value: i64) -> CoreSqlValueInfo {
    CoreSqlValueInfo {
        kind: "integer".to_string(),
        text: None,
        integer: Some(value),
        real: None,
    }
}

fn sql_optional_integer(value: Option<i64>) -> CoreSqlValueInfo {
    value.map(sql_integer).unwrap_or_else(sql_null)
}

fn sql_bool(value: bool) -> CoreSqlValueInfo {
    sql_integer(if value { 1 } else { 0 })
}

pub fn runtime_app_status_alive() -> String {
    runtime_persistence::app_status::ALIVE.to_string()
}

pub fn runtime_app_status_dead() -> String {
    runtime_persistence::app_status::DEAD.to_string()
}

pub fn default_runtime_app_status() -> String {
    runtime_persistence::default_app_status().to_string()
}

pub fn normalize_runtime_app_status(value: String) -> Option<String> {
    runtime_persistence::normalize_app_status(&value).map(ToOwned::to_owned)
}

pub fn active_tab_from_row(row: ActiveTabRowInfo) -> ActiveTabInfo {
    ActiveTabInfo {
        id: row.id,
        name: row.name,
        icon: row.icon,
        screenshot: row.screenshot,
        has_unread: row.has_unread,
        url: row.url,
        is_marked: row.is_marked,
        panel_visible: false,
        status: canonical_runtime_app_status_or_default(&row.status),
    }
}

pub fn active_tab_to_row(tab: ActiveTabInfo, sort_order: i32) -> ActiveTabRowInfo {
    ActiveTabRowInfo {
        id: tab.id,
        name: tab.name,
        icon: tab.icon,
        screenshot: tab.screenshot,
        has_unread: tab.has_unread,
        url: tab.url,
        is_marked: tab.is_marked,
        status: canonical_runtime_app_status_or_default(&tab.status),
        sort_order,
    }
}

pub fn active_tab_rows_from_tabs(tabs: Vec<ActiveTabInfo>) -> Vec<ActiveTabRowInfo> {
    tabs.into_iter()
        .enumerate()
        .map(|(index, tab)| active_tab_to_row(tab, i32::try_from(index).unwrap_or(i32::MAX)))
        .collect()
}

pub fn runtime_tab_update_from_fields(
    tab_id: Option<String>,
    title: Option<String>,
    icon: Option<String>,
    app_url: Option<String>,
    status: Option<String>,
) -> Option<RuntimeTabUpdateInfo> {
    tab_id.map(|tab_id| RuntimeTabUpdateInfo {
        tab_id,
        title,
        icon,
        app_url,
        status: status.map(|status| canonical_runtime_app_status_or_default(&status)),
    })
}

pub fn runtime_bridge_tab_id_key() -> String {
    RUNTIME_BRIDGE_KEY_TAB_ID.to_string()
}

pub fn runtime_bridge_title_key() -> String {
    RUNTIME_BRIDGE_KEY_TITLE.to_string()
}

pub fn runtime_bridge_icon_key() -> String {
    RUNTIME_BRIDGE_KEY_ICON.to_string()
}

pub fn runtime_bridge_app_url_key() -> String {
    RUNTIME_BRIDGE_KEY_APP_URL.to_string()
}

pub fn runtime_bridge_status_key() -> String {
    RUNTIME_BRIDGE_KEY_STATUS.to_string()
}

pub fn runtime_bridge_unread_key() -> String {
    RUNTIME_BRIDGE_KEY_UNREAD.to_string()
}

pub fn runtime_bridge_marked_key() -> String {
    RUNTIME_BRIDGE_KEY_MARKED.to_string()
}

pub fn runtime_bridge_is_bookmarked_key() -> String {
    RUNTIME_BRIDGE_KEY_IS_BOOKMARKED.to_string()
}

pub fn runtime_bridge_visible_key() -> String {
    RUNTIME_BRIDGE_KEY_VISIBLE.to_string()
}

pub fn runtime_bridge_container_width_key() -> String {
    RUNTIME_BRIDGE_KEY_CONTAINER_WIDTH.to_string()
}

pub fn runtime_bridge_container_height_key() -> String {
    RUNTIME_BRIDGE_KEY_CONTAINER_HEIGHT.to_string()
}

pub fn runtime_tab_entered_fullscreen_event_name() -> String {
    RUNTIME_EVENT_TAB_ENTERED_FULLSCREEN.to_string()
}

pub fn runtime_tab_exited_fullscreen_event_name() -> String {
    RUNTIME_EVENT_TAB_EXITED_FULLSCREEN.to_string()
}

pub fn runtime_tab_bookmark_changed_event_name() -> String {
    RUNTIME_EVENT_TAB_BOOKMARK_CHANGED.to_string()
}

pub fn runtime_extension_panel_visible_change_event_name() -> String {
    RUNTIME_EVENT_EXTENSION_PANEL_VISIBLE_CHANGE.to_string()
}

pub fn runtime_container_size_change_event_name() -> String {
    RUNTIME_EVENT_CONTAINER_SIZE_CHANGE.to_string()
}

pub fn runtime_search_input_changed_event_name() -> String {
    RUNTIME_EVENT_SEARCH_INPUT_CHANGED.to_string()
}

pub fn runtime_auth_context_client_id_key() -> String {
    RUNTIME_AUTH_CONTEXT_KEY_CLIENT_ID.to_string()
}

pub fn runtime_auth_context_app_id_key() -> String {
    RUNTIME_AUTH_CONTEXT_KEY_APP_ID.to_string()
}

pub fn runtime_auth_context_tab_id_key() -> String {
    RUNTIME_AUTH_CONTEXT_KEY_TAB_ID.to_string()
}

pub fn runtime_auth_context_app_url_key() -> String {
    RUNTIME_AUTH_CONTEXT_KEY_APP_URL.to_string()
}

pub fn auth_environment_dev() -> String {
    auth::AUTH_ENVIRONMENT_DEV.to_string()
}

pub fn auth_environment_beta() -> String {
    auth::AUTH_ENVIRONMENT_BETA.to_string()
}

pub fn auth_environment_prod() -> String {
    auth::AUTH_ENVIRONMENT_PROD.to_string()
}

pub fn auth_environment_from_url(url: String) -> String {
    auth::auth_environment_from_url(&url).to_string()
}

pub fn auth_environment_from_app_url(url: String) -> String {
    auth::auth_environment_from_app_url(&url).to_string()
}

pub fn auth_environment_storage_suffix(environment: String) -> String {
    auth::auth_environment_storage_suffix(&environment).to_string()
}

pub fn auth_account_base_url(environment: String) -> String {
    auth::auth_account_base_url(&environment).to_string()
}

pub fn auth_resource_uploader_base_url(environment: String) -> String {
    auth::auth_resource_uploader_base_url(&environment).to_string()
}

pub fn auth_access_control_path(app_id: String, user_id: String) -> String {
    auth::auth_access_control_path(&app_id, &user_id)
}

pub fn auth_client_app_path(app_id: String) -> String {
    auth::auth_client_app_path(&app_id)
}

pub fn auth_resource_upload_token_path() -> String {
    auth::AUTH_RESOURCE_UPLOAD_TOKEN_PATH.to_string()
}

pub fn auth_access_control_url_from_app_url(
    app_url: String,
    app_id: String,
    user_id: String,
) -> Option<String> {
    auth::auth_access_control_url_from_app_url(&app_url, &app_id, &user_id)
}

pub fn auth_is_authorized_code(code: i32) -> bool {
    auth::auth_is_authorized_code(code)
}

pub fn auth_access_control_status(success: bool, has_code: bool, code: i32) -> String {
    auth::auth_access_control_status(success, has_code.then_some(code)).to_string()
}

pub fn auth_api_response_success(code: i32) -> bool {
    auth::auth_api_response_success(code)
}

pub fn auth_is_client_app_not_found_code(code: i32) -> bool {
    auth::auth_is_client_app_not_found_code(code)
}

pub fn auth_is_client_app_not_found_message(message: String) -> bool {
    auth::auth_is_client_app_not_found_message(&message)
}

pub fn runtime_login_result_event_name() -> String {
    RUNTIME_LOGIN_RESULT_EVENT_NAME.to_string()
}

pub fn runtime_login_result_type_key() -> String {
    RUNTIME_LOGIN_RESULT_KEY_TYPE.to_string()
}

pub fn runtime_login_result_code_key() -> String {
    RUNTIME_LOGIN_RESULT_KEY_CODE.to_string()
}

pub fn runtime_login_result_id_token_key() -> String {
    RUNTIME_LOGIN_RESULT_KEY_ID_TOKEN.to_string()
}

pub fn runtime_login_result_error_key() -> String {
    RUNTIME_LOGIN_RESULT_KEY_ERROR.to_string()
}

pub fn runtime_login_result_message_key() -> String {
    RUNTIME_LOGIN_RESULT_KEY_MESSAGE.to_string()
}

pub fn runtime_login_type_wechat() -> String {
    RUNTIME_LOGIN_TYPE_WECHAT.to_string()
}

pub fn runtime_login_type_apple() -> String {
    RUNTIME_LOGIN_TYPE_APPLE.to_string()
}

pub fn runtime_login_type_google() -> String {
    RUNTIME_LOGIN_TYPE_GOOGLE.to_string()
}

pub fn runtime_tab_props_unified_script_key() -> String {
    RUNTIME_TAB_PROPS_KEY_UNIFIED_SCRIPT.to_string()
}

pub fn runtime_tab_props_right_panel_default_visible_key() -> String {
    RUNTIME_TAB_PROPS_KEY_RIGHT_PANEL_DEFAULT_VISIBLE.to_string()
}

pub fn runtime_tab_props_id_key() -> String {
    RUNTIME_TAB_PROPS_KEY_ID.to_string()
}

pub fn runtime_tab_props_background_color_key() -> String {
    RUNTIME_TAB_PROPS_KEY_BACKGROUND_COLOR.to_string()
}

pub fn runtime_tab_props_reload_key_key() -> String {
    RUNTIME_TAB_PROPS_KEY_RELOAD_KEY.to_string()
}

pub fn runtime_tab_props_html_content_key() -> String {
    RUNTIME_TAB_PROPS_KEY_HTML_CONTENT.to_string()
}

pub fn runtime_root_props_tab_key() -> String {
    RUNTIME_ROOT_PROPS_KEY_TAB.to_string()
}

pub fn runtime_root_props_tabs_key() -> String {
    RUNTIME_ROOT_PROPS_KEY_TABS.to_string()
}

pub fn runtime_root_props_single_tab_mode_key() -> String {
    RUNTIME_ROOT_PROPS_KEY_SINGLE_TAB_MODE.to_string()
}

pub fn runtime_root_props_current_tab_id_key() -> String {
    RUNTIME_ROOT_PROPS_KEY_CURRENT_TAB_ID.to_string()
}

pub fn runtime_root_props_is_left_panel_visible_key() -> String {
    RUNTIME_ROOT_PROPS_KEY_IS_LEFT_PANEL_VISIBLE.to_string()
}

pub fn runtime_root_props_is_right_panel_visible_key() -> String {
    RUNTIME_ROOT_PROPS_KEY_IS_RIGHT_PANEL_VISIBLE.to_string()
}

pub fn runtime_tab_unread_from_fields(
    tab_id: Option<String>,
    unread: Option<bool>,
) -> Option<RuntimeTabUnreadInfo> {
    Some(RuntimeTabUnreadInfo {
        tab_id: tab_id?,
        unread: unread?,
    })
}

pub fn runtime_tab_bookmark_status_from_fields(
    tab_id: Option<String>,
    marked: Option<bool>,
) -> Option<RuntimeTabBookmarkStatusInfo> {
    Some(RuntimeTabBookmarkStatusInfo {
        tab_id: tab_id?,
        marked: marked?,
    })
}

pub fn runtime_tab_bookmark_event(
    tab_id: String,
    is_bookmarked: bool,
) -> RuntimeTabBookmarkEventInfo {
    RuntimeTabBookmarkEventInfo {
        tab_id,
        is_bookmarked,
    }
}

pub fn runtime_tab_fullscreen_event(tab_id: String) -> RuntimeTabFullscreenEventInfo {
    RuntimeTabFullscreenEventInfo { tab_id }
}

pub fn runtime_extension_panel_visible_event(
    tab_id: String,
    visible: bool,
) -> RuntimeExtensionPanelVisibleEventInfo {
    RuntimeExtensionPanelVisibleEventInfo { tab_id, visible }
}

pub fn runtime_container_size_change_event(
    container_width: i32,
    container_height: i32,
) -> RuntimeContainerSizeChangeEventInfo {
    RuntimeContainerSizeChangeEventInfo {
        container_width,
        container_height,
    }
}

pub fn runtime_tab_from_active_tab(tab: ActiveTabInfo) -> RuntimeTabInfo {
    RuntimeTabInfo {
        unified_script: String::new(),
        right_panel_default_visible: false,
        id: tab.id,
        background_color: "#FFFFFF".to_string(),
        reload_key: 0,
        html_content: String::new(),
        title: tab.name,
    }
}

pub fn runtime_root_props_from_active_tabs(
    tab: ActiveTabInfo,
    tabs: Vec<ActiveTabInfo>,
    container_height: i32,
    container_width: i32,
) -> RuntimeRootPropsInfo {
    let app_url = Some(tab.url.clone());
    let runtime_tab = runtime_tab_from_active_tab(tab);
    let runtime_tabs = tabs.into_iter().map(runtime_tab_from_active_tab).collect();

    runtime_root_props_from_runtime_tabs(
        runtime_tab,
        runtime_tabs,
        false,
        false,
        container_height,
        container_width,
        app_url,
    )
}

pub fn runtime_root_props_from_runtime_tabs(
    tab: RuntimeTabInfo,
    tabs: Vec<RuntimeTabInfo>,
    is_left_panel_visible: bool,
    is_right_panel_visible: bool,
    container_height: i32,
    container_width: i32,
    app_url: Option<String>,
) -> RuntimeRootPropsInfo {
    RuntimeRootPropsInfo {
        current_tab_id: tab.id.clone(),
        tab,
        is_left_panel_visible,
        tabs,
        single_tab_mode: true,
        is_right_panel_visible,
        container_height,
        container_width,
        app_url,
    }
}

pub fn runtime_system_root_props(
    system_app_type: String,
) -> Result<RuntimeSystemRootPropsInfo, CoreError> {
    let kind = SystemAppType::try_from(system_app_type.as_str())
        .map_err(|_| CoreError::UnknownSystemAppType(system_app_type.clone()))?;

    Ok(RuntimeSystemRootPropsInfo {
        tab: RuntimeSystemTabInfo {
            system_app_type: kind.as_str().to_string(),
        },
        single_tab_mode: true,
    })
}

fn canonical_runtime_app_status_or_default(value: &str) -> String {
    runtime_persistence::normalize_app_status(value)
        .unwrap_or_else(runtime_persistence::default_app_status)
        .to_string()
}

const RUNTIME_BRIDGE_KEY_TAB_ID: &str = "tabId";
const RUNTIME_BRIDGE_KEY_TITLE: &str = "title";
const RUNTIME_BRIDGE_KEY_ICON: &str = "icon";
const RUNTIME_BRIDGE_KEY_APP_URL: &str = "appUrl";
const RUNTIME_BRIDGE_KEY_STATUS: &str = "status";
const RUNTIME_BRIDGE_KEY_UNREAD: &str = "unread";
const RUNTIME_BRIDGE_KEY_MARKED: &str = "marked";
const RUNTIME_BRIDGE_KEY_IS_BOOKMARKED: &str = "isBookmarked";
const RUNTIME_BRIDGE_KEY_VISIBLE: &str = "visible";
const RUNTIME_BRIDGE_KEY_CONTAINER_WIDTH: &str = "containerWidth";
const RUNTIME_BRIDGE_KEY_CONTAINER_HEIGHT: &str = "containerHeight";
const RUNTIME_EVENT_TAB_ENTERED_FULLSCREEN: &str = "onTabEnteredFullscreen";
const RUNTIME_EVENT_TAB_EXITED_FULLSCREEN: &str = "onTabExitedFullscreen";
const RUNTIME_EVENT_TAB_BOOKMARK_CHANGED: &str = "onTabBookmarkChanged";
const RUNTIME_EVENT_EXTENSION_PANEL_VISIBLE_CHANGE: &str = "onExtensionPanelVisibleChange";
const RUNTIME_EVENT_CONTAINER_SIZE_CHANGE: &str = "onContainerSizeChange";
const RUNTIME_EVENT_SEARCH_INPUT_CHANGED: &str = "onSearchInputChanged";
const RUNTIME_AUTH_CONTEXT_KEY_CLIENT_ID: &str = "clientId";
const RUNTIME_AUTH_CONTEXT_KEY_APP_ID: &str = "appId";
const RUNTIME_AUTH_CONTEXT_KEY_TAB_ID: &str = RUNTIME_BRIDGE_KEY_TAB_ID;
const RUNTIME_AUTH_CONTEXT_KEY_APP_URL: &str = RUNTIME_BRIDGE_KEY_APP_URL;
const RUNTIME_LOGIN_RESULT_EVENT_NAME: &str = "onLoginResult";
const RUNTIME_LOGIN_RESULT_KEY_TYPE: &str = "type";
const RUNTIME_LOGIN_RESULT_KEY_CODE: &str = "code";
const RUNTIME_LOGIN_RESULT_KEY_ID_TOKEN: &str = "id_token";
const RUNTIME_LOGIN_RESULT_KEY_ERROR: &str = "error";
const RUNTIME_LOGIN_RESULT_KEY_MESSAGE: &str = "message";
const RUNTIME_LOGIN_TYPE_WECHAT: &str = "wechat";
const RUNTIME_LOGIN_TYPE_APPLE: &str = "apple";
const RUNTIME_LOGIN_TYPE_GOOGLE: &str = "google";
const RUNTIME_TAB_PROPS_KEY_UNIFIED_SCRIPT: &str = "unifiedScript";
const RUNTIME_TAB_PROPS_KEY_RIGHT_PANEL_DEFAULT_VISIBLE: &str = "rightPanelDefaultVisible";
const RUNTIME_TAB_PROPS_KEY_ID: &str = "id";
const RUNTIME_TAB_PROPS_KEY_BACKGROUND_COLOR: &str = "backgroundColor";
const RUNTIME_TAB_PROPS_KEY_RELOAD_KEY: &str = "reloadKey";
const RUNTIME_TAB_PROPS_KEY_HTML_CONTENT: &str = "htmlContent";
const RUNTIME_ROOT_PROPS_KEY_TAB: &str = "tab";
const RUNTIME_ROOT_PROPS_KEY_TABS: &str = "tabs";
const RUNTIME_ROOT_PROPS_KEY_SINGLE_TAB_MODE: &str = "singleTabMode";
const RUNTIME_ROOT_PROPS_KEY_CURRENT_TAB_ID: &str = "currentTabId";
const RUNTIME_ROOT_PROPS_KEY_IS_LEFT_PANEL_VISIBLE: &str = "isLeftPanelVisible";
const RUNTIME_ROOT_PROPS_KEY_IS_RIGHT_PANEL_VISIBLE: &str = "isRightPanelVisible";

pub fn actr_bridge_contract() -> ActrBridgeContractInfo {
    use bridge::actr_bridge_contract as contract;
    use bridge::actr_bridge_contract::key;

    ActrBridgeContractInfo {
        module_name: contract::MODULE_NAME.to_string(),
        stream_event_name: contract::STREAM_EVENT_NAME.to_string(),
        status_connected: contract::STATUS_CONNECTED.to_string(),
        stream_type_text: contract::STREAM_TYPE_TEXT.to_string(),
        stream_type_voice: contract::STREAM_TYPE_VOICE.to_string(),
        stream_status_ok: contract::STREAM_STATUS_OK,
        stream_status_error: contract::STREAM_STATUS_ERROR,
        stream_metadata_eos_key: contract::STREAM_METADATA_EOS_KEY.to_string(),
        stream_metadata_aos_key: contract::STREAM_METADATA_AOS_KEY.to_string(),
        stream_metadata_terminal_value: contract::STREAM_METADATA_TERMINAL_VALUE.to_string(),
        ask_service_prompt_route_key: contract::ASK_SERVICE_PROMPT_ROUTE_KEY.to_string(),
        ask_service_attach_route_key: contract::ASK_SERVICE_ATTACH_ROUTE_KEY.to_string(),
        ask_local_service_send_text_route_key: contract::ASK_LOCAL_SERVICE_SEND_TEXT_ROUTE_KEY
            .to_string(),
        ask_local_service_start_send_voice_route_key:
            contract::ASK_LOCAL_SERVICE_START_SEND_VOICE_ROUTE_KEY.to_string(),
        ask_local_service_send_voice_chunk_route_key:
            contract::ASK_LOCAL_SERVICE_SEND_VOICE_CHUNK_ROUTE_KEY.to_string(),
        ios_ask_service_prompt_timeout_ms: contract::IOS_ASK_SERVICE_PROMPT_TIMEOUT_MS,
        android_ask_service_prompt_timeout_ms: contract::ANDROID_ASK_SERVICE_PROMPT_TIMEOUT_MS,
        android_ask_service_attach_timeout_ms: contract::ANDROID_ASK_SERVICE_ATTACH_TIMEOUT_MS,
        android_ask_local_service_rpc_timeout_ms:
            contract::ANDROID_ASK_LOCAL_SERVICE_RPC_TIMEOUT_MS,
        error_invalid_input: contract::ERROR_INVALID_INPUT.to_string(),
        error_unknown: contract::ERROR_UNKNOWN.to_string(),
        error_prompt_request: contract::ERROR_PROMPT_REQUEST.to_string(),
        error_not_connected: contract::ERROR_NOT_CONNECTED.to_string(),
        error_actr: contract::ERROR_ACTR.to_string(),
        error_generic: contract::ERROR_GENERIC.to_string(),
        key_tab_id: key::TAB_ID.to_string(),
        key_actr_type: key::ACTR_TYPE.to_string(),
        key_path: key::PATH.to_string(),
        key_status: key::STATUS.to_string(),
        key_message_id: key::MESSAGE_ID.to_string(),
        key_session_id: key::SESSION_ID.to_string(),
        key_text: key::TEXT.to_string(),
        key_message: key::MESSAGE.to_string(),
        key_stream_id: key::STREAM_ID.to_string(),
        key_stream_id_upper: key::STREAM_ID_UPPER.to_string(),
        key_text_response_stream_id: key::TEXT_RESPONSE_STREAM_ID.to_string(),
        key_voice_response_stream_id: key::VOICE_RESPONSE_STREAM_ID.to_string(),
        key_attachment_ids: key::ATTACHMENT_IDS.to_string(),
        key_location: key::LOCATION.to_string(),
        key_latitude: key::LATITUDE.to_string(),
        key_longitude: key::LONGITUDE.to_string(),
        key_address: key::ADDRESS.to_string(),
        key_place_name: key::PLACE_NAME.to_string(),
        key_file_data: key::FILE_DATA.to_string(),
        key_attachment_id: key::ATTACHMENT_ID.to_string(),
        key_checksum: key::CHECKSUM.to_string(),
        key_checksum_algorithm: key::CHECKSUM_ALGORITHM.to_string(),
        key_size_bytes: key::SIZE_BYTES.to_string(),
        key_result_stream_id: key::RESULT_STREAM_ID.to_string(),
        key_id: key::ID.to_string(),
        key_filename: key::FILENAME.to_string(),
        key_type: key::TYPE.to_string(),
        key_status_code: key::STATUS_CODE.to_string(),
        key_error_message: key::ERROR_MESSAGE.to_string(),
        key_question_id: key::QUESTION_ID.to_string(),
        key_chunk_id: key::CHUNK_ID.to_string(),
        key_metadata: key::METADATA.to_string(),
        key_metadata_key: key::METADATA_KEY.to_string(),
        key_metadata_value: key::METADATA_VALUE.to_string(),
        key_sequence: key::SEQUENCE.to_string(),
        key_timestamp_ms: key::TIMESTAMP_MS.to_string(),
    }
}

pub fn parse_actr_type(raw: String) -> Result<ActrTypeInfo, CoreError> {
    bridge::parse_actr_type(&raw)
        .map(|actr_type| ActrTypeInfo {
            publisher: actr_type.publisher,
            name: actr_type.name,
            version: actr_type.version,
        })
        .ok_or(CoreError::InvalidActrType(raw))
}

pub fn asr_model_language_dir(language: String) -> String {
    speech::asr_model_language_dir(&language).to_string()
}

pub fn asr_model_plan(language: String) -> AsrModelPlanInfo {
    let plan = speech::asr_model_plan(&language);
    AsrModelPlanInfo {
        language_dir: plan.language_dir,
        asset_path: plan.asset_path,
        storage_relative_path: plan.storage_relative_path,
        ready_marker: plan.ready_marker,
    }
}

pub fn asr_bridge_contract() -> AsrBridgeContractInfo {
    use speech::asr_bridge_contract as contract;

    AsrBridgeContractInfo {
        module_name: contract::MODULE_NAME.to_string(),
        result_event_name: contract::RESULT_EVENT_NAME.to_string(),
        error_event_name: contract::ERROR_EVENT_NAME.to_string(),
        error_init: contract::ERROR_INIT.to_string(),
        error_feed: contract::ERROR_FEED.to_string(),
        error_stop: contract::ERROR_STOP.to_string(),
        key_text: contract::key::TEXT.to_string(),
        key_is_final: contract::key::IS_FINAL.to_string(),
    }
}

pub fn tts_bridge_contract() -> TtsBridgeContractInfo {
    use speech::tts_bridge_contract as contract;
    use speech::tts_bridge_contract::key;

    TtsBridgeContractInfo {
        module_name: contract::MODULE_NAME.to_string(),
        event_start: contract::EVENT_START.to_string(),
        event_pause: contract::EVENT_PAUSE.to_string(),
        event_resume: contract::EVENT_RESUME.to_string(),
        event_finish: contract::EVENT_FINISH.to_string(),
        event_error: contract::EVENT_ERROR.to_string(),
        key_rate: key::RATE.to_string(),
        key_pitch_multiplier: key::PITCH_MULTIPLIER.to_string(),
        key_volume: key::VOLUME.to_string(),
        key_language: key::LANGUAGE.to_string(),
        key_voice_identifier: key::VOICE_IDENTIFIER.to_string(),
        key_cancelled: key::CANCELLED.to_string(),
        key_message: key::MESSAGE.to_string(),
    }
}

pub fn email_bridge_contract() -> EmailBridgeContractInfo {
    use bridge::email_bridge_contract as contract;

    EmailBridgeContractInfo {
        module_name: contract::MODULE_NAME.to_string(),
        method_compose_email: contract::METHOD_COMPOSE_EMAIL.to_string(),
        uri_scheme_mailto: contract::URI_SCHEME_MAILTO.to_string(),
        error_invalid_recipients: contract::ERROR_INVALID_RECIPIENTS.to_string(),
        error_open_failed: contract::ERROR_OPEN_FAILED.to_string(),
    }
}

pub fn user_info_bridge_contract() -> UserInfoBridgeContractInfo {
    use bridge::user_info_bridge_contract as contract;
    use bridge::user_info_bridge_contract::key;

    UserInfoBridgeContractInfo {
        module_name: contract::MODULE_NAME.to_string(),
        method_get_current_user_info: contract::METHOD_GET_CURRENT_USER_INFO.to_string(),
        method_login_with_type: contract::METHOD_LOGIN_WITH_TYPE.to_string(),
        event_user_info_changed: contract::EVENT_USER_INFO_CHANGED.to_string(),
        event_login_status_changed: contract::EVENT_LOGIN_STATUS_CHANGED.to_string(),
        event_user_logout: contract::EVENT_USER_LOGOUT.to_string(),
        key_id: key::ID.to_string(),
        key_login_api_url: key::LOGIN_API_URL.to_string(),
        key_user_info: key::USER_INFO.to_string(),
        key_user_identity: key::USER_IDENTITY.to_string(),
        key_session_token: key::SESSION_TOKEN.to_string(),
        key_created_at: key::CREATED_AT.to_string(),
        key_updated_at: key::UPDATED_AT.to_string(),
        key_request_context: key::REQUEST_CONTEXT.to_string(),
        key_is_logged_in: key::IS_LOGGED_IN.to_string(),
    }
}

pub fn parse_vosk_result_text(json: String) -> String {
    speech::parse_vosk_result_text(&json)
}

pub fn parse_vosk_partial_text(json: String) -> String {
    speech::parse_vosk_partial_text(&json)
}

pub fn post_process_zh_asr_segments(text: String, segments: Vec<AsrSegmentInfo>) -> String {
    let segments = segments
        .into_iter()
        .map(|segment| speech::AsrSegment {
            word: segment.word,
            nature: segment.nature,
        })
        .collect::<Vec<_>>();

    speech::post_process_zh_asr_segments(&text, &segments)
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;
    use std::collections::BTreeMap;

    use super::*;

    const FFI_TEST_MANIFEST: &str = r##"
                format = "actr-package/2"
                [actr]
                publisher = "demo"
                name = "app"
                version = "1.0.0"
                [workload]
                profile = "keel.guest/1"
                entry = "workload/guest.js"
                [workload.keel]
                runtime = "js"
                guest-api = "keel.guest/1"
                capabilities = "ui/capability-manifest.json"
                [host]
                profile = "actr.host/1"
                api = "^1"
                required-capabilities = ["ui.render"]
                [extensions.actrium]
                title = "Demo"
                theme-color = "#111111"
                [signature]
                algorithm = "ed25519"
                key-id = "publisher-test"
                [[files]]
                path = "workload/guest.js"
                role = "workload"
                media-type = "text/javascript"
                size = 1
                sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                [[files]]
                path = "ui/capability-manifest.json"
                role = "profile"
                media-type = "application/json"
                size = 1
                sha256 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            "##;

    #[test]
    fn ffi_manifest_info_flattens_host_fields() {
        let info = parse_actr_package_manifest(FFI_TEST_MANIFEST.to_string()).unwrap();

        assert_eq!(info.app_id.as_deref(), Some("demo/app@1.0.0"));
        assert_eq!(info.theme_color.as_deref(), Some("#111111"));
        assert_eq!(info.contract_name.as_deref(), Some("keel.guest"));
        assert_eq!(info.contract_version, Some(1));
        assert_eq!(
            info.capabilities.as_deref(),
            Some("ui/capability-manifest.json")
        );
        assert_eq!(info.system_app_type, None);
    }

    #[test]
    fn ffi_optional_capabilities_requires_a_valid_manifest() {
        let manifest = FFI_TEST_MANIFEST.replace(
            "[extensions.actrium]",
            r#"optional-capabilities = ["host:local-storage"]
                [extensions.actrium]"#,
        );
        assert_eq!(
            actr_package_optional_capabilities(manifest.clone()).unwrap(),
            ["host:local-storage"]
        );

        let invalid = manifest.replace("algorithm = \"ed25519\"", "algorithm = \"invalid\"");
        assert!(matches!(
            actr_package_optional_capabilities(invalid),
            Err(CoreError::InvalidJson(_))
        ));
    }

    fn signed_test_package(key: SigningKey, workload: &[u8]) -> Vec<u8> {
        let manifest = ActrPackageManifest::from_toml(FFI_TEST_MANIFEST).unwrap();
        actr_pack::pack_actr_package(&actr_pack::ActrPackOptions {
            manifest,
            payloads: BTreeMap::from([
                ("workload/guest.js".into(), workload.to_vec()),
                ("ui/capability-manifest.json".into(), b"{}".to_vec()),
            ]),
            signing_key: key,
        })
        .unwrap()
    }

    #[test]
    fn ffi_verify_actr_package_returns_verified_workload() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let public_key = key.verifying_key().to_bytes().to_vec();
        let workload = b"globalThis.echo = true;";
        let archive = signed_test_package(key, workload);

        let result = verify_actr_package(archive, public_key).unwrap();

        assert_eq!(result.manifest.entry, "workload/guest.js");
        assert_eq!(
            result.manifest.capabilities.as_deref(),
            Some("ui/capability-manifest.json")
        );
        assert_eq!(result.workload_profile, "keel.guest/1");
        assert_eq!(result.workload_bytes, workload);
    }

    #[test]
    fn ffi_verify_actr_package_rejects_wrong_key() {
        let archive =
            signed_test_package(SigningKey::from_bytes(&[7; 32]), b"globalThis.echo = true;");
        let wrong_key = SigningKey::from_bytes(&[8; 32]).verifying_key();

        assert!(matches!(
            verify_actr_package(archive, wrong_key.to_bytes().to_vec()),
            Err(ActrPackageVerificationError::InvalidPackage(
                actr_pack::PackError::SignatureVerificationFailed(_)
            ))
        ));
    }

    #[test]
    fn ffi_verify_actr_package_rejects_invalid_key_length() {
        assert!(matches!(
            verify_actr_package(Vec::new(), vec![0; 31]),
            Err(ActrPackageVerificationError::InvalidPublicKey(_))
        ));
    }

    #[test]
    fn ffi_contract_gate_accepts_absent_contract() {
        let gate = evaluate_contract(None, 0);
        assert_eq!(gate.status, ContractGateStatus::Compat);
        assert_eq!(gate.blocked_reason, None);
    }

    #[test]
    fn ffi_system_app_info_is_canonical() {
        let info = system_app_info("globalSearch".to_string()).unwrap();
        assert_eq!(info.kind, "globalSearch");
        assert_eq!(info.title, "Search");
        assert_eq!(info.about_url, "about:globalSearch");
    }

    #[test]
    fn ffi_system_app_type_helpers_match_runtime_strings() {
        assert_eq!(system_app_type_bookmarks(), "bookmarks");
        assert_eq!(system_app_type_settings(), "settings");
        assert_eq!(system_app_type_global_search(), "globalSearch");
    }

    #[test]
    fn ffi_app_source_type_helpers_match_apple_repository_contract() {
        assert_eq!(app_source_type_downloaded(), "downloaded");
        assert_eq!(app_source_type_local_dev(), "localDev");
        assert_eq!(
            parse_app_source_type("downloaded".to_string()).as_deref(),
            Some("downloaded")
        );
        assert_eq!(
            parse_app_source_type("localDev".to_string()).as_deref(),
            Some("localDev")
        );
        assert_eq!(parse_app_source_type("local-dev".to_string()), None);

        let info = app_source_type_info("localDev".to_string()).unwrap();
        assert_eq!(info.kind, "localDev");
        assert_eq!(info.display_name, "Local Development");
    }

    #[test]
    fn ffi_browser_search_engine_contract_is_shared() {
        assert_eq!(browser_search_engine_default_id(), "google");
        assert_eq!(
            browser_search_engine_normalize_id(Some(" DuckDuckGo ".to_string())),
            "duckduckgo"
        );
        assert_eq!(browser_search_engine_normalize_id(None), "google");
        assert_eq!(
            browser_search_engine_normalize_id(Some("missing".to_string())),
            "google"
        );

        let engines = browser_search_engines();
        assert_eq!(engines.len(), 3);
        assert_eq!(engines[0].id, "google");
        assert_eq!(engines[0].display_name, "Google");
        assert_eq!(
            engines[0].search_url_prefix,
            "https://www.google.com/search?q="
        );

        let bing = browser_search_engine_info(Some("bing".to_string()));
        assert_eq!(bing.display_name, "Bing");
        assert_eq!(
            browser_search_url(
                "actrium browser".to_string(),
                Some("duckduckgo".to_string())
            ),
            "https://duckduckgo.com/?q=actrium%20browser"
        );
        assert_eq!(
            browser_search_url("a&b=c".to_string(), Some("google".to_string())),
            "https://www.google.com/search?q=a%26b%3Dc"
        );
        assert_eq!(
            browser_search_url("\u{4f60}\u{597d}".to_string(), Some("google".to_string())),
            "https://www.google.com/search?q=%E4%BD%A0%E5%A5%BD"
        );
    }

    #[test]
    fn ffi_browser_data_snapshot_contract_is_shared() {
        let contract = browser_data_contract();
        assert_eq!(contract.schema_version, 1);
        assert_eq!(contract.max_history_items, 500);
        assert_eq!(contract.max_bookmark_items, 500);
        assert_eq!(contract.max_session_tabs, 50);
        assert_eq!(contract.max_title_length, 160);
        assert_eq!(contract.home_address, "actro://home");
        assert_eq!(contract.history_address, "actro://history");
        assert_eq!(contract.bookmarks_address, "actro://bookmarks");

        let history = browser_history_snapshot_normalize_json(
            r#"{"version":99,"items":[{"title":"","address":"https://example.com/docs","visitedAtUnixSeconds":-1,"visitCount":0}]}"#.to_string(),
        );
        assert!(history.contains(r#""version":1"#));
        assert!(history.contains(r#""title":"example.com"#));
        assert!(history.contains(r#""visitedAtUnixSeconds":0"#));
        assert!(history.contains(r#""visitCount":1"#));

        let session = browser_session_snapshot_normalize_json(
            r#"{"version":99,"activeTabIndex":9,"tabs":[{"title":"","address":"ACTRO://BOOKMARKS"}]}"#.to_string(),
        );
        assert!(session.contains(r#""activeTabIndex":0"#));
        assert!(session.contains(r#""title":"New Tab"#));
        assert!(session.contains(r#""address":"actro://bookmarks"#));
        assert_eq!(
            browser_session_snapshot_normalize_json(
                r#"{"version":1,"activeTabIndex":0,"tabs":[]}"#.to_string()
            ),
            "null"
        );
        assert!(browser_session_home_snapshot_json().contains(r#""address":"actro://home"#));
    }

    #[test]
    fn ffi_browser_storage_schema_contract_is_shared() {
        let schema = browser_storage_schema();
        assert_eq!(schema.schema_version, 6);
        assert_eq!(schema.database_name, "actro_browser.db");
        assert!(
            schema
                .table_names
                .contains(&"browser_history_pages".to_string())
        );
        assert!(
            schema
                .table_names
                .contains(&"browser_session_tabs".to_string())
        );
        assert!(
            schema
                .statements
                .iter()
                .any(|statement| statement.contains("browser_bookmarks"))
        );
        assert_eq!(browser_storage_schema_version(), 6);
        assert_eq!(browser_storage_database_name(), "actro_browser.db");
        assert!(
            browser_storage_schema_statements()
                .iter()
                .any(|statement| statement.contains("browser_storage_schema_version"))
        );

        let migration_plan = browser_storage_schema_migration_plan_json();
        assert!(migration_plan.contains("\"schemaVersion\":6"));
        assert!(migration_plan.contains("\"addColumns\""));
        assert!(migration_plan.contains("\"idempotentStatements\""));

        let sql = browser_storage_repository_sql();
        assert!(
            sql.upsert_history_page
                .contains("INSERT INTO browser_history_pages")
        );
        assert!(sql.upsert_bookmark.contains("ON CONFLICT(address)"));
        assert_eq!(
            sql.select_session,
            "SELECT active_tab_index, owner_kind, owner_id, surface_kind, surface_id FROM browser_sessions WHERE id = ?"
        );
        assert_eq!(
            sql.delete_session_tabs,
            "DELETE FROM browser_session_tabs WHERE session_id = ?"
        );

        let sync_sql = browser_storage_sync_sql();
        assert!(
            sync_sql
                .select_dirty_history_pages
                .contains("browser_history_pages")
        );
        assert!(
            sync_sql
                .apply_remote_history_page
                .contains("ON CONFLICT(address)")
        );
        assert!(sync_sql.upsert_sync_cursor.contains("browser_sync_cursors"));
        assert!(
            sync_sql
                .mark_session_tab_synced
                .contains("sync_revision <= ?")
        );

        let data_model = browser_storage_data_model_json();
        assert!(data_model.contains(r#""storageSchemaVersion":6"#));
        assert!(data_model.contains(r#""recordType":"historyPage""#));
        assert!(data_model.contains(r#""recordType":"sessionTab""#));
        assert!(data_model.contains(r#""localSyncCursorTable":"browser_sync_cursors""#));

        let conflict_policy = browser_storage_sync_conflict_policy_json();
        assert!(conflict_policy.contains(r#""policy":"skipLocalDirtyOrNewerRevision""#));
        assert!(conflict_policy.contains(r#""reason":"localDirtyOrNewerRevision""#));
        assert!(conflict_policy.contains(r#""appliesToRecordTypes""#));

        let merge_policy = browser_storage_sync_merge_policy_json();
        assert!(merge_policy.contains(r#""mergePolicy":"historyPageAggregateByAddress""#));
        assert!(merge_policy.contains(r#""collection":"bookmarks""#));
        assert!(merge_policy.contains(r#""identity":"stable session id plus stable tab id"#));

        let address_policy = browser_storage_address_canonicalization_policy_json();
        assert!(address_policy.contains(r#""policy":"browserStorageAddressCanonicalization""#));
        assert!(address_policy.contains(r#""acceptedExternalSchemes""#));

        let canonical_addresses = browser_storage_canonicalize_addresses_json(
            r#"{"addresses":[" HTTPS://Example.COM:443/docs ","example.com"]}"#.to_string(),
        );
        assert!(canonical_addresses.contains(r#""canonicalAddress":"https://example.com/docs""#));
        assert!(canonical_addresses.contains(r#""reason":"invalidUrl""#));

        let folder_tree_policy = browser_storage_bookmark_folder_tree_integrity_policy_json();
        assert!(
            folder_tree_policy.contains(r#""policy":"browserStorageBookmarkFolderTreeIntegrity""#)
        );
        assert!(folder_tree_policy.contains(r#""integrityRules""#));

        let folder_tree_plan = browser_storage_bookmark_folder_tree_integrity_plan_json(
            r#"{"folders":[{"id":"a","parentId":"b"},{"id":"b","parentId":"a"}]}"#.to_string(),
        );
        assert!(folder_tree_plan.contains(r#""classification":"cycleDetected""#));
        assert!(folder_tree_plan.contains(r#""action":"rejectFolderMove""#));

        let bookmark_restore_policy = browser_storage_bookmark_restore_placement_policy_json();
        assert!(
            bookmark_restore_policy
                .contains(r#""policy":"browserStorageBookmarkRestorePlacement""#)
        );
        assert!(bookmark_restore_policy.contains(r#""placementRules""#));

        let bookmark_restore_plan = browser_storage_bookmark_restore_placement_plan_json(
            r#"{"folders":[{"id":"old","deletedAtUnixSeconds":1}],"bookmarks":[{"id":"bookmark-a","folderId":"old","title":"A","address":"https://example.com/a"}]}"#.to_string(),
        );
        assert!(bookmark_restore_plan.contains(r#""classification":"reassigned""#));
        assert!(
            bookmark_restore_plan.contains(r#""placementAction":"movedToRootAfterFolderDeletion""#)
        );

        let bookmark_ownership_policy = browser_storage_bookmark_ownership_policy_json();
        assert!(
            bookmark_ownership_policy.contains(r#""policy":"browserStorageBookmarkOwnership""#)
        );
        assert!(bookmark_ownership_policy.contains(r#""ownershipRules""#));

        let bookmark_ownership_plan = browser_storage_bookmark_ownership_plan_json(
            r#"{"bookmarks":[{"id":"user-bookmark","title":"User","address":"https://example.com/a","ownerKind":"user","createdAtUnixSeconds":1,"updatedAtUnixSeconds":2},{"id":"tab-bookmark","title":"Tab","address":"https://example.com/a","ownerKind":"tab","ownerId":"tab-a","createdAtUnixSeconds":1,"updatedAtUnixSeconds":3}]}"#.to_string(),
        );
        assert!(bookmark_ownership_plan.contains(r#""classification":"deduplicated""#));
        assert!(bookmark_ownership_plan.contains(r#""ownershipAction":"retainUserOwned""#));

        let history_visit_policy = browser_storage_history_visit_aggregation_policy_json();
        assert!(
            history_visit_policy.contains(r#""policy":"browserStorageHistoryVisitAggregation""#)
        );
        assert!(history_visit_policy.contains(r#""aggregationRules""#));

        let history_visit_plan = browser_storage_history_visit_aggregation_plan_json(
            r#"{"visits":[{"id":"visit-1","address":"HTTP://Example.COM:80/docs","title":"One","visitedAtUnixSeconds":100},{"id":"visit-2","address":"http://example.com/docs","title":"Two","visitedAtUnixSeconds":200}]}"#.to_string(),
        );
        assert!(history_visit_plan.contains(r#""classification":"aggregated""#));
        assert!(history_visit_plan.contains(r#""visitCount":2"#));

        let session_tab_ordering_policy = browser_storage_session_tab_ordering_policy_json();
        assert!(
            session_tab_ordering_policy.contains(r#""policy":"browserStorageSessionTabOrdering""#)
        );
        assert!(session_tab_ordering_policy.contains(r#""orderingRules""#));

        let session_tab_ordering_plan = browser_storage_session_tab_ordering_plan_json(
            r#"{"sessionTabs":[{"sessionId":"session-a","tabId":"tab-b","tabIndex":2,"title":"B","address":"https://example.com/b"},{"sessionId":"session-a","tabId":"tab-a","tabIndex":1,"title":"A","address":"https://example.com/a"}]}"#.to_string(),
        );
        assert!(session_tab_ordering_plan.contains(r#""classification":"ordered""#));
        assert!(session_tab_ordering_plan.contains(r#""orderedTabIds":["tab-a","tab-b"]"#));

        let session_tab_id_plan = browser_storage_session_tab_id_plan_json(
            r#"[{"id":"","index":0,"address":"actro://home"},{"id":"tab-a","index":1,"address":"https://example.com/a"}]"#.to_string(),
        );
        assert!(session_tab_id_plan.contains(r#""policy":"browserStorageSessionTabId""#));
        assert!(
            session_tab_id_plan
                .contains(r#""tabIds":["fa3d824d-efbc-593f-b327-a463b5e0973c","tab-a"]"#)
        );

        let active_tab_policy = browser_storage_session_active_tab_consistency_policy_json();
        assert!(
            active_tab_policy.contains(r#""policy":"browserStorageSessionActiveTabConsistency""#)
        );
        assert!(active_tab_policy.contains(r#""consistencyRules""#));

        let active_tab_plan = browser_storage_session_active_tab_consistency_plan_json(
            r#"{"sessions":[{"id":"session-a","activeTabIndex":9}],"sessionTabs":[{"sessionId":"session-a","tabId":"tab-a","tabIndex":0,"title":"A","address":"https://example.com/a"}]}"#.to_string(),
        );
        assert!(active_tab_plan.contains(r#""classification":"adjusted""#));
        assert!(active_tab_plan.contains(r#""activeTabId":"tab-a""#));

        let retention_policy = browser_storage_retention_pruning_policy_json();
        assert!(retention_policy.contains(r#""policy":"browserStorageRetentionPruning""#));
        assert!(retention_policy.contains(r#""maxHistoryPageCount""#));

        let retention_plan = browser_storage_retention_pruning_plan_json(
            r#"{"maxHistoryPages":1,"historyPages":[{"address":"https://example.com/a","lastVisitedAtUnixSeconds":1},{"address":"https://example.com/b","lastVisitedAtUnixSeconds":2}],"sessionTabs":[{"sessionId":"session-a","tabId":"tab-a","tabIndex":0,"title":"A","address":"https://example.com/a"},{"sessionId":"session-a","tabId":"tab-b","tabIndex":1,"title":"B","address":"https://example.com/b"}],"maxSessionTabsPerSession":1}"#.to_string(),
        );
        assert!(retention_plan.contains(r#""classification":"pruneHistoryAndSessions""#));
        assert!(retention_plan.contains(r#""reason":"historyPageLimitExceeded""#));
        assert!(retention_plan.contains(r#""reason":"sessionTabLimitExceeded""#));

        let empty_batch = empty_browser_storage_sync_batch_json("".to_string(), "".to_string(), -1);
        assert!(empty_batch.contains(r#""version":1"#));
        assert!(empty_batch.contains(r#""storageSchemaVersion":6"#));

        let normalized_batch = normalize_browser_storage_sync_batch_json(
            r#"{"version":99,"storageSchemaVersion":6,"scope":"profile","deviceId":"device-a","generatedAtUnixSeconds":1,"records":[]}"#.to_string(),
        );
        assert!(normalized_batch.contains(r#""scope":"profile"#));
        assert!(normalized_batch.contains(r#""records":[]"#));

        let dirty_rows = r#"[{"record_type":"historyPage","record_id":"https://example.com","sync_revision":1,"sync_state":"local","origin_device_id":"","updated_at":1,"address":"https://example.com","title":"","visit_count":1,"last_visited_at":1,"created_at":1}]"#.to_string();
        let dirty_batch = browser_storage_sync_batch_from_dirty_rows_json(
            "profile".to_string(),
            "device-a".to_string(),
            2,
            dirty_rows.clone(),
        );
        assert!(dirty_batch.contains(r#""recordType":"historyPage""#));
        assert!(dirty_batch.contains(r#""title":"example.com""#));

        let dirty_push_request = browser_storage_sync_push_request_from_dirty_rows_json(
            "profile".to_string(),
            "device-a".to_string(),
            2,
            dirty_rows,
        );
        assert!(dirty_push_request.contains(r#""requestType":"push""#));
        assert!(dirty_push_request.contains(r#""pushBatch""#));

        let normalized_ack = normalize_browser_storage_sync_ack_batch_json(
            r#"{"version":99,"storageSchemaVersion":6,"scope":"profile","deviceId":"device-a","syncedAtUnixSeconds":1,"records":[],"cursors":[{"collection":"historyPages","cursor":"cursor-a"}]}"#.to_string(),
        );
        assert!(normalized_ack.contains(r#""storageSchemaVersion":6"#));
        assert!(normalized_ack.contains(r#""lastSyncedAtUnixSeconds":1"#));

        let normalized_cursors = normalize_browser_storage_sync_cursors_json(
            r#"[{"collection":"historyPages","cursor":"cursor-a"},{"collection":"bad","cursor":"ignored"}]"#.to_string(),
        );
        assert!(normalized_cursors.contains(r#""collection":"historyPages""#));
        assert!(!normalized_cursors.contains("ignored"));

        let push_request = browser_storage_sync_push_request_json(normalized_batch.clone());
        assert!(push_request.contains(r#""requestType":"push""#));
        assert!(push_request.contains(r#""pushBatch""#));

        let pull_request = browser_storage_sync_pull_request_json(
            "profile".to_string(),
            "device-a".to_string(),
            2,
            normalized_cursors,
            0,
        );
        assert!(pull_request.contains(r#""requestType":"pull""#));
        assert!(pull_request.contains(r#""maxRecordsPerCollection":200"#));

        let ack_plan = browser_storage_sync_ack_plan_json(
            r#"{"version":1,"storageSchemaVersion":6,"scope":"profile","deviceId":"device-a","syncedAtUnixSeconds":1,"records":[{"recordType":"historyPage","recordId":"https://example.com","syncRevision":1}],"cursors":[]}"#.to_string(),
        );
        assert!(ack_plan.contains(r#""statementKey":"markHistoryPageSynced""#));
        assert!(ack_plan.contains(r#""params":[1,1,"device-a","https://example.com/",1]"#));

        let remote_apply_plan = browser_storage_sync_remote_apply_plan_json(
            r#"{"version":1,"storageSchemaVersion":6,"scope":"profile","deviceId":"device-b","generatedAtUnixSeconds":2,"records":[{"recordId":"ignored","syncRevision":3,"syncState":"remote","originDeviceId":"device-b","updatedAtUnixSeconds":2,"recordType":"historyPage","payload":{"address":"https://example.com","title":"Example","visitCount":1,"lastVisitedAtUnixSeconds":2,"createdAtUnixSeconds":1,"updatedAtUnixSeconds":2}}]}"#.to_string(),
        );
        assert!(remote_apply_plan.contains(r#""statementKey":"applyRemoteHistoryPage""#));
        assert!(remote_apply_plan.contains(r#""conflictPolicy":"skipLocalDirtyOrNewerRevision""#));

        let remote_apply_result = browser_storage_sync_remote_apply_result_json(
            remote_apply_plan,
            r#"{"version":1,"storageSchemaVersion":6,"scope":"profile","deviceId":"device-b","generatedAtUnixSeconds":3,"results":[{"operationIndex":0,"rowsAffected":0}]}"#.to_string(),
        );
        assert!(remote_apply_result.contains(r#""skippedCount":1"#));
        assert!(remote_apply_result.contains(r#""reason":"localDirtyOrNewerRevision""#));

        let server_merge_plan =
            browser_storage_sync_server_merge_plan_json(dirty_push_request.clone());
        assert!(server_merge_plan.contains(r#""statementKey":"mergePushedHistoryPage""#));
        assert!(server_merge_plan.contains(r#""mergePolicy":"historyPageAggregateByAddress""#));

        let server_merge_result = browser_storage_sync_server_merge_result_json(
            server_merge_plan,
            r#"{"version":1,"storageSchemaVersion":6,"scope":"profile","deviceId":"device-a","generatedAtUnixSeconds":5,"results":[{"operationIndex":0,"rowsAffected":1}]}"#.to_string(),
        );
        assert!(server_merge_result.contains(r#""acceptedCount":1"#));
        assert!(server_merge_result.contains(r#""ackBatch""#));

        let empty_profile_batch =
            empty_browser_storage_sync_batch_json("profile".to_string(), "device-a".to_string(), 2);
        let cycle_response =
            browser_storage_sync_cycle_response_json(empty_profile_batch, normalized_ack);
        assert!(cycle_response.contains(r#""responseType":"syncCycle""#));
        assert!(cycle_response.contains(r#""remoteBatch""#));
        assert!(cycle_response.contains(r#""ackBatch""#));

        let normalized_cycle_response =
            normalize_browser_storage_sync_cycle_response_json(cycle_response.clone());
        assert!(normalized_cycle_response.contains(r#""responseType":"syncCycle""#));

        let client_cycle_plan =
            browser_storage_sync_client_cycle_plan_json(normalized_cycle_response.clone());
        assert!(client_cycle_plan.contains(r#""action":"applyAck""#));
        assert!(client_cycle_plan.contains(r#""ackPlan""#));

        let transport_contract = browser_storage_sync_transport_contract_json();
        assert!(transport_contract.contains("/v1/browser-storage/sync/cycle"));
        assert!(transport_contract.contains(r#""Authorization""#));

        let cloud_store_contract = browser_storage_sync_cloud_store_contract_json();
        assert!(cloud_store_contract.contains(r#""rootPath":"Actro/BrowserSync""#));
        assert!(cloud_store_contract.contains(r#""operation":"write""#));
        assert!(cloud_store_contract.contains("expectedRevision"));
        assert!(cloud_store_contract.contains(r#""adapterKind":"opendal""#));

        let provider_adapter_contract = browser_storage_sync_cloud_provider_adapter_contract_json();
        assert!(provider_adapter_contract.contains(r#""planType":"cloudProviderAdapterPlan""#));
        assert!(provider_adapter_contract.contains("coarse rounds"));

        let provider_adapter_plan = browser_storage_sync_cloud_provider_adapter_plan_json(
            r#"{"providerKind":"localFolder","rootPath":"Actro/BrowserSync","revisionKind":"contentHash","supportsPrefixList":true,"supportsPagedList":true,"supportsConditionalWrite":true,"supportsConditionalDelete":true,"supportsReadIfChanged":true,"supportsAtomicRename":false,"supportsAppFolder":true,"backgroundSync":"platformScheduled","conflictResolution":"optimisticRevision","maxObjectBytes":8388608,"maxPageSize":1000}"#.to_string(),
            8,
        );
        assert!(provider_adapter_plan.contains(r#""classification":"ready""#));
        assert!(provider_adapter_plan.contains(r#""productionReady":true"#));

        let provider_connection_contract =
            browser_storage_sync_cloud_provider_connection_contract_json();
        assert!(
            provider_connection_contract
                .contains(r#""planType":"cloudProviderConnectionStatusPolicy""#)
        );
        assert!(provider_connection_contract.contains("No Actrium product server"));

        let provider_error_policy = browser_storage_sync_cloud_provider_error_policy_json();
        assert!(provider_error_policy.contains(r#""planType":"cloudProviderErrorClassification""#));
        assert!(provider_error_policy.contains("coarse native/provider rounds"));

        let provider_connection_policy =
            browser_storage_sync_cloud_provider_connection_status_policy_json(
                r#"{"providerKind":"localFolder","connectionState":"connected","credentialState":"available","membershipStatus":"active","cloudStoreReady":true}"#.to_string(),
                0,
                8,
            );
        assert!(provider_connection_policy.contains(r#""classification":"ready""#));
        assert!(provider_connection_policy.contains(r#""shouldAttemptSync":true"#));

        let provider_error_classification =
            browser_storage_sync_cloud_provider_error_classification_json(
                r#"{"providerKind":"googleDrive","errors":[{"operationIndex":1,"operationType":"writeManifest","providerStatusCode":412,"message":"etag mismatch"}]}"#.to_string(),
                0,
                8,
            );
        assert!(
            provider_error_classification
                .contains(r#""classification":"cloudStateRereadRequired""#)
        );
        assert!(provider_error_classification.contains(r#""canonicalErrorKind":"conflict""#));

        let cloud_store_preflight = browser_storage_sync_cloud_store_capability_preflight_json(
            r#"{"providerKind":"memory","rootPath":"Actro/BrowserSync","revisionKind":"monotonicCounter","supportsPrefixList":true,"supportsPagedList":true,"supportsConditionalWrite":true,"supportsConditionalDelete":true,"supportsReadIfChanged":true,"supportsAtomicRename":false,"supportsAppFolder":true,"backgroundSync":"testControlled","conflictResolution":"optimisticRevision","maxObjectBytes":8388608,"maxPageSize":1000}"#.to_string(),
            8,
        );
        assert!(cloud_store_preflight.contains(r#""planType":"cloudStoreCapabilityPreflight""#));
        assert!(cloud_store_preflight.contains(r#""classification":"ready""#));

        let local_folder_capabilities = browser_storage_sync_cloud_local_folder_capabilities_json();
        assert!(local_folder_capabilities.contains(r#""providerKind":"localFolder""#));
        assert!(local_folder_capabilities.contains(r#""revisionKind":"contentHash""#));

        let local_folder_preflight =
            browser_storage_sync_cloud_local_folder_capability_preflight_json(8);
        assert!(local_folder_preflight.contains(r#""planType":"cloudStoreCapabilityPreflight""#));
        assert!(local_folder_preflight.contains(r#""providerKind":"localfolder""#));
        assert!(local_folder_preflight.contains(r#""classification":"ready""#));

        let cloud_manifest = browser_storage_sync_cloud_default_manifest_json(
            "profile".to_string(),
            "device-a".to_string(),
            8,
        );
        let high_watermark_policy = browser_storage_sync_cloud_high_watermark_policy_json();
        assert!(
            high_watermark_policy
                .contains(r#""policyName":"browserStorageSyncCloudHighWatermark""#)
        );
        let high_watermark_plan = browser_storage_sync_cloud_high_watermark_plan_json(
            cloud_manifest.clone(),
            "[]".to_string(),
            "[]".to_string(),
            "[]".to_string(),
            "device-a".to_string(),
            8,
        );
        assert!(high_watermark_plan.contains(r#""planType":"cloudHighWatermarkRetention""#));
        assert!(high_watermark_plan.contains(r#""allCurrent":true"#));
        let cleanup_result_plan = browser_storage_sync_cloud_cleanup_result_plan_json(
            high_watermark_plan.clone(),
            "[]".to_string(),
            8,
        );
        assert!(cleanup_result_plan.contains(r#""planType":"cloudCleanupResult""#));
        assert!(cleanup_result_plan.contains(r#""clientAction":"nothingToCleanup""#));
        let cloud_compatibility_preflight = browser_storage_sync_cloud_compatibility_preflight_json(
            format!(
                r#"[{{"path":"Actro/BrowserSync/manifest.json","document":{cloud_manifest}}}]"#
            ),
            8,
        );
        assert!(
            cloud_compatibility_preflight.contains(r#""planType":"cloudCompatibilityPreflight""#)
        );
        assert!(cloud_compatibility_preflight.contains(r#""classification":"compatible""#));

        let cloud_schema_rollout = browser_storage_sync_cloud_schema_rollout_plan_json(
            cloud_compatibility_preflight.clone(),
            8,
        );
        assert!(cloud_schema_rollout.contains(r#""planType":"cloudSchemaRolloutPlan""#));
        assert!(cloud_schema_rollout.contains(r#""classification":"ready""#));
        assert!(cloud_schema_rollout.contains(r#""compatibilityWindow":"currentOnly""#));

        let cloud_schema_migration_playbook =
            browser_storage_sync_cloud_schema_migration_playbook_json(cloud_schema_rollout, 8);
        assert!(
            cloud_schema_migration_playbook
                .contains(r#""planType":"cloudSchemaMigrationPlaybook""#)
        );
        assert!(
            cloud_schema_migration_playbook.contains(r#""classification":"noMigrationRequired""#)
        );
        assert!(cloud_schema_migration_playbook.contains(r#""shouldAllowNormalSync":true"#));

        let cloud_recovery_snapshot_plan = browser_storage_sync_cloud_recovery_snapshot_plan_json(
            cloud_schema_migration_playbook.clone(),
            cloud_compatibility_preflight.clone(),
            8,
        );
        assert!(cloud_recovery_snapshot_plan.contains(r#""planType":"cloudRecoverySnapshotPlan""#));
        assert!(cloud_recovery_snapshot_plan.contains(r#""shouldSnapshot":false"#));
        let cloud_recovery_snapshot_result =
            browser_storage_sync_cloud_recovery_snapshot_result_plan_json(
                cloud_recovery_snapshot_plan,
                "[]".to_string(),
                8,
            );
        assert!(
            cloud_recovery_snapshot_result.contains(r#""planType":"cloudRecoverySnapshotResult""#)
        );
        assert!(cloud_recovery_snapshot_result.contains(r#""completed":true"#));

        let cloud_recovery_snapshot_round =
            browser_storage_sync_cloud_local_folder_recovery_snapshot_round_json(
                "".to_string(),
                cloud_schema_migration_playbook,
                cloud_compatibility_preflight,
                8,
            );
        assert_eq!(cloud_recovery_snapshot_round, "null");

        let cloud_compaction_round = browser_storage_sync_cloud_local_folder_compaction_round_json(
            "".to_string(),
            "device-a".to_string(),
            8,
        );
        assert_eq!(cloud_compaction_round, "null");

        let cloud_cleanup_round = browser_storage_sync_cloud_local_folder_cleanup_round_json(
            "".to_string(),
            "[]".to_string(),
            "device-a".to_string(),
            8,
        );
        assert_eq!(cloud_cleanup_round, "null");

        let cloud_recovery_retention_round =
            browser_storage_sync_cloud_local_folder_recovery_retention_round_json(
                "".to_string(),
                2,
                8,
            );
        assert_eq!(cloud_recovery_retention_round, "null");

        let provider_diagnostics = browser_storage_sync_cloud_provider_diagnostics_json(
            local_folder_preflight,
            "".to_string(),
            "".to_string(),
            "".to_string(),
            "".to_string(),
            9,
        );
        assert!(provider_diagnostics.contains(r#""planType":"cloudProviderDiagnostics""#));
        assert!(provider_diagnostics.contains(r#""classification":"ready""#));

        let provider_error_classification =
            browser_storage_sync_cloud_provider_error_classification_json(
                r#"{"providerKind":"googleDrive","errors":[{"operationType":"writeManifest","providerStatusCode":412,"message":"etag mismatch"}]}"#.to_string(),
                0,
                10,
            );
        let provider_error_diagnostics = browser_storage_sync_cloud_provider_diagnostics_json(
            "".to_string(),
            "".to_string(),
            provider_error_classification,
            "".to_string(),
            "".to_string(),
            11,
        );
        assert!(provider_error_diagnostics.contains(r#""classification":"cloudConflict""#));
        assert!(
            provider_error_diagnostics
                .contains(r#""providerErrorClassification":"cloudStateRereadRequired""#)
        );
        assert!(provider_error_diagnostics.contains(r#""pendingCloudReread":true"#));

        let cloud_cycle_attempt_plan = browser_storage_sync_cloud_cycle_attempt_plan_json(
            r#"{"scope":"profile","deviceId":"device-a","generatedAtUnixSeconds":7,"completed":false,"shouldRetry":false,"shouldReread":false,"shouldAckLocal":false,"shouldApplyRemote":false,"clientAction":"recoverProviderCredentials","pushRound":{"resultPlan":{"issues":[{"reason":"unauthorized","retryable":false}]}}}"#.to_string(),
            0,
            10_000,
        );
        assert!(cloud_cycle_attempt_plan.contains(r#""planType":"cloudCycleAttemptPlan""#));
        assert!(cloud_cycle_attempt_plan.contains(r#""attemptAction":"reconnectProvider""#));
        assert!(cloud_cycle_attempt_plan.contains(r#""shouldStopUntilRecovery":true"#));

        let cloud_membership_attempt_plan =
            browser_storage_sync_cloud_membership_attempt_plan_json(
                r#"{"scope":"profile","actorDeviceId":"device-a","memberDeviceId":"device-b","membershipAction":"connect","generatedAtUnixSeconds":7,"completed":false,"shouldRetry":false,"shouldReread":false,"clientAction":"recoverProviderCredentials","resultPlan":{"issues":[{"reason":"unauthorized","retryable":false}]}}"#.to_string(),
                0,
                10_000,
            );
        assert!(
            cloud_membership_attempt_plan.contains(r#""planType":"cloudMembershipAttemptPlan""#)
        );
        assert!(cloud_membership_attempt_plan.contains(r#""attemptAction":"reconnectProvider""#));
        assert!(cloud_membership_attempt_plan.contains(r#""shouldStopUntilRecovery":true"#));

        let cloud_membership_loop_plan = browser_storage_sync_cloud_membership_loop_plan_json(
            r#"[{"scope":"profile","actorDeviceId":"device-a","memberDeviceId":"device-b","membershipAction":"connect","generatedAtUnixSeconds":7,"completed":false,"shouldRetry":false,"shouldReread":false,"clientAction":"recoverProviderCredentials","resultPlan":{"issues":[{"reason":"unauthorized","retryable":false}]}}]"#.to_string(),
            0,
            10_000,
            3,
        );
        assert!(cloud_membership_loop_plan.contains(r#""planType":"cloudMembershipLoopPlan""#));
        assert!(cloud_membership_loop_plan.contains(r#""finalAction":"reconnectProvider""#));
        assert!(cloud_membership_loop_plan.contains(r#""shouldStopUntilRecovery":true"#));

        let cloud_cycle_loop_plan = browser_storage_sync_cloud_cycle_loop_plan_json(
            r#"[{"scope":"profile","deviceId":"device-a","generatedAtUnixSeconds":7,"completed":false,"shouldRetry":false,"shouldReread":false,"shouldAckLocal":false,"shouldApplyRemote":false,"clientAction":"recoverProviderCredentials","pushRound":{"resultPlan":{"issues":[{"reason":"unauthorized","retryable":false}]}}}]"#.to_string(),
            0,
            10_000,
            3,
        );
        assert!(cloud_cycle_loop_plan.contains(r#""planType":"cloudCycleLoopPlan""#));
        assert!(cloud_cycle_loop_plan.contains(r#""finalAction":"reconnectProvider""#));
        assert!(cloud_cycle_loop_plan.contains(r#""shouldStopUntilRecovery":true"#));

        let cloud_observability_event = browser_storage_sync_cloud_observability_event_json(
            provider_diagnostics,
            cloud_membership_attempt_plan,
            cloud_membership_loop_plan,
            10_001,
        );
        assert!(cloud_observability_event.contains(r#""planType":"cloudObservabilityEvent""#));
        assert!(
            cloud_observability_event
                .contains(r#""eventName":"browserSyncCloudUserActionRequired""#)
        );
        assert!(cloud_observability_event.contains(r#""redactedExportAllowed":true"#));

        let local_folder_root = std::env::temp_dir().join(format!(
            "actrium-core-ffi-local-folder-cycle-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&local_folder_root);
        let local_folder_cycle_round = browser_storage_sync_cloud_local_folder_cycle_round_json(
            local_folder_root.to_string_lossy().to_string(),
            "null".to_string(),
            "[]".to_string(),
            "device-a".to_string(),
            10_000,
            20,
        );
        let _ = std::fs::remove_dir_all(&local_folder_root);
        assert!(local_folder_cycle_round.contains(r#""planType":"cycleRound""#));

        let request_plan = browser_storage_sync_cycle_request_plan_json(
            "http://127.0.0.1:8787/".to_string(),
            "token-a-123".to_string(),
            browser_storage_sync_push_request_json(empty_browser_storage_sync_batch_json(
                "profile".to_string(),
                "device-a".to_string(),
                6,
            )),
            r#"[{"collection":"historyPages","cursor":"7"}]"#.to_string(),
        );
        assert!(request_plan.contains(r#""method":"POST""#));
        assert!(request_plan.contains("/v1/browser-storage/sync/cycle"));
        assert!(request_plan.contains(r#""Authorization","value":"Bearer token-a-123""#));
        assert!(request_plan.contains(r#""bodyJson""#));

        let transport_result = browser_storage_sync_cycle_transport_result_json(
            200,
            normalized_cycle_response,
            "".to_string(),
        );
        assert!(transport_result.contains(r#""classification":"success""#));
        assert!(transport_result.contains(r#""clientAction":"buildClientCyclePlan""#));

        let retry_result = browser_storage_sync_cycle_transport_result_json(
            503,
            "".to_string(),
            "try later".to_string(),
        );
        assert!(retry_result.contains(r#""classification":"serverUnavailable""#));
        assert!(retry_result.contains(r#""shouldRetry":true"#));

        let status_policy = browser_storage_sync_status_policy_json(
            "serverUnavailable".to_string(),
            true,
            "retryWithBackoff".to_string(),
            2,
        );
        assert!(status_policy.contains(r#""schedulerAction":"scheduleRetry""#));
        assert!(status_policy.contains(r#""retryDelaySeconds":20"#));

        let schedule_state = browser_storage_sync_schedule_state_json(status_policy, 10_000);
        assert!(schedule_state.contains(r#""schedulerAction":"scheduleRetry""#));
        assert!(schedule_state.contains(r#""nextRetryAttempt":3"#));
        assert!(schedule_state.contains(r#""nextRunAtUnixSeconds":10020"#));

        let scheduler_status = browser_storage_sync_scheduler_status_json(
            r#"{"retryAttempt":2,"schedulerAction":"scheduleRetry","nextRunDelaySeconds":20,"nextRunAtUnixSeconds":10020,"pendingRunScheduled":true,"lastResultJson":"{\"classification\":\"serverUnavailable\"}"}"#.to_string(),
        );
        assert!(scheduler_status.contains(r#""status":"retryScheduled""#));
        assert!(scheduler_status.contains(r#""lastClassification":"serverUnavailable""#));
    }

    #[test]
    fn ffi_schema_exports_version_tables_and_tag_seed() {
        assert_eq!(core_schema_version(), 2);
        assert!(core_schema_table_names().contains(&"tab_sessions".to_string()));
        assert!(
            core_schema_statements()
                .iter()
                .any(|statement| statement.contains("CREATE TABLE IF NOT EXISTS history"))
        );
        assert!(
            default_tags()
                .iter()
                .any(|tag| tag.name == "App" && tag.is_system)
        );
        assert_eq!(
            default_system_tags()
                .into_iter()
                .map(|tag| tag.name)
                .collect::<Vec<_>>(),
            vec!["App", "Publisher", "LastUsed", "Frequent"]
        );
        assert_eq!(default_tag_colors().len(), 10);
        assert_eq!(default_tag_colors()[0], "#FF3B30");
    }

    #[test]
    fn ffi_repository_sql_exports_apple_history_and_tag_queries() {
        let history_sql = core_history_repository_sql();
        assert_eq!(
            history_sql.insert_visit,
            "INSERT INTO history (id, title, app_url, app_id, visit_time) VALUES (?, ?, ?, ?, ?)"
        );
        assert_eq!(
            history_sql.select_recent,
            "SELECT * FROM history ORDER BY visit_time DESC LIMIT ?"
        );
        assert_eq!(history_sql.delete_all, "DELETE FROM history");
        assert_eq!(
            core_history_search_title_param("Hello".to_string()).as_deref(),
            Some("%hello%")
        );
        assert_eq!(core_history_search_title_param("".to_string()), None);
        let history_item = core_history_item_from_row(CoreHistoryItemRowInfo {
            id: "history-1".to_string(),
            title: "Example".to_string(),
            app_url: Some("actro://example".to_string()),
            app_id: Some("example".to_string()),
            visit_time_seconds: 1_700_000_000,
        });
        assert_eq!(history_item.id, "history-1");
        assert_eq!(history_item.title, "Example");
        assert_eq!(history_item.app_url.as_deref(), Some("actro://example"));
        assert_eq!(history_item.visit_time_seconds, 1_700_000_000);

        let tag_sql = core_tag_repository_sql();
        assert_eq!(tag_sql.count_all, "SELECT COUNT(*) FROM tags");
        assert_eq!(
            tag_sql.select_all,
            "SELECT * FROM tags ORDER BY is_system DESC, name ASC"
        );
        assert!(tag_sql.select_by_bookmark_id.contains("bookmark_tags"));
        assert_eq!(
            tag_sql.insert_or_ignore_bookmark_tag,
            "INSERT OR IGNORE INTO bookmark_tags (bookmark_id, tag_id) VALUES (?, ?)"
        );
        let tag = core_tag_from_row(CoreTagRowInfo {
            id: "tag-1".to_string(),
            name: "Pinned".to_string(),
            color: Some("#007AFF".to_string()),
            is_system_value: 1,
        });
        assert_eq!(tag.id, "tag-1");
        assert_eq!(tag.name, "Pinned");
        assert_eq!(tag.color.as_deref(), Some("#007AFF"));
        assert!(tag.is_system);
        assert!(
            !core_tag_from_row(CoreTagRowInfo {
                id: "tag-2".to_string(),
                name: "User".to_string(),
                color: None,
                is_system_value: 0,
            })
            .is_system
        );

        let bookmark_sql = core_bookmark_repository_sql();
        assert!(
            bookmark_sql
                .insert_bookmark
                .starts_with("INSERT INTO bookmarks")
        );
        assert_eq!(
            bookmark_sql.select_all,
            "SELECT * FROM bookmarks ORDER BY title ASC"
        );
        assert!(bookmark_sql.select_by_tag.contains("bookmark_tags"));
        assert_eq!(bookmark_sql.vacuum, "VACUUM");
        assert_eq!(
            core_bookmark_search_params("Note".to_string()),
            vec!["%note%".to_string(), "%note%".to_string()]
        );
        assert!(core_bookmark_search_params("".to_string()).is_empty());
        let bookmark = core_bookmark_from_row(CoreBookmarkRowInfo {
            id: "bookmark-1".to_string(),
            title: "Docs".to_string(),
            app_url: Some("actro://docs".to_string()),
            app_id: Some("docs".to_string()),
            created_at_seconds: 1_700_000_001,
            last_used_at_seconds: Some(1_700_000_002),
            publisher: Some("Actrium".to_string()),
            notes: Some("Pinned".to_string()),
            favicon: Some("star.fill".to_string()),
        });
        assert_eq!(bookmark.id, "bookmark-1");
        assert_eq!(bookmark.title, "Docs");
        assert_eq!(bookmark.app_url.as_deref(), Some("actro://docs"));
        assert_eq!(bookmark.last_used_at_seconds, Some(1_700_000_002));

        let app_sql = core_app_repository_sql();
        assert!(
            app_sql
                .insert_or_replace_app
                .starts_with("INSERT OR REPLACE INTO apps")
        );
        assert_eq!(app_sql.select_all, "SELECT * FROM apps ORDER BY name ASC");
        assert!(
            app_sql
                .search_by_name_description_or_bundle_id
                .contains("LOWER(bundle_id)")
        );
        assert_eq!(app_sql.vacuum, "VACUUM");
        assert_eq!(
            core_app_search_params("Local".to_string()),
            vec![
                "%local%".to_string(),
                "%local%".to_string(),
                "%local%".to_string()
            ]
        );
        assert!(core_app_search_params("".to_string()).is_empty());
        let app = core_installed_app_from_row(CoreInstalledAppRowInfo {
            id: Some("app-1".to_string()),
            name: Some("Demo".to_string()),
            bundle_id: Some("com.example.demo".to_string()),
            version: Some("1.0.0".to_string()),
            description: None,
            source_type: Some("localDev".to_string()),
            source_path: Some("/tmp/demo.actr".to_string()),
            icon: Some("app.fill".to_string()),
            installed_at_seconds: Some(1_700_000_003),
            last_used_at_seconds: None,
            is_pinned_value: 1,
        })
        .unwrap();
        assert_eq!(app.id, "app-1");
        assert_eq!(app.source_type, "localDev");
        assert!(app.is_pinned);
        assert!(
            core_installed_app_from_row(CoreInstalledAppRowInfo {
                id: Some("app-2".to_string()),
                name: Some("Broken".to_string()),
                bundle_id: Some("com.example.broken".to_string()),
                version: None,
                description: None,
                source_type: Some("local-dev".to_string()),
                source_path: Some("/tmp/broken.actr".to_string()),
                icon: None,
                installed_at_seconds: Some(1_700_000_004),
                last_used_at_seconds: None,
                is_pinned_value: 0,
            })
            .is_none()
        );
    }

    #[test]
    fn ffi_repository_bind_params_preserve_native_sql_order() {
        let history_params = core_history_insert_visit_params(
            "history-1".to_string(),
            "Example".to_string(),
            Some("actro://example".to_string()),
            None,
            1_700_000_010,
        );
        assert_eq!(history_params.len(), 5);
        assert_eq!(history_params[0].text.as_deref(), Some("history-1"));
        assert_eq!(history_params[2].text.as_deref(), Some("actro://example"));
        assert_eq!(history_params[3].kind, "null");
        assert_eq!(history_params[4].integer, Some(1_700_000_010));

        let tag_params = core_tag_insert_params(
            "tag-1".to_string(),
            "Work".to_string(),
            Some("#34C759".to_string()),
            true,
        );
        assert_eq!(tag_params.len(), 4);
        assert_eq!(tag_params[0].text.as_deref(), Some("tag-1"));
        assert_eq!(tag_params[2].text.as_deref(), Some("#34C759"));
        assert_eq!(tag_params[3].integer, Some(1));
        let tag_update_params =
            core_tag_update_params("Personal".to_string(), None, "tag-2".to_string());
        assert_eq!(tag_update_params.len(), 3);
        assert_eq!(tag_update_params[0].text.as_deref(), Some("Personal"));
        assert_eq!(tag_update_params[1].kind, "null");
        assert_eq!(tag_update_params[2].text.as_deref(), Some("tag-2"));

        let bookmark = CoreBookmarkInfo {
            id: "bookmark-1".to_string(),
            title: "Docs".to_string(),
            app_url: Some("actro://docs".to_string()),
            app_id: Some("docs".to_string()),
            created_at_seconds: 1_700_000_011,
            last_used_at_seconds: Some(1_700_000_012),
            publisher: Some("Actrium".to_string()),
            notes: None,
            favicon: Some("star.fill".to_string()),
        };
        let bookmark_insert_params = core_bookmark_insert_params(bookmark.clone());
        assert_eq!(bookmark_insert_params.len(), 9);
        assert_eq!(
            bookmark_insert_params[0].text.as_deref(),
            Some("bookmark-1")
        );
        assert_eq!(bookmark_insert_params[4].integer, Some(1_700_000_011));
        assert_eq!(bookmark_insert_params[7].kind, "null");
        let bookmark_update_params = core_bookmark_update_params(bookmark);
        assert_eq!(bookmark_update_params.len(), 8);
        assert_eq!(bookmark_update_params[0].text.as_deref(), Some("Docs"));
        assert_eq!(
            bookmark_update_params[7].text.as_deref(),
            Some("bookmark-1")
        );

        let app = CoreInstalledAppInfo {
            id: "app-1".to_string(),
            name: "Demo".to_string(),
            bundle_id: "com.example.demo".to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            source_type: "localDev".to_string(),
            source_path: "/tmp/demo.actr".to_string(),
            icon: None,
            installed_at_seconds: 1_700_000_013,
            last_used_at_seconds: Some(1_700_000_014),
            is_pinned: true,
        };
        let app_insert_params = core_installed_app_insert_params(app.clone()).unwrap();
        assert_eq!(app_insert_params.len(), 11);
        assert_eq!(app_insert_params[0].text.as_deref(), Some("app-1"));
        assert_eq!(app_insert_params[5].text.as_deref(), Some("localDev"));
        assert_eq!(app_insert_params[10].integer, Some(1));
        let app_update_params = core_installed_app_update_params(app).unwrap();
        assert_eq!(app_update_params.len(), 8);
        assert_eq!(app_update_params[0].text.as_deref(), Some("Demo"));
        assert_eq!(app_update_params[7].text.as_deref(), Some("app-1"));

        let invalid_app = CoreInstalledAppInfo {
            id: "app-2".to_string(),
            name: "Broken".to_string(),
            bundle_id: "com.example.broken".to_string(),
            version: None,
            description: None,
            source_type: "local-dev".to_string(),
            source_path: "/tmp/broken.actr".to_string(),
            icon: None,
            installed_at_seconds: 1_700_000_015,
            last_used_at_seconds: None,
            is_pinned: false,
        };
        assert!(core_installed_app_insert_params(invalid_app).is_err());
    }

    #[test]
    fn ffi_speech_helpers_match_android_asr_expectations() {
        assert_eq!(asr_model_language_dir("zh-CN".to_string()), "zh");
        assert_eq!(asr_model_language_dir("en-US".to_string()), "en");
        let model_plan = asr_model_plan("zh-CN".to_string());
        assert_eq!(model_plan.language_dir, "zh");
        assert_eq!(model_plan.asset_path, "model/asr/zh");
        assert_eq!(model_plan.storage_relative_path, "model/asr/zh");
        assert_eq!(model_plan.ready_marker, ".model_ready");
        let contract = asr_bridge_contract();
        assert_eq!(contract.module_name, "AsrModule");
        assert_eq!(contract.result_event_name, "onAsrResult");
        assert_eq!(contract.error_event_name, "onAsrError");
        assert_eq!(contract.error_init, "ASR_INIT_ERROR");
        assert_eq!(contract.error_feed, "ASR_FEED_ERROR");
        assert_eq!(contract.error_stop, "ASR_STOP_ERROR");
        assert_eq!(contract.key_text, "text");
        assert_eq!(contract.key_is_final, "isFinal");
        assert_eq!(
            parse_vosk_result_text(r#"{"text":"hello"}"#.to_string()),
            "hello"
        );
        assert_eq!(
            parse_vosk_partial_text(r#"{"partial":"he"}"#.to_string()),
            "he"
        );
        assert_eq!(parse_vosk_result_text("not json".to_string()), "");
        assert_eq!(
            post_process_zh_asr_segments(
                "\u{4eca}\u{5929} \u{5929}\u{6c14} \u{5f88}\u{597d}".to_string(),
                vec![
                    AsrSegmentInfo {
                        word: "\u{4eca}\u{5929}".to_string(),
                        nature: Some("t".to_string()),
                    },
                    AsrSegmentInfo {
                        word: "\u{5929}\u{6c14}".to_string(),
                        nature: Some("n".to_string()),
                    },
                    AsrSegmentInfo {
                        word: "\u{5f88}\u{597d}".to_string(),
                        nature: Some("a".to_string()),
                    },
                ],
            ),
            "\u{4eca}\u{5929}\u{ff0c}\u{5929}\u{6c14}\u{5f88}\u{597d}\u{3002}"
        );
    }

    #[test]
    fn ffi_runtime_app_status_helpers_match_runtime_contract() {
        assert_eq!(runtime_app_status_alive(), "alive");
        assert_eq!(runtime_app_status_dead(), "dead");
        assert_eq!(default_runtime_app_status(), "alive");
        assert_eq!(
            normalize_runtime_app_status("alive".to_string()).as_deref(),
            Some("alive")
        );
        assert_eq!(
            normalize_runtime_app_status("dead".to_string()).as_deref(),
            Some("dead")
        );
        assert_eq!(normalize_runtime_app_status("Dead".to_string()), None);
    }

    #[test]
    fn ffi_active_tab_row_mapping_preserves_persisted_fields() {
        let tab = active_tab_from_row(ActiveTabRowInfo {
            id: "tab-1".to_string(),
            name: "Demo".to_string(),
            icon: "icon.png".to_string(),
            screenshot: "shot.png".to_string(),
            has_unread: true,
            url: "https://example.test".to_string(),
            is_marked: true,
            status: "dead".to_string(),
            sort_order: 7,
        });

        assert_eq!(tab.id, "tab-1");
        assert_eq!(tab.name, "Demo");
        assert!(tab.has_unread);
        assert!(tab.is_marked);
        assert!(!tab.panel_visible);
        assert_eq!(tab.status, "dead");
    }

    #[test]
    fn ffi_active_tab_row_mapping_defaults_unknown_status_to_alive() {
        let row = active_tab_to_row(
            ActiveTabInfo {
                id: "tab-1".to_string(),
                name: "".to_string(),
                icon: "".to_string(),
                screenshot: "".to_string(),
                has_unread: false,
                url: "".to_string(),
                is_marked: false,
                panel_visible: true,
                status: "Dead".to_string(),
            },
            3,
        );

        assert_eq!(row.status, "alive");
        assert_eq!(row.sort_order, 3);
    }

    #[test]
    fn ffi_active_tab_rows_assign_stable_sort_order() {
        let rows = active_tab_rows_from_tabs(vec![
            ActiveTabInfo {
                id: "a".to_string(),
                name: "A".to_string(),
                icon: "".to_string(),
                screenshot: "".to_string(),
                has_unread: false,
                url: "".to_string(),
                is_marked: false,
                panel_visible: false,
                status: "alive".to_string(),
            },
            ActiveTabInfo {
                id: "b".to_string(),
                name: "B".to_string(),
                icon: "".to_string(),
                screenshot: "".to_string(),
                has_unread: true,
                url: "about:blank".to_string(),
                is_marked: true,
                panel_visible: true,
                status: "dead".to_string(),
            },
        ]);

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "a");
        assert_eq!(rows[0].sort_order, 0);
        assert_eq!(rows[1].id, "b");
        assert_eq!(rows[1].sort_order, 1);
        assert_eq!(rows[1].status, "dead");
    }

    #[test]
    fn ffi_runtime_tab_update_preserves_android_payload_semantics() {
        let update = runtime_tab_update_from_fields(
            Some("tab-1".to_string()),
            Some("Updated".to_string()),
            None,
            Some("actro://updated".to_string()),
            Some("Dead".to_string()),
        )
        .unwrap();

        assert_eq!(update.tab_id, "tab-1");
        assert_eq!(update.title.as_deref(), Some("Updated"));
        assert_eq!(update.icon, None);
        assert_eq!(update.app_url.as_deref(), Some("actro://updated"));
        assert_eq!(update.status.as_deref(), Some("alive"));

        assert!(runtime_tab_update_from_fields(None, None, None, None, None).is_none());
    }

    #[test]
    fn ffi_runtime_simple_bridge_payloads_preserve_android_contracts() {
        assert_eq!(runtime_bridge_tab_id_key(), "tabId");
        assert_eq!(runtime_bridge_title_key(), "title");
        assert_eq!(runtime_bridge_icon_key(), "icon");
        assert_eq!(runtime_bridge_app_url_key(), "appUrl");
        assert_eq!(runtime_bridge_status_key(), "status");
        assert_eq!(runtime_bridge_unread_key(), "unread");
        assert_eq!(runtime_bridge_marked_key(), "marked");
        assert_eq!(runtime_bridge_is_bookmarked_key(), "isBookmarked");
        assert_eq!(runtime_bridge_visible_key(), "visible");
        assert_eq!(runtime_bridge_container_width_key(), "containerWidth");
        assert_eq!(runtime_bridge_container_height_key(), "containerHeight");
        assert_eq!(
            runtime_tab_entered_fullscreen_event_name(),
            "onTabEnteredFullscreen"
        );
        assert_eq!(
            runtime_tab_exited_fullscreen_event_name(),
            "onTabExitedFullscreen"
        );
        assert_eq!(
            runtime_tab_bookmark_changed_event_name(),
            "onTabBookmarkChanged"
        );
        assert_eq!(
            runtime_extension_panel_visible_change_event_name(),
            "onExtensionPanelVisibleChange"
        );
        assert_eq!(
            runtime_container_size_change_event_name(),
            "onContainerSizeChange"
        );
        assert_eq!(
            runtime_search_input_changed_event_name(),
            "onSearchInputChanged"
        );
        assert_eq!(runtime_auth_context_client_id_key(), "clientId");
        assert_eq!(runtime_auth_context_app_id_key(), "appId");
        assert_eq!(runtime_auth_context_tab_id_key(), "tabId");
        assert_eq!(runtime_auth_context_app_url_key(), "appUrl");
        assert_eq!(auth_environment_dev(), "dev");
        assert_eq!(auth_environment_beta(), "beta");
        assert_eq!(auth_environment_prod(), "prod");
        assert_eq!(
            auth_environment_from_url("https://gate-actrium.actrium-dev.example".to_string()),
            "dev"
        );
        assert_eq!(
            auth_environment_from_app_url("https://gate-actrium.actrium-dev.example".to_string()),
            "prod"
        );
        assert_eq!(
            auth_environment_from_app_url(
                "https://gate-actrium.actrium-dev.example/with/app".to_string()
            ),
            "dev"
        );
        assert_eq!(auth_environment_storage_suffix("beta".to_string()), ".beta");
        assert_eq!(
            auth_account_base_url("dev".to_string()),
            "http://account-actrium.actrium-dev.example"
        );
        assert_eq!(
            auth_resource_uploader_base_url("beta".to_string()),
            "https://resource-uploader.actrium-beta.example"
        );
        assert_eq!(
            auth_access_control_path("app-123".to_string(), "user.cn".to_string()),
            "/api/access_control/app-123/user.cn"
        );
        assert_eq!(
            auth_client_app_path("app-123".to_string()),
            "/api/client/app/app-123"
        );
        assert_eq!(auth_resource_upload_token_path(), "/api/get-token");
        assert_eq!(
            auth_access_control_url_from_app_url(
                "https://gate-actrium.actrium-beta.example:9443/with/app-123".to_string(),
                "app-123".to_string(),
                "user.cn".to_string()
            )
            .as_deref(),
            Some("https://gate-actrium.actrium-beta.example/api/access_control/app-123/user.cn")
        );
        assert_eq!(
            auth_access_control_url_from_app_url(
                "not a url".to_string(),
                "app-123".to_string(),
                "user.cn".to_string()
            ),
            None
        );
        assert!(auth_is_authorized_code(0));
        assert!(!auth_is_authorized_code(10010));
        assert_eq!(auth_access_control_status(true, true, 0), "authorized");
        assert_eq!(
            auth_access_control_status(true, true, 10010),
            "not_authorized"
        );
        assert_eq!(auth_access_control_status(true, false, 0), "not_authorized");
        assert_eq!(auth_access_control_status(false, true, 0), "unknown");
        assert!(auth_api_response_success(0));
        assert!(auth_api_response_success(200));
        assert!(!auth_api_response_success(10010));
        assert!(auth_is_client_app_not_found_code(10010));
        assert!(!auth_is_client_app_not_found_code(0));
        assert!(auth_is_client_app_not_found_message(
            "App Not Found for id".to_string()
        ));
        assert!(auth_is_client_app_not_found_message(
            "\u{5e94}\u{7528}\u{4e0d}\u{5b58}\u{5728}".to_string()
        ));
        assert!(!auth_is_client_app_not_found_message(
            "network error".to_string()
        ));
        assert_eq!(runtime_login_result_event_name(), "onLoginResult");
        assert_eq!(runtime_login_result_type_key(), "type");
        assert_eq!(runtime_login_result_code_key(), "code");
        assert_eq!(runtime_login_result_id_token_key(), "id_token");
        assert_eq!(runtime_login_result_error_key(), "error");
        assert_eq!(runtime_login_result_message_key(), "message");
        assert_eq!(runtime_login_type_wechat(), "wechat");
        assert_eq!(runtime_login_type_apple(), "apple");
        assert_eq!(runtime_login_type_google(), "google");
        assert_eq!(runtime_tab_props_unified_script_key(), "unifiedScript");
        assert_eq!(
            runtime_tab_props_right_panel_default_visible_key(),
            "rightPanelDefaultVisible"
        );
        assert_eq!(runtime_tab_props_id_key(), "id");
        assert_eq!(runtime_tab_props_background_color_key(), "backgroundColor");
        assert_eq!(runtime_tab_props_reload_key_key(), "reloadKey");
        assert_eq!(runtime_tab_props_html_content_key(), "htmlContent");
        assert_eq!(runtime_root_props_tab_key(), "tab");
        assert_eq!(runtime_root_props_tabs_key(), "tabs");
        assert_eq!(runtime_root_props_single_tab_mode_key(), "singleTabMode");
        assert_eq!(runtime_root_props_current_tab_id_key(), "currentTabId");
        assert_eq!(
            runtime_root_props_is_left_panel_visible_key(),
            "isLeftPanelVisible"
        );
        assert_eq!(
            runtime_root_props_is_right_panel_visible_key(),
            "isRightPanelVisible"
        );

        let unread = runtime_tab_unread_from_fields(Some("tab-1".to_string()), Some(true))
            .expect("valid unread payload");
        assert_eq!(unread.tab_id, "tab-1");
        assert!(unread.unread);
        assert!(runtime_tab_unread_from_fields(None, Some(true)).is_none());
        assert!(runtime_tab_unread_from_fields(Some("tab-1".to_string()), None).is_none());

        let bookmark =
            runtime_tab_bookmark_status_from_fields(Some("tab-2".to_string()), Some(false))
                .expect("valid bookmark status payload");
        assert_eq!(bookmark.tab_id, "tab-2");
        assert!(!bookmark.marked);
        assert!(runtime_tab_bookmark_status_from_fields(None, Some(false)).is_none());
        assert!(runtime_tab_bookmark_status_from_fields(Some("tab-2".to_string()), None).is_none());

        let bookmark_event = runtime_tab_bookmark_event("tab-3".to_string(), true);
        assert_eq!(bookmark_event.tab_id, "tab-3");
        assert!(bookmark_event.is_bookmarked);

        let fullscreen = runtime_tab_fullscreen_event("tab-4".to_string());
        assert_eq!(fullscreen.tab_id, "tab-4");

        let panel = runtime_extension_panel_visible_event("tab-5".to_string(), false);
        assert_eq!(panel.tab_id, "tab-5");
        assert!(!panel.visible);

        let size = runtime_container_size_change_event(1000, 800);
        assert_eq!(size.container_width, 1000);
        assert_eq!(size.container_height, 800);
    }

    #[test]
    fn ffi_actr_bridge_contract_preserves_android_and_rn_wire_names() {
        let contract = actr_bridge_contract();

        assert_eq!(contract.module_name, "ActrBridge");
        assert_eq!(contract.stream_event_name, "ActrStreamMessage");
        assert_eq!(contract.status_connected, "connected");
        assert_eq!(contract.stream_type_text, "text");
        assert_eq!(contract.stream_type_voice, "voice");
        assert_eq!(contract.stream_status_ok, 0);
        assert_eq!(contract.stream_status_error, -1);
        assert_eq!(contract.stream_metadata_eos_key, "eos");
        assert_eq!(contract.stream_metadata_aos_key, "aos");
        assert_eq!(contract.stream_metadata_terminal_value, "true");
        assert_eq!(
            contract.ask_service_prompt_route_key,
            "ask.AskService.Prompt"
        );
        assert_eq!(
            contract.ask_service_attach_route_key,
            "ask.AskService.Attach"
        );
        assert_eq!(
            contract.ask_local_service_send_text_route_key,
            "actrium.AskLocalService.SendText"
        );
        assert_eq!(
            contract.ask_local_service_start_send_voice_route_key,
            "actrium.AskLocalService.StartSendVoice"
        );
        assert_eq!(
            contract.ask_local_service_send_voice_chunk_route_key,
            "actrium.AskLocalService.SendVoiceChunk"
        );
        assert_eq!(contract.ios_ask_service_prompt_timeout_ms, 20_000);
        assert_eq!(contract.android_ask_service_prompt_timeout_ms, 300_000);
        assert_eq!(contract.android_ask_service_attach_timeout_ms, 30_000);
        assert_eq!(contract.android_ask_local_service_rpc_timeout_ms, 30_000);
        assert_eq!(contract.error_invalid_input, "INVALID_INPUT");
        assert_eq!(contract.error_prompt_request, "USR_PROMPT_REQUEST_ERROR");
        assert_eq!(contract.error_not_connected, "NOT_CONNECTED");
        assert_eq!(contract.key_tab_id, "tabId");
        assert_eq!(contract.key_actr_type, "actrType");
        assert_eq!(contract.key_path, "path");
        assert_eq!(contract.key_message_id, "messageId");
        assert_eq!(contract.key_stream_id, "streamId");
        assert_eq!(contract.key_stream_id_upper, "streamID");
        assert_eq!(contract.key_text_response_stream_id, "textResponseStreamId");
        assert_eq!(
            contract.key_voice_response_stream_id,
            "voiceResponseStreamId"
        );
        assert_eq!(contract.key_attachment_id, "attachmentId");
        assert_eq!(contract.key_checksum, "checksum");
        assert_eq!(contract.key_checksum_algorithm, "checksumAlgorithm");
        assert_eq!(contract.key_size_bytes, "sizeBytes");
        assert_eq!(contract.key_result_stream_id, "resultStreamId");
        assert_eq!(contract.key_status_code, "statusCode");
        assert_eq!(contract.key_error_message, "errorMessage");
        assert_eq!(contract.key_timestamp_ms, "timestampMs");
    }

    #[test]
    fn ffi_tts_bridge_contract_preserves_ios_and_rn_wire_names() {
        let contract = tts_bridge_contract();

        assert_eq!(contract.module_name, "TTSModule");
        assert_eq!(contract.event_start, "onTTSStart");
        assert_eq!(contract.event_pause, "onTTSPause");
        assert_eq!(contract.event_resume, "onTTSResume");
        assert_eq!(contract.event_finish, "onTTSFinish");
        assert_eq!(contract.event_error, "onTTSError");
        assert_eq!(contract.key_rate, "rate");
        assert_eq!(contract.key_pitch_multiplier, "pitchMultiplier");
        assert_eq!(contract.key_volume, "volume");
        assert_eq!(contract.key_language, "language");
        assert_eq!(contract.key_voice_identifier, "voiceIdentifier");
        assert_eq!(contract.key_cancelled, "cancelled");
        assert_eq!(contract.key_message, "message");
    }

    #[test]
    fn ffi_email_bridge_contract_preserves_android_and_rn_wire_names() {
        let contract = email_bridge_contract();

        assert_eq!(contract.module_name, "EmailModule");
        assert_eq!(contract.method_compose_email, "composeEmail");
        assert_eq!(contract.uri_scheme_mailto, "mailto:");
        assert_eq!(
            contract.error_invalid_recipients,
            "EMAIL_INVALID_RECIPIENTS"
        );
        assert_eq!(contract.error_open_failed, "EMAIL_OPEN_FAILED");
    }

    #[test]
    fn ffi_user_info_bridge_contract_preserves_native_and_rn_wire_names() {
        let contract = user_info_bridge_contract();

        assert_eq!(contract.module_name, "UserInfoModule");
        assert_eq!(contract.method_get_current_user_info, "getCurrentUserInfo");
        assert_eq!(contract.method_login_with_type, "loginWithType");
        assert_eq!(contract.event_user_info_changed, "onUserInfoChanged");
        assert_eq!(contract.event_login_status_changed, "onLoginStatusChanged");
        assert_eq!(contract.event_user_logout, "onUserLogout");
        assert_eq!(contract.key_id, "id");
        assert_eq!(contract.key_login_api_url, "loginApiUrl");
        assert_eq!(contract.key_user_info, "userInfo");
        assert_eq!(contract.key_user_identity, "userIdentity");
        assert_eq!(contract.key_session_token, "sessionToken");
        assert_eq!(contract.key_created_at, "createdAt");
        assert_eq!(contract.key_updated_at, "updatedAt");
        assert_eq!(contract.key_request_context, "requestContext");
        assert_eq!(contract.key_is_logged_in, "isLoggedIn");
    }

    #[test]
    fn ffi_parse_actr_type_returns_sdk_parts() {
        let actr_type = parse_actr_type(" actrium/app_server@1.0.0 ".to_string()).unwrap();

        assert_eq!(actr_type.publisher, "actrium");
        assert_eq!(actr_type.name, "app_server");
        assert_eq!(actr_type.version, "1.0.0");
    }

    #[test]
    fn ffi_parse_actr_type_rejects_invalid_wire_values() {
        let error = parse_actr_type("actrium+server".to_string()).unwrap_err();

        assert!(matches!(
            error,
            CoreError::InvalidActrType(raw) if raw == "actrium+server"
        ));
    }

    #[test]
    fn ffi_runtime_tab_from_active_tab_uses_runtime_defaults() {
        let tab = runtime_tab_from_active_tab(ActiveTabInfo {
            id: "tab-1".to_string(),
            name: "Demo".to_string(),
            icon: "ignored.png".to_string(),
            screenshot: "ignored.png".to_string(),
            has_unread: true,
            url: "https://example.test".to_string(),
            is_marked: true,
            panel_visible: true,
            status: "dead".to_string(),
        });

        assert_eq!(tab.id, "tab-1");
        assert_eq!(tab.title, "Demo");
        assert_eq!(tab.unified_script, "");
        assert!(!tab.right_panel_default_visible);
        assert_eq!(tab.background_color, "#FFFFFF");
        assert_eq!(tab.reload_key, 0);
        assert_eq!(tab.html_content, "");
    }

    #[test]
    fn ffi_runtime_root_props_from_active_tabs_preserves_android_contract() {
        let props = runtime_root_props_from_active_tabs(
            ActiveTabInfo {
                id: "tab-1".to_string(),
                name: "Current".to_string(),
                icon: "".to_string(),
                screenshot: "".to_string(),
                has_unread: false,
                url: "https://example.test/app".to_string(),
                is_marked: false,
                panel_visible: false,
                status: "alive".to_string(),
            },
            vec![
                ActiveTabInfo {
                    id: "tab-1".to_string(),
                    name: "Current".to_string(),
                    icon: "".to_string(),
                    screenshot: "".to_string(),
                    has_unread: false,
                    url: "https://example.test/app".to_string(),
                    is_marked: false,
                    panel_visible: false,
                    status: "alive".to_string(),
                },
                ActiveTabInfo {
                    id: "tab-2".to_string(),
                    name: "Other".to_string(),
                    icon: "".to_string(),
                    screenshot: "".to_string(),
                    has_unread: false,
                    url: "".to_string(),
                    is_marked: false,
                    panel_visible: false,
                    status: "alive".to_string(),
                },
            ],
            800,
            1000,
        );

        assert_eq!(props.current_tab_id, "tab-1");
        assert_eq!(props.tab.title, "Current");
        assert_eq!(props.tabs.len(), 2);
        assert!(props.single_tab_mode);
        assert!(!props.is_left_panel_visible);
        assert!(!props.is_right_panel_visible);
        assert_eq!(props.container_height, 800);
        assert_eq!(props.container_width, 1000);
        assert_eq!(props.app_url.as_deref(), Some("https://example.test/app"));
    }

    #[test]
    fn ffi_runtime_root_props_from_runtime_tabs_can_omit_app_url() {
        let tab = RuntimeTabInfo {
            unified_script: "script".to_string(),
            right_panel_default_visible: true,
            id: "app-1".to_string(),
            background_color: "#111111".to_string(),
            reload_key: 2,
            html_content: "<p>Hello</p>".to_string(),
            title: "App".to_string(),
        };

        let props = runtime_root_props_from_runtime_tabs(
            tab.clone(),
            vec![tab],
            true,
            false,
            640,
            480,
            None,
        );

        assert_eq!(props.current_tab_id, "app-1");
        assert_eq!(props.tab.reload_key, 2);
        assert!(props.is_left_panel_visible);
        assert!(!props.is_right_panel_visible);
        assert_eq!(props.app_url, None);
    }

    #[test]
    fn ffi_runtime_system_root_props_preserves_android_bundle_shape() {
        let props = runtime_system_root_props("settings".to_string()).unwrap();

        assert_eq!(props.tab.system_app_type, "settings");
        assert!(props.single_tab_mode);
    }

    #[test]
    fn ffi_runtime_system_root_props_normalizes_known_aliases() {
        let props = runtime_system_root_props("blank".to_string()).unwrap();

        assert_eq!(props.tab.system_app_type, "startPage");
        assert!(props.single_tab_mode);
    }

    #[test]
    fn ffi_runtime_system_root_props_rejects_unknown_type() {
        let error = runtime_system_root_props("missing".to_string()).unwrap_err();

        assert!(matches!(error, CoreError::UnknownSystemAppType(kind) if kind == "missing"));
    }

    #[test]
    fn ffi_integrity_plan_normalizes_manifest_integrity() {
        let plan = create_actr_integrity_plan(
            r##"
                format = "actr-package/2"
                [actr]
                publisher = "demo"
                name = "app"
                version = "1.0.0"
                [workload]
                profile = "keel.guest/1"
                entry = "dist/main.js"
                [workload.keel]
                runtime = "js"
                guest-api = "keel.guest/1"
                [host]
                profile = "actr.host/1"
                api = "^1"
                [signature]
                algorithm = "ed25519"
                key-id = "publisher-test"
                [[files]]
                path = "dist/main.js"
                role = "workload"
                media-type = "text/javascript"
                size = 1
                sha256 = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
            "##
            .to_string(),
        )
        .unwrap()
        .unwrap();

        assert_eq!(plan.algorithm, "sha256");
        assert_eq!(plan.files.len(), 1);
        assert_eq!(plan.files[0].path, "dist/main.js");
        assert_eq!(
            plan.files[0].expected_hash,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
    }

    #[test]
    fn ffi_integrity_plan_rejects_unsafe_paths() {
        let error = create_actr_integrity_plan(
            r##"
                format = "actr-package/2"
                [actr]
                publisher = "demo"
                name = "app"
                version = "1.0.0"
                [workload]
                profile = "keel.guest/1"
                entry = "../secret"
                [workload.keel]
                runtime = "js"
                guest-api = "keel.guest/1"
                [host]
                profile = "actr.host/1"
                api = "^1"
                [signature]
                algorithm = "ed25519"
                key-id = "publisher-test"
                [[files]]
                path = "../secret"
                role = "workload"
                media-type = "text/javascript"
                size = 1
                sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            "##
            .to_string(),
        )
        .unwrap_err();

        assert!(matches!(error, CoreError::InvalidJson(message) if message.contains("../secret")));
    }

    #[test]
    fn ffi_integrity_helpers_match_core_rules() {
        assert_eq!(
            normalize_integrity_algorithm("SHA-256".to_string()).as_deref(),
            Some("sha256")
        );
        assert_eq!(
            normalize_integrity_path("/assets/icon.png".to_string()).as_deref(),
            Some("assets/icon.png")
        );
        assert_eq!(
            normalize_sha256_hex(
                "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string()
            )
            .as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }

    #[test]
    fn accepts_front_rollback_only_as_a_new_profile_revision() {
        use actr_protocol::app_profile::sign_document;
        use base64::Engine as _;
        use serde_json::{Value, json};

        let key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let public =
            base64::engine::general_purpose::STANDARD.encode(key.verifying_key().as_bytes());
        let mut keys = json!({"sequence": 1, "keys": [{
            "id": "realm-test", "algorithm": "Ed25519", "status": "active", "public_key": public,
        }]});
        sign_document(&mut keys, "realm-test", &key);
        let vectors: Value = serde_json::from_str(include_str!(
            "../../../contracts/actr/test-vectors/app-profile.json"
        ))
        .unwrap();
        let mut first = vectors["profiles"]["active"]["document"].clone();
        first["sequence"] = json!(1);
        sign_document(&mut first, "realm-test", &key);
        let realm = first["app"]["name"].as_str().unwrap().to_owned();
        let accept = |document: &Value, state| {
            accept_app_profile_update(
                document.to_string(),
                realm.clone(),
                keys.to_string(),
                state,
                None,
                None,
            )
        };
        let old = accept(&first, None).unwrap();
        let replacement = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
        let replacement_public = base64::engine::general_purpose::STANDARD
            .encode(replacement.verifying_key().as_bytes());
        let mut replacement_keys = json!({"sequence": 2, "keys": [{
            "id": "replacement", "algorithm": "Ed25519", "status": "active", "public_key": replacement_public,
        }]});
        sign_document(&mut replacement_keys, "replacement", &replacement);
        let mut rotated = first.clone();
        rotated["sequence"] = json!(2);
        sign_document(&mut rotated, "replacement", &replacement);
        let result = accept_app_profile_update(
            rotated.to_string(),
            realm.clone(),
            replacement_keys.to_string(),
            Some(old.state_json.clone()),
            None,
            None,
        );
        assert!(
            matches!(result, Err(CoreError::AppProfileInvalid(message)) if message.contains("no longer verifiable"))
        );

        let mut second = first.clone();
        second["sequence"] = json!(2);
        second["packages"]["ui"]["type"] = json!("acme.com/notes-ui@2.0.0");
        second["packages"]["ui"]["sha256"] = json!("ac".repeat(32));
        sign_document(&mut second, "realm-test", &key);
        let new = accept(&second, Some(old.state_json)).unwrap();
        assert_ne!(old.front_selection_key, new.front_selection_key);
        assert_eq!(old.service_selection_key, new.service_selection_key);
        assert!(accept(&first, Some(new.state_json.clone())).is_err());

        first["sequence"] = json!(3);
        sign_document(&mut first, "realm-test", &key);
        let rollback = accept(&first, Some(new.state_json.clone())).unwrap();
        assert_eq!(rollback.profile.unwrap().sequence, 3);
        assert_eq!(rollback.front_selection_key, old.front_selection_key);
        assert_eq!(rollback.service_selection_key, old.service_selection_key);

        // The old type is pinned even though it was absent in revision 2.
        first["packages"]["ui"]["sha256"] = json!("ff".repeat(32));
        sign_document(&mut first, "realm-test", &key);
        assert!(accept(&first, Some(new.state_json)).is_err());
    }

    #[test]
    fn realm_profile_recovers_only_revoked_snapshots_under_a_pinned_authority() {
        use actr_protocol::app_profile::sign_document;
        use base64::Engine as _;
        use serde_json::{Value, json};

        let retained = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
        let removed = ed25519_dalek::SigningKey::from_bytes(&[6; 32]);
        let entry = |id: &str, key: &ed25519_dalek::SigningKey| {
            let public =
                base64::engine::general_purpose::STANDARD.encode(key.verifying_key().as_bytes());
            json!({"id": id, "algorithm": "Ed25519", "status": "active", "public_key": public})
        };
        let mut original_keys = json!({"sequence": 1, "keys": [
            entry("retained", &retained), entry("removed", &removed)
        ]});
        sign_document(&mut original_keys, "retained", &retained);
        let (_, KeyPinOutcome::Accepted(original_pins)) =
            RealmSigningKeys::accept(&original_keys, None).unwrap()
        else {
            panic!("the initial authority must be accepted")
        };
        let vectors: Value = serde_json::from_str(include_str!(
            "../../../contracts/actr/test-vectors/app-profile.json"
        ))
        .unwrap();
        let mut profile = vectors["profiles"]["active"]["document"].clone();
        let realm = profile["app"]["name"].as_str().unwrap().to_owned();
        let accept = |document: &Value, keys: &Value, pins: &KeyPins, state| {
            accept_app_profile_update(
                document.to_string(),
                realm.clone(),
                keys.to_string(),
                state,
                Some(serde_json::to_string(pins).unwrap()),
                None,
            )
        };
        profile["sequence"] = json!(7);
        sign_document(&mut profile, "retained", &retained);
        let installed = profile.to_string();
        let baseline = accept(&profile, &original_keys, &original_pins, None).unwrap();

        profile["sequence"] = json!(99);
        sign_document(&mut profile, "removed", &removed);
        let latest = accept(
            &profile,
            &original_keys,
            &original_pins,
            Some(baseline.state_json),
        )
        .unwrap();
        let mut rotated_keys = json!({"sequence": 2, "keys": [entry("retained", &retained)]});
        sign_document(&mut rotated_keys, "retained", &retained);
        let (_, KeyPinOutcome::Accepted(rotated_pins)) =
            RealmSigningKeys::accept(&rotated_keys, Some(&original_pins)).unwrap()
        else {
            panic!("the retained authority must be accepted")
        };

        profile["sequence"] = json!(6);
        sign_document(&mut profile, "retained", &retained);
        assert!(
            accept(
                &profile,
                &rotated_keys,
                &rotated_pins,
                Some(latest.state_json.clone())
            )
            .is_err()
        );
        let mut legacy_state: Value = serde_json::from_str(&latest.state_json).unwrap();
        legacy_state.as_object_mut().unwrap().remove("history");
        let first = accept(
            &profile,
            &rotated_keys,
            &rotated_pins,
            Some(legacy_state.to_string()),
        )
        .unwrap();
        assert_eq!(first.profile.unwrap().sequence, 6);
        assert!(
            accept_app_profile_update(
                profile.to_string(),
                realm.clone(),
                rotated_keys.to_string(),
                Some(legacy_state.to_string()),
                Some(serde_json::to_string(&rotated_pins).unwrap()),
                Some(installed),
            )
            .is_err()
        );

        profile["sequence"] = json!(8);
        sign_document(&mut profile, "retained", &retained);
        assert!(
            accept(
                &profile,
                &rotated_keys,
                &original_pins,
                Some(latest.state_json.clone())
            )
            .is_err()
        );
        legacy_state["document"] = json!("{\"signature\":{\"key_id\":\"removed\"}}");
        assert!(
            accept(
                &profile,
                &rotated_keys,
                &rotated_pins,
                Some(legacy_state.to_string())
            )
            .is_err()
        );
        let restored = accept(
            &profile,
            &rotated_keys,
            &rotated_pins,
            Some(latest.state_json),
        )
        .unwrap();
        assert_eq!(restored.profile.unwrap().sequence, 8);
    }

    #[test]
    fn ffi_stable_content_fingerprint_matches_sha256_prefix_contract() {
        assert_eq!(
            stable_content_fingerprint("unified-app.js".to_string()),
            "b1a55027d4e0bb5d"
        );
        assert_eq!(stable_content_fingerprint("".to_string()).len(), 16);
    }
    #[test]
    fn ffi_profile_exports_complete_selection_and_front_checks_selected_type() {
        use base64::Engine as _;
        use serde_json::json;
        let key = SigningKey::from_bytes(&rand::random());
        let public = key.verifying_key().to_bytes().to_vec();
        let mut manifest = ActrPackageManifest::from_toml(FFI_TEST_MANIFEST).unwrap();
        manifest.actr.publisher = "demo.example".into();
        manifest.dependencies.insert(
            "service".into(),
            actr_pack::ActrDependency {
                actr: "demo.example/service".into(),
                version: "=1.0.0".into(),
                contract: None,
                required: true,
            },
        );
        let archive = actr_pack::pack_actr_package(&actr_pack::ActrPackOptions {
            manifest,
            signing_key: key.clone(),
            payloads: BTreeMap::from([
                (
                    "workload/guest.js".into(),
                    b"globalThis.echo = true;".to_vec(),
                ),
                ("ui/capability-manifest.json".into(), b"{}".to_vec()),
            ]),
        })
        .unwrap();
        let mut document: serde_json::Value = serde_json::from_str(include_str!(
            "../../../contracts/actr/test-vectors/app-profile.json"
        ))
        .unwrap();
        document = document["profiles"]["active"]["document"].clone();
        document["packages"]["notes"]["type"] = json!("demo.example/service@1.0.0");
        document["packages"]["ui"]["type"] = json!("demo.example/app@1.0.0");
        document["packages"]["ui"]["sha256"] = json!(hex_digest(&archive));
        document["packages"]["ui"]["dependencies"] = json!({"service":"notes"});
        document["packages"]["extra"] = document["packages"]["notes"].clone();
        actr_protocol::app_profile::sign_document(&mut document, "realm-test", &key);
        let mut keys = json!({"sequence":1,"keys":[{"id":"realm-test","algorithm":"Ed25519","status":"active","public_key":base64::engine::general_purpose::STANDARD.encode(&public)}]});
        actr_protocol::app_profile::sign_document(&mut keys, "realm-test", &key);
        let profile = accept_app_profile(
            document.to_string(),
            document["app"]["name"].as_str().unwrap().into(),
            keys.to_string(),
        )
        .unwrap();
        assert_eq!(profile.application_template_id, "notes");
        assert_eq!(profile.packages.len(), 3);
        assert_eq!(profile.primary_package, "notes");
        let front = profile
            .packages
            .iter()
            .find(|entry| entry.reference == "ui")
            .unwrap();
        assert_eq!(front.dependencies[0].target_package, "notes");
        verify_realm_front_package(archive.clone(), public.clone(), profile.clone()).unwrap();
        let mut wrong = profile.clone();
        wrong
            .packages
            .iter_mut()
            .find(|entry| entry.reference == "notes")
            .unwrap()
            .actr_type = "demo.example/service@2.0.0".into();
        assert!(
            verify_realm_front_package(archive.clone(), public.clone(), wrong)
                .unwrap_err()
                .to_string()
                .contains("demo.example/service@2.0.0 is selected")
        );
        let mut changed = archive;
        changed.push(0);
        assert!(
            verify_realm_front_package(changed, public, profile)
                .unwrap_err()
                .to_string()
                .contains("digest")
        );
    }

    #[test]
    fn ffi_local_front_verification_and_optional_service_pairing() {
        use actr_pack::{ActrDependency, ActrPackOptions, PackageFileEntry};
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use serde_json::json;

        let key = SigningKey::from_bytes(&rand::random());
        let public = key.verifying_key().to_bytes();
        let public_bytes = public.to_vec();
        let service_proto = b"syntax = \"proto3\"; package echo; service Echo {}";
        let front_proto = b"syntax = \"proto3\"; package ui; service Front {}";
        let service_path = "contracts/service.proto";
        let front_path = "contracts/front.proto";
        let contract = |path: &str| PackageFileEntry {
            path: path.into(),
            role: "contract".into(),
            media_type: "text/plain".into(),
            size: 0,
            sha256: "0".repeat(64),
        };
        let dependency = |actr: &str, path: &str| ActrDependency {
            actr: actr.into(),
            version: "=1.0.0".into(),
            contract: Some(path.into()),
            required: true,
        };
        let pack = |manifest, payloads| {
            actr_pack::pack_actr_package(&ActrPackOptions {
                manifest,
                payloads,
                signing_key: key.clone(),
            })
            .unwrap()
        };

        let mut front = ActrPackageManifest::from_toml(FFI_TEST_MANIFEST).unwrap();
        front.actr.publisher = "demo.example".into();
        front.actr.name = "front".into();
        front.actr.version = "1.0.0".into();
        front
            .files
            .extend([contract(service_path), contract(front_path)]);
        front.dependencies.insert(
            "service".into(),
            dependency("demo.example/service", service_path),
        );
        let front_archive = pack(
            front,
            BTreeMap::from([
                (
                    "workload/guest.js".into(),
                    b"globalThis.echo = true;".to_vec(),
                ),
                ("ui/capability-manifest.json".into(), b"{}".to_vec()),
                (service_path.into(), service_proto.to_vec()),
                (front_path.into(), front_proto.to_vec()),
            ]),
        );

        let mut service = ActrPackageManifest::from_toml(include_str!(
            "../../actr-pack/tests/fixtures/registration-v2.toml"
        ))
        .unwrap();
        service.actr.publisher = "demo.example".into();
        service.actr.name = "service".into();
        service.workload.rpc_contract = Some(service_path.into());
        service
            .files
            .extend([contract(service_path), contract(front_path)]);
        service.dependencies.insert(
            "frontend".into(),
            dependency("demo.example/front", front_path),
        );
        let service_archive = |front_expectation: &[u8]| {
            pack(
                service.clone(),
                BTreeMap::from([
                    ("workload/echo.wasm".into(), b"\0asm\x0d\0\x01\0".to_vec()),
                    (service_path.into(), service_proto.to_vec()),
                    (front_path.into(), front_expectation.to_vec()),
                ]),
            )
        };

        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../contracts/actr/test-vectors/app-profile.json"
        ))
        .unwrap();
        let mut keys = json!({
            "sequence":1,
            "keys":[{"id":"realm-test","algorithm":"Ed25519","status":"active","public_key":STANDARD.encode(public)}]
        });
        actr_protocol::app_profile::sign_document(&mut keys, "realm-test", &key);
        let profile_for = |service_digest: String| {
            let mut document = vectors["profiles"]["active"]["document"].clone();
            document["packages"]["notes"] = json!({
                "type":"demo.example/service@1.0.0",
                "href":"https://demo.example/service.actr",
                "sha256":service_digest,
                "dependencies":{"frontend":"ui"}
            });
            document["packages"]["ui"] = json!({
                "type":"demo.example/front@1.0.0",
                "href":"/Users/example/front.actr",
                "local_path":{"signing_key_id":actr_pack::compute_key_id(&public),"allow_rebuild":true},
                "dependencies":{"service":"notes"}
            });
            actr_protocol::app_profile::sign_document(&mut document, "realm-test", &key);
            accept_app_profile(
                document.to_string(),
                document["app"]["name"].as_str().unwrap().into(),
                keys.to_string(),
            )
            .unwrap()
        };
        let mut local_profile = profile_for("0".repeat(64));
        let verified = verify_realm_front_package(
            front_archive.clone(),
            public_bytes.clone(),
            local_profile.clone(),
        )
        .unwrap();
        assert_eq!(verified.workload_bytes, b"globalThis.echo = true;");
        let local = local_profile
            .packages
            .iter_mut()
            .find_map(|package| package.local_path.as_mut())
            .unwrap();
        local.signing_key_id = "actr-pub-0000000000000000".into();
        assert!(
            verify_realm_front_package(front_archive.clone(), public_bytes.clone(), local_profile)
                .unwrap_err()
                .to_string()
                .contains("Front signing key differs")
        );

        let verify = |service_bytes: Vec<u8>| {
            verify_local_realm_front_package(
                front_archive.clone(),
                public_bytes.clone(),
                profile_for(hex_digest(&service_bytes)),
                service_bytes,
                vec![public_bytes.clone()],
            )
        };

        assert_eq!(
            verify(service_archive(front_proto))
                .unwrap()
                .service_public_key,
            public_bytes
        );
        let error = verify(service_archive(
            b"syntax = \"proto3\"; package other; service Front {}",
        ))
        .err()
        .expect("the signed incoming contract differs from the Front export");
        assert!(
            error
                .to_string()
                .contains("notes.frontend -> ui: The RPC definitions do not match."),
            "{error}"
        );
    }
}
