use crate::core::{
    AvailabilityStatus, HealthStatus, ProtoFile, ServiceDetails, ServiceDiscovery, ServiceFilter,
    ServiceInfo,
};
use actr_hyper::IssuerClient;
use actr_protocol::{
    AIdCredential, ActrId, ActrToSignaling, ActrType, DiscoveryRequest, ErrorResponse,
    GetServiceSpecRequest, IdentityClaims, RegisterAuthMode, RegisterRequest,
    SIGNALING_ENVELOPE_VERSION, SignalingEnvelope,
    actr_key_proof::{ActrKeyProofOperation, sign_actr_key_proof, verify_actr_key_proof},
    actr_to_signaling, discovery_response, get_service_spec_response, register_response,
    signaling_envelope, signaling_to_actr,
};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use base64::Engine as _;
use ed25519_dalek::SigningKey;
use futures_util::{SinkExt, StreamExt};
use prost::Message;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tokio::{
    sync::Mutex,
    time::{Duration, sleep},
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message as WsMessage, client::IntoClientRequest},
};
use url::Url;

type SignalingSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct SignalingState {
    socket: SignalingSocket,
    actr_id: ActrId,
    credential: AIdCredential,
}

/// Discovery context for CLI service discovery operations
///
/// This contains the minimal information needed for CLI to perform service discovery,
/// separate from runtime configuration (actr.toml).
#[derive(Debug, Clone)]
pub struct DiscoveryContext {
    /// Package actr type (from manifest.toml)
    pub package_actr_type: ActrType,

    /// Signaling server URL
    pub signaling_url: Url,

    /// Issuer endpoint URL
    pub issuer_endpoint: String,

    /// Realm name for temporary actr registration
    pub realm: Option<String>,

    /// Realm client key file (`actr realm join`) that signs the temporary
    /// actr's registration
    pub realm_client_key: Option<std::path::PathBuf>,
}

pub struct NetworkServiceDiscovery {
    context: DiscoveryContext,
    state: Mutex<Option<SignalingState>>,
}

#[derive(Serialize, Deserialize)]
struct ActrKeyFile {
    identity: String,
    public_key: String,
    private_key: String,
}

fn actr_key_identity(realm: &str, actr_type: &ActrType) -> String {
    format!(
        "actr-cli.service-discovery\0{realm}\0{}\0{}\0{}",
        actr_type.publisher, actr_type.name, actr_type.version
    )
}

fn actr_key_path(storage_root: &Path, identity: &str) -> PathBuf {
    storage_root.join(format!(
        "{}.json",
        hex::encode(Sha256::digest(identity.as_bytes()))
    ))
}

fn load_actr_key(path: &Path, identity: &str) -> Result<SigningKey> {
    let text = actr_protocol::realm_membership::read_private_key_file(path, "CLI Actr key")
        .map_err(anyhow::Error::msg)?;
    let file: ActrKeyFile = serde_json::from_str(&text)
        .with_context(|| format!("Invalid CLI Actr key file: {}", path.display()))?;
    let private = base64::engine::general_purpose::STANDARD
        .decode(&file.private_key)
        .context("Invalid CLI Actr private key encoding")?;
    let private: [u8; 32] = private
        .try_into()
        .map_err(|_| anyhow!("CLI Actr private key must be 32 bytes"))?;
    let key = SigningKey::from_bytes(&private);
    if file.identity != identity
        || file.public_key
            != base64::engine::general_purpose::STANDARD.encode(key.verifying_key().to_bytes())
    {
        anyhow::bail!(
            "CLI Actr key identity or public key mismatch: {}",
            path.display()
        );
    }
    Ok(key)
}

fn create_actr_key(path: &Path, identity: &str) -> Result<SigningKey> {
    use std::io::Write as _;

    let key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut rand::rngs::OsRng));
    let file = ActrKeyFile {
        identity: identity.to_string(),
        public_key: base64::engine::general_purpose::STANDARD
            .encode(key.verifying_key().to_bytes()),
        private_key: base64::engine::general_purpose::STANDARD.encode(key.to_bytes()),
    };
    let bytes = serde_json::to_vec(&file).context("Failed to encode CLI Actr key")?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(all(unix, not(any(target_os = "android", target_os = "ios"))))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut output = options
        .open(path)
        .with_context(|| format!("Failed to create CLI Actr key: {}", path.display()))?;
    output
        .write_all(&bytes)
        .and_then(|_| output.sync_all())
        .with_context(|| format!("Failed to persist CLI Actr key: {}", path.display()))?;
    Ok(key)
}

fn load_or_create_actr_key(
    storage_root: &Path,
    realm: &str,
    actr_type: &ActrType,
) -> Result<SigningKey> {
    let identity = actr_key_identity(realm, actr_type);
    std::fs::create_dir_all(storage_root).with_context(|| {
        format!(
            "Failed to create CLI Actr key directory: {}",
            storage_root.display()
        )
    })?;
    let path = actr_key_path(storage_root, &identity);
    if path.exists() {
        return load_actr_key(&path, &identity);
    }
    match create_actr_key(&path, &identity) {
        Ok(key) => Ok(key),
        Err(_) if path.exists() => load_actr_key(&path, &identity),
        Err(error) => Err(error),
    }
}

fn default_actr_key_root() -> Result<PathBuf> {
    Ok(dirs::home_dir()
        .context("Unable to determine home directory for CLI Actr key storage")?
        .join(".actr")
        .join("actr-keys")
        .join("service-discovery"))
}

fn verify_credential_actr_key(credential: &AIdCredential, actr_key: &SigningKey) -> Result<()> {
    let claims = IdentityClaims::decode(credential.claims.as_ref())
        .context("Issuer returned malformed Actr identity claims")?;
    let expected = actr_key.verifying_key();
    if claims.actr_public_key.as_deref() != Some(expected.as_bytes().as_slice()) {
        anyhow::bail!("Issuer credential is not bound to the persistent CLI Actr key");
    }
    Ok(())
}

impl NetworkServiceDiscovery {
    const LOOKUP_RETRY_ATTEMPTS: usize = 45;
    const LOOKUP_RETRY_DELAY: Duration = Duration::from_secs(2);

    pub fn new(context: DiscoveryContext) -> Self {
        Self {
            context,
            state: Mutex::new(None),
        }
    }

    fn format_actr_type(actr_type: &ActrType) -> String {
        actr_type.to_string_repr()
    }

    async fn ensure_connected(&self) -> Result<()> {
        let mut state_guard = self.state.lock().await;
        if state_guard.is_some() {
            return Ok(());
        }

        let state = self.connect_and_register().await?;
        *state_guard = Some(state);
        Ok(())
    }

    // TODO: add filter support
    async fn discover_entries(
        &self,
        _filter: Option<&ServiceFilter>,
    ) -> Result<Vec<discovery_response::TypeEntry>> {
        self.ensure_connected().await?;
        let mut state_guard = self.state.lock().await;
        let state = state_guard
            .as_mut()
            .context("Signaling state not initialized")?;

        // TODO: add filter support
        let request = DiscoveryRequest {
            publisher: None,
            limit: None,
        };
        let payload = actr_to_signaling::Payload::DiscoveryRequest(request);
        let envelope =
            Self::build_envelope(signaling_envelope::Flow::ActrToServer(ActrToSignaling {
                source: state.actr_id.clone(),
                credential: state.credential.clone(),
                payload: Some(payload),
            }))?;

        let result = match Self::send_envelope(&mut state.socket, envelope).await {
            Ok(()) => loop {
                let envelope = Self::read_envelope(&mut state.socket).await?;
                match envelope.flow {
                    Some(signaling_envelope::Flow::ServerToActr(server)) => match server.payload {
                        Some(signaling_to_actr::Payload::DiscoveryResponse(response)) => {
                            break Self::handle_discovery_response(response);
                        }
                        Some(signaling_to_actr::Payload::Error(error)) => {
                            break Err(Self::as_error("Discovery failed", &error));
                        }
                        _ => {}
                    },
                    Some(signaling_envelope::Flow::EnvelopeError(error)) => {
                        break Err(Self::as_error("Discovery failed", &error));
                    }
                    _ => {}
                }
            },
            Err(err) => Err(err),
        };
        if result.is_err() {
            *state_guard = None;
        }
        result
    }

    fn handle_discovery_response(
        response: actr_protocol::DiscoveryResponse,
    ) -> Result<Vec<discovery_response::TypeEntry>> {
        match response.result {
            Some(discovery_response::Result::Success(success)) => Ok(success.entries),
            Some(discovery_response::Result::Error(error)) => {
                Err(Self::as_error("Discovery failed", &error))
            }
            None => Err(anyhow!("Discovery response is missing result")),
        }
    }

    async fn connect_and_register(&self) -> Result<SignalingState> {
        let realm = self.required_realm()?;
        let client_key = self.required_client_key(realm)?;
        let actr_key = load_or_create_actr_key(
            &default_actr_key_root()?,
            realm,
            &self.context.package_actr_type,
        )?;
        let register_request = self.build_linked_register_request(realm, &actr_key)?;

        let issuer_client =
            IssuerClient::new(&self.context.issuer_endpoint).with_client_key(client_key);

        let register_response = issuer_client
            .register_linked(register_request)
            .await
            .map_err(|err| anyhow!("Issuer HTTP registration failed: {err}"))?;

        let (actr_id, credential) = match register_response.result {
            Some(register_response::Result::Success(success)) => {
                (success.actr_id, success.credential)
            }
            Some(register_response::Result::Error(error)) => {
                return Err(Self::as_error("Issuer registration failed", &error));
            }
            None => return Err(anyhow!("Issuer registration response is missing result")),
        };
        verify_credential_actr_key(&credential, &actr_key)?;

        let signaling_request = Self::build_signaling_request_with_identity(
            &self.context.signaling_url,
            &actr_id,
            &credential,
        )?;
        if self.context.signaling_url.scheme() == "wss" {
            // Ring and AWS-LC can both be enabled by the dependency graph.
            // Keep an application-selected provider, or select the TLS default.
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        }
        let (socket, _) = connect_async(signaling_request).await.with_context(|| {
            format!(
                "Failed to connect to signaling: {}",
                self.context.signaling_url
            )
        })?;

        Ok(SignalingState {
            socket,
            actr_id,
            credential,
        })
    }

    fn build_signaling_request_with_identity(
        signaling_url: &Url,
        actr_id: &ActrId,
        credential: &AIdCredential,
    ) -> Result<tokio_tungstenite::tungstenite::http::Request<()>> {
        // The signaling server validates identity from URL query params before
        // the WebSocket upgrade (loran-signaling `parse_url_identity`); the
        // scheme matches actr-hyper's `build_url_with_identity`.
        let mut url = signaling_url.clone();
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("actr_id", &actr_id.to_string_repr());
            pairs.append_pair("key_id", &credential.key_id.to_string());
            pairs.append_pair(
                "claims",
                &base64::engine::general_purpose::STANDARD.encode(&credential.claims),
            );
            pairs.append_pair(
                "signature",
                &base64::engine::general_purpose::STANDARD.encode(&credential.signature),
            );
        }
        url.as_str()
            .into_client_request()
            .context("invalid signaling WebSocket URL")
    }

    fn as_error(context: &str, error: &ErrorResponse) -> anyhow::Error {
        anyhow!("{context}: {} ({})", error.message, error.code)
    }

    async fn retry_lookup<T, F, Fut>(&self, context: &str, mut lookup: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<Option<T>>>,
    {
        let mut last_error = None;

        for attempt in 0..Self::LOOKUP_RETRY_ATTEMPTS {
            match lookup().await {
                Ok(Some(value)) => return Ok(value),
                Ok(None) => last_error = Some(anyhow!("{context}")),
                Err(err) => last_error = Some(err),
            }

            if attempt + 1 < Self::LOOKUP_RETRY_ATTEMPTS {
                sleep(Self::LOOKUP_RETRY_DELAY).await;
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow!("{context}")))
    }

    async fn send_envelope(
        socket: &mut SignalingSocket,
        envelope: SignalingEnvelope,
    ) -> Result<()> {
        let mut buf = Vec::new();
        envelope
            .encode(&mut buf)
            .context("Failed to encode signaling envelope")?;
        socket
            .send(WsMessage::Binary(buf.into()))
            .await
            .context("Failed to send signaling envelope")?;
        Ok(())
    }

    async fn read_envelope(socket: &mut SignalingSocket) -> Result<SignalingEnvelope> {
        while let Some(message) = socket.next().await {
            match message.context("Failed to read signaling response")? {
                WsMessage::Binary(bytes) => {
                    return SignalingEnvelope::decode(bytes)
                        .context("Failed to decode signaling envelope");
                }
                WsMessage::Close(_) => {
                    return Err(anyhow!("Signaling connection closed"));
                }
                WsMessage::Ping(_) | WsMessage::Pong(_) => {}
                WsMessage::Text(text) => {
                    return Err(anyhow!("Unexpected text message from signaling: {text}"));
                }
                WsMessage::Frame(_) => {}
            }
        }

        Err(anyhow!("Signaling connection closed"))
    }

    fn build_envelope(flow: signaling_envelope::Flow) -> Result<SignalingEnvelope> {
        Ok(SignalingEnvelope {
            envelope_version: SIGNALING_ENVELOPE_VERSION,
            envelope_id: uuid::Uuid::new_v4().to_string(),
            reply_for: None,
            traceparent: None,
            tracestate: None,
            flow: Some(flow),
        })
    }

    fn select_version(entry: &discovery_response::TypeEntry) -> String {
        entry
            .tags
            .iter()
            .find(|tag| tag.as_str() == "latest")
            .cloned()
            .or_else(|| entry.tags.first().cloned())
            .unwrap_or_else(|| "unknown".to_string())
    }

    fn matches_filter(entry: &discovery_response::TypeEntry, filter: &ServiceFilter) -> bool {
        if let Some(pattern) = &filter.name_pattern {
            let full_name = Self::format_actr_type(&entry.actr_type);
            let matches = Self::matches_pattern(&entry.name, pattern)
                || Self::matches_pattern(&full_name, pattern);
            if !matches {
                return false;
            }
        }

        if let Some(version_range) = &filter.version_range
            && Self::select_version(entry) != *version_range
            && !entry.tags.iter().any(|tag| tag == version_range)
        {
            return false;
        }

        if let Some(tags) = &filter.tags {
            let has_all = tags.iter().all(|tag| entry.tags.iter().any(|t| t == tag));
            if !has_all {
                return false;
            }
        }

        true
    }

    fn matches_pattern(value: &str, pattern: &str) -> bool {
        if pattern == "*" {
            return true;
        }

        let segments: Vec<&str> = pattern.split('*').collect();
        if segments.len() == 1 {
            return value == pattern;
        }

        if !pattern.starts_with('*')
            && let Some(first) = segments.first()
            && !value.starts_with(first)
        {
            return false;
        }

        if !pattern.ends_with('*')
            && let Some(last) = segments.last()
            && !value.ends_with(last)
        {
            return false;
        }

        let mut search_start = 0;
        let end_limit = if !pattern.ends_with('*') {
            value
                .len()
                .saturating_sub(segments.last().unwrap_or(&"").len())
        } else {
            value.len()
        };

        for (index, segment) in segments.iter().enumerate() {
            if segment.is_empty() {
                continue;
            }
            if index == 0 && !pattern.starts_with('*') {
                search_start = segment.len();
                continue;
            }
            if index == segments.len() - 1 && !pattern.ends_with('*') {
                continue;
            }
            if let Some(found) = value[search_start..end_limit].find(segment) {
                search_start += found + segment.len();
            } else {
                return false;
            }
        }

        true
    }

    fn matches_lookup_name(entry: &discovery_response::TypeEntry, name: &str) -> bool {
        if entry.name == name
            || entry.actr_type.name == name
            || Self::format_actr_type(&entry.actr_type) == name
        {
            return true;
        }

        let Ok(lookup_type) = ActrType::from_string_repr(name) else {
            return false;
        };

        entry.actr_type == lookup_type
    }

    fn required_client_key(&self, realm: &str) -> Result<actr_hyper::RealmClientKey> {
        let path = self.context.realm_client_key.as_deref().ok_or_else(|| {
            anyhow!("network.realm_client_key is required for CLI service discovery registration")
        })?;
        actr_hyper::RealmClientKey::load_for(Some(path), realm)?
            .ok_or_else(|| anyhow!("network.realm_client_key is not set"))
    }

    fn required_realm(&self) -> Result<&str> {
        self.context
            .realm
            .as_deref()
            .map(str::trim)
            .filter(|realm| !realm.is_empty())
            .ok_or_else(|| {
                anyhow!("network.realm is required for CLI service discovery registration")
            })
    }

    fn build_linked_register_request(
        &self,
        realm: &str,
        actr_key: &SigningKey,
    ) -> Result<RegisterRequest> {
        let mut request = RegisterRequest {
            actr_type: self.context.package_actr_type.clone(),
            realm: realm.to_string(),
            service_spec: None,
            service: None,
            acl: None,
            ws_address: None,
            manifest_raw: None,
            publisher_signature: None,
            target: None,
            auth_mode: Some(RegisterAuthMode::Linked as i32),
            signing_public_key: None,
            ..Default::default()
        };
        sign_actr_key_proof(&mut request, ActrKeyProofOperation::Register, actr_key);
        verify_actr_key_proof(&request, ActrKeyProofOperation::Register)
            .map_err(|error| anyhow!("CLI Actr key proof self-verification failed: {error}"))?;
        Ok(request)
    }
}

#[async_trait]
impl ServiceDiscovery for NetworkServiceDiscovery {
    async fn discover_services(&self, filter: Option<&ServiceFilter>) -> Result<Vec<ServiceInfo>> {
        let entries = self.discover_entries(filter).await?;
        let services = entries
            .into_iter()
            .filter(|entry| match filter {
                Some(filter) => Self::matches_filter(entry, filter),
                None => true,
            })
            .map(ServiceInfo::from)
            .collect();
        Ok(services)
    }

    async fn get_service_details(&self, name: &str) -> Result<ServiceDetails> {
        let entry = self
            .retry_lookup(&format!("Service not found: {name}"), || async {
                let entries = self.discover_entries(None).await?;
                Ok(entries
                    .into_iter()
                    .find(|entry| Self::matches_lookup_name(entry, name)))
            })
            .await?;
        let info = ServiceInfo::from(entry.clone());

        // Try to get ServiceSpec with proto files
        // Use actr_type.name (e.g., "EchoService") as the lookup key,
        // matching package ServiceSpec.name = package.name
        let spec_lookup_name = &entry.actr_type.name;
        let proto_files = self.get_service_proto(spec_lookup_name).await?;
        if proto_files.is_empty() {
            anyhow::bail!("ServiceSpec for {name} declares no proto files");
        }

        Ok(ServiceDetails {
            info,
            proto_files,
            dependencies: Vec::new(),
        })
    }

    // TODO: improve the performance of this method
    async fn check_service_availability(&self, name: &str) -> Result<AvailabilityStatus> {
        let available = self
            .retry_lookup(&format!("Service not found: {name}"), || async {
                let entries = self.discover_entries(None).await?;
                Ok(entries
                    .into_iter()
                    .any(|entry| Self::matches_lookup_name(&entry, name))
                    .then_some(true))
            })
            .await
            .unwrap_or(false);

        Ok(AvailabilityStatus {
            is_available: available,
            last_seen: available.then(SystemTime::now),
            health: if available {
                HealthStatus::Healthy
            } else {
                HealthStatus::Unknown
            },
        })
    }

    async fn get_service_proto(&self, name: &str) -> Result<Vec<ProtoFile>> {
        self.retry_lookup(&format!("Get service spec failed: {name}"), || async {
            self.ensure_connected().await?;
            let mut state_guard = self.state.lock().await;
            let state = state_guard
                .as_mut()
                .context("Signaling state not initialized")?;

            let request = GetServiceSpecRequest {
                name: name.to_string(),
            };
            let payload = actr_to_signaling::Payload::GetServiceSpecRequest(request);
            let envelope =
                Self::build_envelope(signaling_envelope::Flow::ActrToServer(ActrToSignaling {
                    source: state.actr_id.clone(),
                    credential: state.credential.clone(),
                    payload: Some(payload),
                }))?;

            let result = match Self::send_envelope(&mut state.socket, envelope).await {
                Ok(()) => loop {
                    let envelope = Self::read_envelope(&mut state.socket).await?;
                    match envelope.flow {
                        Some(signaling_envelope::Flow::ServerToActr(server)) => {
                            match server.payload {
                                Some(signaling_to_actr::Payload::GetServiceSpecResponse(
                                    response,
                                )) => {
                                    let proto_files = match response.result {
                                        Some(get_service_spec_response::Result::Success(
                                            success,
                                        )) => success
                                            .protobufs
                                            .into_iter()
                                            .map(|p| ProtoFile {
                                                name: format!("{}.proto", p.package),
                                                path: PathBuf::new(),
                                                content: p.content,
                                                services: Vec::new(),
                                            })
                                            .collect::<Vec<_>>(),
                                        Some(get_service_spec_response::Result::Error(error)) => {
                                            break Err(Self::as_error(
                                                "Get service spec failed",
                                                &error,
                                            ));
                                        }
                                        None => {
                                            break Err(anyhow!(
                                                "Get service spec response is missing result"
                                            ));
                                        }
                                    };
                                    break Ok(Some(proto_files));
                                }
                                Some(signaling_to_actr::Payload::Error(error)) => {
                                    break Err(Self::as_error("Get service spec failed", &error));
                                }
                                _ => {}
                            }
                        }
                        Some(signaling_envelope::Flow::EnvelopeError(error)) => {
                            break Err(Self::as_error("Get service spec failed", &error));
                        }
                        _ => {}
                    }
                },
                Err(err) => Err(err),
            };

            if result.is_err() {
                *state_guard = None;
            }

            result
        })
        .await
    }
}

#[cfg(test)]
#[path = "service_discovery_tests.rs"]
mod tests;
