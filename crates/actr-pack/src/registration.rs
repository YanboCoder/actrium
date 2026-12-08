//! The signed manifest identity shared by package Hosts and Issuer.
//!
//! Issuer receives the original manifest and signature, not a ZIP. This view
//! verifies their identity binding without pretending to verify payload bytes
//! or Host compatibility. Registration uses the signed v2 manifest schema.

use actr_protocol::ActrType;
use ed25519_dalek::{Signature, VerifyingKey};

use crate::{ActrPackageManifest, PackError, compute_key_id};

/// Same manifest budget used by the package readers.
pub const MAX_REGISTRATION_MANIFEST_BYTES: usize = 1024 * 1024;

/// Parsed identity tied to the exact bytes whose signature will be verified.
#[derive(Debug)]
pub struct RegistrationManifest<'a> {
    raw: &'a [u8],
    actr_type: ActrType,
    signing_key_id: Option<String>,
}

impl<'a> RegistrationManifest<'a> {
    /// Parse the manifest without granting trust to its locator fields.
    ///
    /// The bytes must declare actr-package/2.
    pub fn parse(raw: &'a [u8]) -> Result<Self, PackError> {
        if raw.len() > MAX_REGISTRATION_MANIFEST_BYTES {
            return Err(PackError::InvalidPackage(
                "registration manifest exceeds 1 MiB".to_string(),
            ));
        }
        let source = std::str::from_utf8(raw)
            .map_err(|error| PackError::ManifestParseError(error.to_string()))?;
        let manifest = ActrPackageManifest::from_toml(source)?;
        let actr_type = ActrType {
            publisher: manifest.actr.publisher,
            name: manifest.actr.name,
            version: manifest.actr.version,
        };
        actr_type
            .validate()
            .map_err(|error| PackError::InvalidPackage(error.to_string()))?;
        Ok(Self {
            raw,
            actr_type,
            signing_key_id: Some(manifest.signature.key_id),
        })
    }

    pub fn actr_type(&self) -> &ActrType {
        &self.actr_type
    }

    pub fn signing_key_id(&self) -> Option<&str> {
        self.signing_key_id
            .as_deref()
            .filter(|key_id| !key_id.trim().is_empty())
    }

    /// Packaged v2 workloads carry no registration target.
    pub fn target(&self) -> Option<&str> {
        None
    }

    /// Original signed bytes; no serialization or normalization is performed.
    pub fn raw(&self) -> &'a [u8] {
        self.raw
    }

    /// Verify the original bytes and bind the declared key id to this key.
    /// The caller must independently establish whether the key is trusted.
    pub fn verify_signature(
        &self,
        signature: &[u8],
        public_key: &VerifyingKey,
    ) -> Result<(), PackError> {
        if self.signing_key_id() != Some(compute_key_id(public_key.as_bytes()).as_str()) {
            return Err(PackError::SignatureVerificationFailed(
                "manifest signing key id does not match verifying key".to_string(),
            ));
        }
        let signature = Signature::from_slice(signature)
            .map_err(|error| PackError::SignatureVerificationFailed(error.to_string()))?;
        public_key
            .verify_strict(self.raw, &signature)
            .map_err(|error| PackError::SignatureVerificationFailed(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use rand::rngs::OsRng;

    const V2: &str = include_str!("../tests/fixtures/registration-v2.toml");

    #[test]
    fn verifies_original_v2_bytes_with_comments_and_crlf() {
        let key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
        let source = V2
            .replace("\r\n", "\n")
            .replace(
                "SIGNING_KEY_ID",
                &compute_key_id(key.verifying_key().as_bytes()),
            )
            .replace('\n', "\r\n");
        let signature = key.sign(source.as_bytes());
        let parsed = RegistrationManifest::parse(source.as_bytes()).unwrap();
        assert_eq!(parsed.raw(), source.as_bytes());
        assert_eq!(parsed.actr_type().publisher, "v2-publisher.example");
        assert_eq!(parsed.target(), None);
        parsed
            .verify_signature(&signature.to_bytes(), &key.verifying_key())
            .unwrap();

        // Re-serializing the parsed TOML changes the signed bytes.
        let normalized = ActrPackageManifest::from_toml(&source)
            .unwrap()
            .to_toml()
            .unwrap();
        assert_ne!(normalized.as_bytes(), source.as_bytes());
        assert!(
            RegistrationManifest::parse(normalized.as_bytes())
                .unwrap()
                .verify_signature(&signature.to_bytes(), &key.verifying_key())
                .is_err()
        );
    }

    #[test]
    fn rejects_unknown_missing_and_mixed_versions_instead_of_legacy_fallback() {
        let legacy = "publisher = 'acme'\nname = 'echo'\nversion = '1.0.0'\n\
                      signing_key_id = 'key'\n[binary]\ntarget = 'wasm32-wasip2'\n";
        assert!(RegistrationManifest::parse(legacy.as_bytes()).is_err());
        for source in [
            format!("format = 'actr-package/3'\n{legacy}"),
            format!("format = 'actr-package/1'\n{legacy}"),
            format!("format = 2\n{legacy}"),
            format!("{legacy}\n[actr]\npublisher = 'acme'\n"),
            format!("{legacy}\n[actor]\npublisher = 'acme'\n"),
            V2.replace("[actr]", "[actor]"),
            V2.replace("format = \"actr-package/2\"", ""),
            V2.replace("algorithm = \"ed25519\"", "algorithm = \"rsa\""),
        ] {
            assert!(RegistrationManifest::parse(source.as_bytes()).is_err());
        }
    }

    #[test]
    fn rejects_oversized_or_non_utf8_manifests() {
        assert!(
            RegistrationManifest::parse(&vec![b' '; MAX_REGISTRATION_MANIFEST_BYTES + 1]).is_err()
        );
        assert!(RegistrationManifest::parse(&[0xff]).is_err());
    }

    #[test]
    fn rejects_signed_key_id_mismatch_and_invalid_signature_length() {
        let key = SigningKey::from_bytes(&rand::Rng::r#gen(&mut OsRng));
        let source = V2.replace("SIGNING_KEY_ID", "different-key-id");
        let signature = key.sign(source.as_bytes());
        assert!(
            RegistrationManifest::parse(source.as_bytes())
                .unwrap()
                .verify_signature(&signature.to_bytes(), &key.verifying_key())
                .is_err()
        );
        let source = V2.replace(
            "SIGNING_KEY_ID",
            &compute_key_id(key.verifying_key().as_bytes()),
        );
        assert!(
            RegistrationManifest::parse(source.as_bytes())
                .unwrap()
                .verify_signature(&[0; 63], &key.verifying_key())
                .is_err()
        );
    }
}
