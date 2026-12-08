//! Mutually authenticated Front–Service Actr channels.
//!
//! The Noise XX handshake authenticates issuer-signed Actr certificates. Once
//! Noise finishes, each Actr additionally signs the exact Noise handshake hash
//! and the channel binding with its independent Ed25519 key. Application data
//! and the verified context remain unavailable until both that proof and the
//! existing bidirectional Noise key confirmation have completed.

use super::{
    IdentityKey, IssuerKey, Received, Result, SecureSession, SecurityError, TransportState, encrypt,
};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

pub const ACTR_CHANNEL_CERTIFICATE_DOMAIN: &str = "ACTR-CHANNEL-CERTIFICATE-V1";
pub const ACTR_CHANNEL_AUDIENCE: &str = "actr.channel";
const ACTR_PROOF_DOMAIN: &[u8] = b"ACTR-CHANNEL-PROOF-V1\0";
const ACTR_TRANSCRIPT_DOMAIN: &[u8] = b"ACTR-CHANNEL-TRANSCRIPT-V1\0";
const ACTR_PROLOGUE_DOMAIN: &[u8] = b"ACTR-CHANNEL-PROLOGUE-V1\0";
const ACTR_PROOF_PREFIX: &[u8] = b"\0ACTR-CHANNEL-PROOF-V1\0";

/// Host-provided binding for a single Actr channel enrollment. The Realm
/// client proof covers the enclosing IdentityRequest body, so the Issuer can
/// bind these values into the certificate without a second management token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActrChannelEnrollment {
    pub policy_digest: [u8; 32],
    pub actr_state_digest: [u8; 32],
    pub runtime_instance_id: String,
    /// Canonical protobuf encoding of the Actr's current `AIdCredential`.
    /// The Issuer verifies these bytes instead of trusting the supplied digest.
    pub actr_credential: Vec<u8>,
    pub actr_credential_digest: [u8; 32],
}

/// Digest of the exact credential bytes presented during Actr enrollment.
pub fn actr_credential_digest(credential: &[u8]) -> [u8; 32] {
    Sha256::digest(credential).into()
}

/// Claims signed by the realm Issuer for an Actr channel endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActrChannelClaims {
    pub realm: String,
    pub actr_id: String,
    pub actr_type: String,
    pub member: String,
    pub client_key: String,
    pub role: String,
    pub actr_public_key: [u8; 32],
    pub noise_public_key: [u8; 32],
    pub actr_credential_digest: [u8; 32],
    /// Policy and Actr state captured by the same credential issuance and
    /// subsequently bound into the channel proof and verified peer context.
    pub policy_digest: [u8; 32],
    pub actr_state_digest: [u8; 32],
    pub issuer: String,
    pub provider: String,
    pub audience: String,
    pub expires_at: u64,
    /// A fresh value per runtime incarnation, not a reused logical ActrId.
    pub runtime_instance_id: String,
}

/// An issuer-signed certificate. The raw claim bytes are signed exactly as
/// transmitted; verification never reserializes attacker-controlled claims.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActrChannelCertificate {
    pub key_id: u32,
    pub claims: Vec<u8>,
    pub signature: Vec<u8>,
}

impl ActrChannelCertificate {
    /// Issue a certificate with an Issuer Ed25519 private key.
    pub fn issue(claims: &ActrChannelClaims, key_id: u32, issuer: &SigningKey) -> Result<Self> {
        let claims = serde_json::to_vec(claims)
            .map_err(|_| SecurityError("invalid Actr certificate claims"))?;
        let signature = issuer
            .sign(&actr_channel_signing_bytes_from_raw(&claims))
            .to_bytes()
            .to_vec();
        Ok(Self {
            key_id,
            claims,
            signature,
        })
    }
}

/// Canonical bytes signed by the Issuer for Actr channel claims.
pub fn actr_channel_signing_bytes(claims: &ActrChannelClaims) -> Result<Vec<u8>> {
    let claims =
        serde_json::to_vec(claims).map_err(|_| SecurityError("invalid Actr certificate claims"))?;
    Ok(actr_channel_signing_bytes_from_raw(&claims))
}

fn actr_channel_signing_bytes_from_raw(claims: &[u8]) -> Vec<u8> {
    let mut bytes = ACTR_CHANNEL_CERTIFICATE_DOMAIN.as_bytes().to_vec();
    bytes.push(0);
    bytes.extend_from_slice(claims);
    bytes
}

/// Verify the Issuer signature and every endpoint binding before trusting any
/// claims. `expected_noise_public_key` must come from Noise's remote static key,
/// never from handshake plaintext.
pub fn verify_actr_channel_certificate(
    certificate: &ActrChannelCertificate,
    issuer: &IssuerKey,
    expected_realm: &str,
    expected_actr_id: &str,
    expected_noise_public_key: &[u8],
    now: u64,
) -> Result<ActrChannelClaims> {
    if certificate.key_id != issuer.key_id || issuer.expires_at <= now {
        return Err(SecurityError("untrusted or expired Actr issuer"));
    }
    let issuer_key = VerifyingKey::from_bytes(&issuer.public_key)
        .map_err(|_| SecurityError("invalid Actr issuer key"))?;
    let signature = Signature::from_slice(&certificate.signature)
        .map_err(|_| SecurityError("invalid Actr certificate signature"))?;
    issuer_key
        .verify_strict(
            &actr_channel_signing_bytes_from_raw(&certificate.claims),
            &signature,
        )
        .map_err(|_| SecurityError("invalid Actr certificate signature"))?;
    let claims: ActrChannelClaims = serde_json::from_slice(&certificate.claims)
        .map_err(|_| SecurityError("invalid Actr certificate claims"))?;
    VerifyingKey::from_bytes(&claims.actr_public_key)
        .map_err(|_| SecurityError("invalid Actr public key"))?;
    if claims.realm != expected_realm
        || claims.actr_id != expected_actr_id
        || claims.audience != ACTR_CHANNEL_AUDIENCE
        || claims.noise_public_key.as_slice() != expected_noise_public_key
        || claims.actr_public_key == [0; 32]
        || claims.noise_public_key == [0; 32]
        || claims.actr_credential_digest == [0; 32]
        || claims.policy_digest == [0; 32]
        || claims.actr_state_digest == [0; 32]
        || claims.expires_at <= now
        || [
            &claims.realm,
            &claims.actr_id,
            &claims.actr_type,
            &claims.member,
            &claims.client_key,
            &claims.role,
            &claims.issuer,
            &claims.provider,
            &claims.runtime_instance_id,
        ]
        .iter()
        .any(|value| value.is_empty())
    {
        return Err(SecurityError(
            "Actr certificate identity, audience, key or expiry mismatch",
        ));
    }
    Ok(claims)
}

/// An Actr's long-term Ed25519 signing key, independent of its Noise key.
pub struct ActrIdentityKey {
    private: Zeroizing<[u8; 32]>,
    pub public: [u8; 32],
}

impl ActrIdentityKey {
    pub fn generate() -> Result<Self> {
        let mut private = Zeroizing::new([0; 32]);
        getrandom::getrandom(private.as_mut())
            .map_err(|_| SecurityError("Actr signing randomness unavailable"))?;
        Ok(Self::from_private(private))
    }

    pub fn from_bytes(private: [u8; 32]) -> Self {
        Self::from_private(Zeroizing::new(private))
    }

    fn from_private(private: Zeroizing<[u8; 32]>) -> Self {
        let public = SigningKey::from_bytes(&private).verifying_key().to_bytes();
        Self { private, public }
    }
}

/// A locally certified Actr with separate Ed25519 and X25519 private keys.
pub struct ActrChannelIdentity {
    noise: IdentityKey,
    actr: ActrIdentityKey,
    certificate: ActrChannelCertificate,
    issuer: IssuerKey,
    claims: ActrChannelClaims,
    expires_at: u64,
}

impl ActrChannelIdentity {
    pub fn certify(
        noise: IdentityKey,
        actr: ActrIdentityKey,
        certificate: ActrChannelCertificate,
        issuer: IssuerKey,
        realm: &str,
        actr_id: &str,
        now: u64,
    ) -> Result<Self> {
        let claims = verify_actr_channel_certificate(
            &certificate,
            &issuer,
            realm,
            actr_id,
            &noise.public,
            now,
        )?;
        if claims.actr_public_key != actr.public {
            return Err(SecurityError("Actr signing key mismatch"));
        }
        let expires_at = claims.expires_at.min(issuer.expires_at);
        Ok(Self {
            noise,
            actr,
            certificate,
            issuer,
            claims,
            expires_at,
        })
    }

    pub fn claims(&self) -> &ActrChannelClaims {
        &self.claims
    }

    pub fn certificate(&self) -> &ActrChannelCertificate {
        &self.certificate
    }

    pub fn issuer(&self) -> &IssuerKey {
        &self.issuer
    }

    pub fn noise_public_key(&self) -> &[u8; 32] {
        &self.noise.public
    }

    pub fn actr_public_key(&self) -> &[u8; 32] {
        &self.actr.public
    }

    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }
}

/// Authenticated peer context, available only after the complete Actr proof
/// and mutual key-confirmation state machine reaches ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedActrChannel {
    pub channel_id: String,
    pub transcript_digest: [u8; 32],
    pub peer_claims: ActrChannelClaims,
    pub peer_actr_public_key: [u8; 32],
    pub local_runtime_instance_id: String,
    pub peer_runtime_instance_id: String,
    pub expires_at: u64,
}

impl VerifiedActrChannel {
    pub fn is_valid_at(&self, now: u64) -> bool {
        now < self.expires_at
    }
}

/// A real encrypted Actr channel. Front is always the Noise initiator and
/// Relay participants establish Front/Service roles. RTC participants order Actr IDs.
pub struct ActrChannelSession {
    session: SecureSession,
}

impl ActrChannelSession {
    pub fn new_front(
        local: &ActrChannelIdentity,
        target_service_actr_id: &str,
        channel_id: &str,
        now: u64,
    ) -> Result<Self> {
        Self::new(
            local,
            target_service_actr_id,
            target_service_actr_id,
            channel_id,
            true,
            now,
        )
    }

    pub fn new_service(
        local: &ActrChannelIdentity,
        front_actr_id: &str,
        channel_id: &str,
        now: u64,
    ) -> Result<Self> {
        let service_actr_id = local.claims.actr_id.clone();
        Self::new(
            local,
            front_actr_id,
            &service_actr_id,
            channel_id,
            false,
            now,
        )
    }

    /// Authenticate an RTC session over its reliable lane. Both endpoints
    /// commit to the fingerprints of the DTLS association carrying this lane.
    pub fn new_rtc(
        local: &ActrChannelIdentity,
        peer: &str,
        local_fingerprint: &str,
        peer_fingerprint: &str,
        now: u64,
    ) -> Result<Self> {
        let initiator = local.claims.actr_id.as_str() < peer;
        let (first, second) = if initiator {
            (local_fingerprint, peer_fingerprint)
        } else {
            (peer_fingerprint, local_fingerprint)
        };
        let channel = format!("rtc-dtls-sha256:{first}:{second}");
        if initiator {
            Self::new_front(local, peer, &channel, now)
        } else {
            Self::new_service(local, peer, &channel, now)
        }
    }

    fn new(
        local: &ActrChannelIdentity,
        peer_actr_id: &str,
        target_service_actr_id: &str,
        channel_id: &str,
        initiator: bool,
        now: u64,
    ) -> Result<Self> {
        if local.expires_at <= now
            || local.claims.actr_id == peer_actr_id
            || peer_actr_id.is_empty()
            || target_service_actr_id.is_empty()
            || channel_id.is_empty()
        {
            return Err(SecurityError("invalid Actr channel identity"));
        }
        let (front_actr_id, service_actr_id) = if initiator {
            (local.claims.actr_id.clone(), peer_actr_id.to_owned())
        } else {
            (peer_actr_id.to_owned(), local.claims.actr_id.clone())
        };
        if target_service_actr_id != service_actr_id {
            return Err(SecurityError("target Service ActrId mismatch"));
        }
        let mut prologue = ACTR_PROLOGUE_DOMAIN.to_vec();
        for value in [
            ACTR_CHANNEL_AUDIENCE,
            local.claims.realm.as_str(),
            front_actr_id.as_str(),
            service_actr_id.as_str(),
            target_service_actr_id,
            channel_id,
        ] {
            push_string(&mut prologue, value);
        }
        let certificate = serde_json::to_vec(&local.certificate)
            .map_err(|_| SecurityError("invalid local Actr certificate"))?;
        let mut session = SecureSession::with_handshake(
            &local.noise.private,
            certificate,
            local.certificate.key_id,
            peer_actr_id,
            local.expires_at,
            initiator,
            prologue,
        )?;
        session.actr = Some(ActrSessionState {
            actr_private: Zeroizing::new(*local.actr.private),
            local_claims: local.claims.clone(),
            peer_claims: None,
            realm: local.claims.realm.clone(),
            front_actr_id,
            service_actr_id,
            target_service_actr_id: target_service_actr_id.to_owned(),
            channel_id: channel_id.to_owned(),
            handshake_hash: None,
            transcript_digest: None,
            peer_proof_verified: false,
            local_proof_sent: false,
            verified: None,
        });
        Ok(Self { session })
    }

    pub fn start(&mut self) -> Result<Option<Vec<u8>>> {
        self.session.start()
    }

    pub fn receive(
        &mut self,
        frame: &[u8],
        issuer: Option<&IssuerKey>,
        now: u64,
    ) -> Result<Received> {
        self.session.receive(frame, issuer, now)
    }

    pub fn send(&mut self, application: &[u8], now: u64) -> Result<Vec<Vec<u8>>> {
        self.session.send(application, now)
    }

    pub fn close(&mut self) {
        self.session.close();
    }

    /// Consume the wrapper when embedding into an existing SecureSession-based
    /// transport such as the Hyper relay client.
    pub fn into_inner(self) -> SecureSession {
        self.session
    }

    pub fn is_ready(&self) -> bool {
        self.session.is_ready()
    }

    pub fn verified(&self) -> Option<&VerifiedActrChannel> {
        if !self.is_ready() {
            return None;
        }
        self.session.actr.as_ref()?.verified.as_ref()
    }

    pub fn expires_at(&self) -> u64 {
        self.session.expires_at()
    }

    pub fn buffered_bytes(&self) -> usize {
        self.session.buffered_bytes()
    }

    #[cfg(test)]
    fn actr_state_mut(&mut self) -> &mut ActrSessionState {
        self.session.actr.as_mut().unwrap()
    }
}

pub(super) struct ActrSessionState {
    actr_private: Zeroizing<[u8; 32]>,
    local_claims: ActrChannelClaims,
    peer_claims: Option<ActrChannelClaims>,
    realm: String,
    front_actr_id: String,
    service_actr_id: String,
    target_service_actr_id: String,
    channel_id: String,
    handshake_hash: Option<[u8; 32]>,
    transcript_digest: Option<[u8; 32]>,
    peer_proof_verified: bool,
    local_proof_sent: bool,
    verified: Option<VerifiedActrChannel>,
}

impl ActrSessionState {
    pub(super) fn verified_context(&self) -> Option<&VerifiedActrChannel> {
        self.verified.as_ref()
    }

    pub(super) fn realm(&self) -> &str {
        &self.realm
    }

    pub(super) fn set_peer_claims(&mut self, claims: ActrChannelClaims) {
        self.peer_claims = Some(claims);
    }

    pub(super) fn finish_handshake(&mut self, handshake_hash: &[u8]) -> Result<()> {
        let handshake_hash: [u8; 32] = handshake_hash
            .try_into()
            .map_err(|_| SecurityError("invalid Noise handshake hash"))?;
        let proof = self.proof_bytes(&handshake_hash)?;
        self.transcript_digest = Some(
            Sha256::new()
                .chain_update(ACTR_TRANSCRIPT_DOMAIN)
                .chain_update(&proof)
                .finalize()
                .into(),
        );
        self.handshake_hash = Some(handshake_hash);
        Ok(())
    }

    pub(super) fn create_local_proof(&mut self) -> Result<Vec<u8>> {
        let handshake_hash = self
            .handshake_hash
            .ok_or(SecurityError("Noise handshake hash unavailable"))?;
        let proof = self.proof_bytes(&handshake_hash)?;
        let signature = SigningKey::from_bytes(&self.actr_private).sign(&proof);
        let mut record = ACTR_PROOF_PREFIX.to_vec();
        record.extend_from_slice(&signature.to_bytes());
        self.local_proof_sent = true;
        Ok(record)
    }

    pub(super) fn has_peer_proof(&self) -> bool {
        self.peer_proof_verified
    }

    pub(super) fn verify_peer_proof(&mut self, record: &[u8]) -> Result<()> {
        let signature_bytes = record
            .strip_prefix(ACTR_PROOF_PREFIX)
            .ok_or(SecurityError("missing Actr channel proof"))?;
        let signature = Signature::from_slice(signature_bytes)
            .map_err(|_| SecurityError("invalid Actr channel proof"))?;
        let handshake_hash = self
            .handshake_hash
            .ok_or(SecurityError("Noise handshake hash unavailable"))?;
        let proof = self.proof_bytes(&handshake_hash)?;
        let peer = self
            .peer_claims
            .as_ref()
            .ok_or(SecurityError("verified peer Actr claims unavailable"))?;
        let key = VerifyingKey::from_bytes(&peer.actr_public_key)
            .map_err(|_| SecurityError("invalid peer Actr public key"))?;
        key.verify_strict(&proof, &signature)
            .map_err(|_| SecurityError("invalid Actr channel proof"))?;
        self.peer_proof_verified = true;
        Ok(())
    }

    pub(super) fn can_be_ready(&self) -> bool {
        self.peer_proof_verified && self.local_proof_sent
    }

    pub(super) fn mark_ready(&mut self, expires_at: u64) -> Result<()> {
        if !self.can_be_ready() {
            return Err(SecurityError("incomplete Actr channel authentication"));
        }
        let peer_claims = self
            .peer_claims
            .clone()
            .ok_or(SecurityError("verified peer Actr claims unavailable"))?;
        self.verified = Some(VerifiedActrChannel {
            channel_id: self.channel_id.clone(),
            transcript_digest: self
                .transcript_digest
                .ok_or(SecurityError("Actr transcript unavailable"))?,
            peer_actr_public_key: peer_claims.actr_public_key,
            local_runtime_instance_id: self.local_claims.runtime_instance_id.clone(),
            peer_runtime_instance_id: peer_claims.runtime_instance_id.clone(),
            peer_claims,
            expires_at,
        });
        Ok(())
    }

    fn proof_bytes(&self, handshake_hash: &[u8; 32]) -> Result<Vec<u8>> {
        let peer = self
            .peer_claims
            .as_ref()
            .ok_or(SecurityError("verified peer Actr claims unavailable"))?;
        let (front_credential_digest, service_credential_digest) =
            if self.local_claims.actr_id == self.front_actr_id {
                (
                    &self.local_claims.actr_credential_digest,
                    &peer.actr_credential_digest,
                )
            } else {
                (
                    &peer.actr_credential_digest,
                    &self.local_claims.actr_credential_digest,
                )
            };
        let mut bytes = ACTR_PROOF_DOMAIN.to_vec();
        bytes.extend_from_slice(handshake_hash);
        for value in [
            self.realm.as_str(),
            self.front_actr_id.as_str(),
            self.service_actr_id.as_str(),
            self.target_service_actr_id.as_str(),
            self.channel_id.as_str(),
        ] {
            push_string(&mut bytes, value);
        }
        bytes.extend_from_slice(front_credential_digest);
        bytes.extend_from_slice(service_credential_digest);
        Ok(bytes)
    }
}

impl SecureSession {
    pub(super) fn actr_local_proof(&mut self, transport: &mut TransportState) -> Result<Vec<u8>> {
        let proof = self
            .actr
            .as_mut()
            .ok_or(SecurityError("Actr authentication not configured"))?
            .create_local_proof()?;
        encrypt(transport, &proof)
    }
}

fn push_string(bytes: &mut Vec<u8>, value: &str) {
    bytes.extend_from_slice(&(value.len() as u64).to_be_bytes());
    bytes.extend_from_slice(value.as_bytes());
}

#[cfg(test)]
mod tests;
