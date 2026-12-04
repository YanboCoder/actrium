//! Proof of possession for an Actr's long-term Ed25519 key.
//!
//! The proof is deliberately independent of both the package Publisher key and
//! the Realm client key. Its signing input is stable across protobuf runtimes:
//! length-prefixed identity fields plus the SHA-256 digest of the canonical
//! `RegisterRequest` encoding with `actr_key_proof` cleared.

use crate::{ActrType, RegisterRequest};
use ed25519_dalek::{Signature, Signer as _, SigningKey, Verifier as _, VerifyingKey};
use prost::Message as _;
use prost::bytes::Bytes;
use sha2::{Digest as _, Sha256};
use thiserror::Error;

const ACTR_KEY_PROOF_DOMAIN: &[u8] = b"actr.key-proof.v1\0";

/// Operation whose credential request is authorized by an Actr-key proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActrKeyProofOperation {
    Register,
    Reissue,
}

impl ActrKeyProofOperation {
    fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Register => b"REGISTER",
            Self::Reissue => b"REISSUE",
        }
    }
}

/// Actr-key proof construction or verification failed.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ActrKeyProofError {
    #[error("missing Actr public key")]
    MissingPublicKey,
    #[error("Actr public key must be 32 bytes, got {0}")]
    InvalidPublicKeyLength(usize),
    #[error("invalid Actr Ed25519 public key: {0}")]
    InvalidPublicKey(String),
    #[error("missing Actr key proof")]
    MissingProof,
    #[error("Actr key proof must be 64 bytes, got {0}")]
    InvalidProofLength(usize),
    #[error("invalid Actr key proof signature")]
    InvalidSignature,
}

fn append_field(message: &mut Vec<u8>, value: &[u8]) {
    message.extend_from_slice(&(value.len() as u64).to_be_bytes());
    message.extend_from_slice(value);
}

fn append_actr_type(message: &mut Vec<u8>, actr_type: &ActrType) {
    append_field(message, actr_type.publisher.as_bytes());
    append_field(message, actr_type.name.as_bytes());
    append_field(message, actr_type.version.as_bytes());
}

/// Bytes an Actr signs to prove possession of its long-term private key.
///
/// The digest covers every logical registration field, including ACL and
/// service metadata. Operation, Realm, Actr type and Actr public key are also
/// explicit fields, so their binding does not rely only on protobuf field
/// numbering or on the outer Realm client proof.
pub fn actr_key_proof_message(
    request: &RegisterRequest,
    operation: ActrKeyProofOperation,
) -> Result<Vec<u8>, ActrKeyProofError> {
    let actr_public_key = request
        .actr_public_key
        .as_ref()
        .ok_or(ActrKeyProofError::MissingPublicKey)?;
    if actr_public_key.len() != 32 {
        return Err(ActrKeyProofError::InvalidPublicKeyLength(
            actr_public_key.len(),
        ));
    }
    let actr_public_key: [u8; 32] = actr_public_key
        .as_ref()
        .try_into()
        .expect("length checked above");
    VerifyingKey::from_bytes(&actr_public_key)
        .map_err(|error| ActrKeyProofError::InvalidPublicKey(error.to_string()))?;

    let mut canonical_request = request.clone();
    canonical_request.actr_key_proof = None;
    let request_digest = Sha256::digest(canonical_request.encode_to_vec());

    let mut message = Vec::with_capacity(256);
    message.extend_from_slice(ACTR_KEY_PROOF_DOMAIN);
    append_field(&mut message, operation.as_bytes());
    append_field(&mut message, request.realm.as_bytes());
    append_actr_type(&mut message, &request.actr_type);
    append_field(&mut message, &actr_public_key);
    message.extend_from_slice(&request_digest);
    Ok(message)
}

/// Set `actr_public_key` and sign the registration proof with `signing_key`.
///
/// This helper never reads or changes `signing_public_key`; package Publisher
/// authentication remains independent.
pub fn sign_actr_key_proof(
    request: &mut RegisterRequest,
    operation: ActrKeyProofOperation,
    signing_key: &SigningKey,
) {
    request.actr_public_key = Some(Bytes::copy_from_slice(
        signing_key.verifying_key().as_bytes(),
    ));
    request.actr_key_proof = None;
    let message = actr_key_proof_message(request, operation)
        .expect("a generated Ed25519 verifying key is valid");
    request.actr_key_proof = Some(Bytes::copy_from_slice(
        &signing_key.sign(&message).to_bytes(),
    ));
}

/// Verify the request's Actr-key proof with its declared Actr public key.
pub fn verify_actr_key_proof(
    request: &RegisterRequest,
    operation: ActrKeyProofOperation,
) -> Result<(), ActrKeyProofError> {
    let message = actr_key_proof_message(request, operation)?;
    let public_key = request
        .actr_public_key
        .as_ref()
        .expect("actr_key_proof_message checked presence");
    let public_key: &[u8; 32] = public_key
        .as_ref()
        .try_into()
        .expect("actr_key_proof_message checked length");
    let verifying_key = VerifyingKey::from_bytes(public_key)
        .map_err(|error| ActrKeyProofError::InvalidPublicKey(error.to_string()))?;
    let proof = request
        .actr_key_proof
        .as_ref()
        .ok_or(ActrKeyProofError::MissingProof)?;
    if proof.len() != 64 {
        return Err(ActrKeyProofError::InvalidProofLength(proof.len()));
    }
    let signature = Signature::from_slice(proof)
        .map_err(|_| ActrKeyProofError::InvalidProofLength(proof.len()))?;
    verifying_key
        .verify(&message, &signature)
        .map_err(|_| ActrKeyProofError::InvalidSignature)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> RegisterRequest {
        RegisterRequest {
            actr_type: ActrType {
                publisher: "example.com".into(),
                name: "echo".into(),
                version: "1.2.3".into(),
            },
            realm: "actrs@example.com".into(),
            service_spec: None,
            acl: None,
            service: Some("Echo:fingerprint".into()),
            ws_address: None,
            manifest_raw: Some(Bytes::from_static(b"manifest")),
            publisher_signature: Some(Bytes::from_static(b"publisher-signature")),
            target: Some("wasm32-wasip1".into()),
            auth_mode: None,
            signing_public_key: Some(Bytes::from_static(&[7; 32])),
            actr_public_key: None,
            actr_key_proof: None,
        }
    }

    #[test]
    fn proof_verifies_and_does_not_reuse_publisher_key() {
        let actr_key = SigningKey::from_bytes(&[11; 32]);
        let mut request = request();
        let publisher_key = request.signing_public_key.clone();
        sign_actr_key_proof(&mut request, ActrKeyProofOperation::Register, &actr_key);

        verify_actr_key_proof(&request, ActrKeyProofOperation::Register).unwrap();
        assert_eq!(request.signing_public_key, publisher_key);
        assert_ne!(request.actr_public_key, request.signing_public_key);
    }

    #[test]
    fn proof_rejects_request_operation_and_key_substitution() {
        let actr_key = SigningKey::from_bytes(&[11; 32]);
        let other_key = SigningKey::from_bytes(&[12; 32]);
        let mut request = request();
        sign_actr_key_proof(&mut request, ActrKeyProofOperation::Register, &actr_key);

        assert_eq!(
            verify_actr_key_proof(&request, ActrKeyProofOperation::Reissue),
            Err(ActrKeyProofError::InvalidSignature)
        );
        let mut changed = request.clone();
        changed.realm = "other@example.com".into();
        assert_eq!(
            verify_actr_key_proof(&changed, ActrKeyProofOperation::Register),
            Err(ActrKeyProofError::InvalidSignature)
        );
        let mut changed = request.clone();
        changed.actr_type.name = "other".into();
        assert_eq!(
            verify_actr_key_proof(&changed, ActrKeyProofOperation::Register),
            Err(ActrKeyProofError::InvalidSignature)
        );
        let mut changed = request.clone();
        changed.manifest_raw = Some(Bytes::from_static(b"other-manifest"));
        assert_eq!(
            verify_actr_key_proof(&changed, ActrKeyProofOperation::Register),
            Err(ActrKeyProofError::InvalidSignature)
        );
        let mut changed = request;
        changed.actr_public_key =
            Some(Bytes::copy_from_slice(other_key.verifying_key().as_bytes()));
        assert_eq!(
            verify_actr_key_proof(&changed, ActrKeyProofOperation::Register),
            Err(ActrKeyProofError::InvalidSignature)
        );
    }

    #[test]
    fn missing_and_malformed_proofs_are_rejected() {
        let mut request = request();
        assert_eq!(
            verify_actr_key_proof(&request, ActrKeyProofOperation::Register),
            Err(ActrKeyProofError::MissingPublicKey)
        );
        request.actr_public_key = Some(Bytes::from_static(&[0; 31]));
        assert_eq!(
            verify_actr_key_proof(&request, ActrKeyProofOperation::Register),
            Err(ActrKeyProofError::InvalidPublicKeyLength(31))
        );

        let actr_key = SigningKey::from_bytes(&[11; 32]);
        request.actr_public_key = Some(Bytes::copy_from_slice(actr_key.verifying_key().as_bytes()));
        assert_eq!(
            verify_actr_key_proof(&request, ActrKeyProofOperation::Register),
            Err(ActrKeyProofError::MissingProof)
        );
        request.actr_key_proof = Some(Bytes::from_static(&[0; 63]));
        assert_eq!(
            verify_actr_key_proof(&request, ActrKeyProofOperation::Register),
            Err(ActrKeyProofError::InvalidProofLength(63))
        );
    }
}
