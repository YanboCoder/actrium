use actr_protocol::app_profile::{
    AppProfile, IceEndpoint, SignalingEndpoint, check_ice_uri, check_public_endpoint_url,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ProfileError, ProviderEndpoints};

// The signed Profile already contains the values. Keep their origin with the
// same revision so re-signing can still pick up defaults for inherited fields.
const OVERRIDES_MEMBER: &str = "x-loran-connection-overrides";
const TURN_CREDENTIAL_AUDIENCE: &str = "actr.turn";

#[derive(Clone, Serialize)]
pub struct ConnectionDefaults {
    issuer_url: String,
    signaling_urls: Vec<String>,
    stun_urls: Vec<String>,
    turn_urls: Vec<String>,
}

/// Omitted fields inherit the Provider's current settings. An empty
/// `signaling_urls` list also inherits the advertised signaling defaults, while
/// empty ICE lists explicitly clear STUN or TURN endpoints.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionOverrides {
    pub issuer_url: Option<String>,
    pub signaling_urls: Option<Vec<String>>,
    pub stun_urls: Option<Vec<String>>,
    pub turn_urls: Option<Vec<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ConnectionField {
    Issuer,
    Signaling,
    Stun,
    Turn,
}

pub fn provider_signaling_endpoint(
    provider_id: &str,
    url: String,
    priority: u32,
) -> SignalingEndpoint {
    SignalingEndpoint {
        url,
        priority,
        control_plane_id: format!("{provider_id}/v1"),
        ticket_audience: "actr.signaling".to_owned(),
    }
}

impl ProviderEndpoints {
    pub(super) fn connection_defaults(&self) -> ConnectionDefaults {
        ConnectionDefaults {
            issuer_url: self.issuer_url.clone(),
            signaling_urls: signaling_urls(&self.signaling),
            stun_urls: stun_urls(&self.ice),
            turn_urls: turn_urls(&self.ice),
        }
    }
}

impl ConnectionOverrides {
    pub fn is_empty(&self) -> bool {
        self.issuer_url.is_none()
            && self.signaling_urls.is_none()
            && self.stun_urls.is_none()
            && self.turn_urls.is_none()
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(url) = &self.issuer_url {
            check_public_endpoint_url(url, "https")
                .map_err(|error| format!("Issuer URL: {error}"))?;
        }
        if let Some(urls) = &self.signaling_urls {
            for (index, url) in urls.iter().enumerate() {
                check_public_endpoint_url(url, "wss")
                    .map_err(|error| format!("Signaling URL {}: {error}", index + 1))?;
            }
        }
        if let Some(urls) = &self.stun_urls {
            for (index, url) in urls.iter().enumerate() {
                if !is_stun(url) {
                    return Err(format!("STUN URL {} needs stun: or stuns:", index + 1));
                }
                check_ice_uri(url).map_err(|error| format!("STUN URL {}: {error}", index + 1))?;
            }
        }
        if let Some(urls) = &self.turn_urls {
            for (index, url) in urls.iter().enumerate() {
                if !is_turn(url) {
                    return Err(format!("TURN URL {} needs turn: or turns:", index + 1));
                }
                check_ice_uri(url).map_err(|error| format!("TURN URL {}: {error}", index + 1))?;
            }
        }
        Ok(())
    }

    pub(super) fn from_profile(profile: &AppProfile) -> Result<Self, ProfileError> {
        let signed_document: Value = serde_json::from_slice(profile.document())
            .map_err(|error| ProfileError::Invalid(format!("stored App Profile: {error}")))?;
        let Some(fields) = signed_document.get(OVERRIDES_MEMBER) else {
            return Ok(Self::default());
        };
        let fields = Vec::<ConnectionField>::deserialize(fields).map_err(|error| {
            ProfileError::Invalid(format!("stored connection overrides: {error}"))
        })?;
        Ok(Self {
            issuer_url: fields
                .contains(&ConnectionField::Issuer)
                .then(|| profile.issuer.url.clone()),
            signaling_urls: fields
                .contains(&ConnectionField::Signaling)
                .then(|| signaling_urls(&profile.provider.signaling))
                .filter(|urls| !urls.is_empty()),
            stun_urls: fields
                .contains(&ConnectionField::Stun)
                .then(|| stun_urls(&profile.provider.ice)),
            turn_urls: fields
                .contains(&ConnectionField::Turn)
                .then(|| turn_urls(&profile.provider.ice)),
        })
    }

    pub(super) fn apply(self, document: &mut Value, defaults: &ProviderEndpoints) {
        let mut fields = Vec::new();
        if let Some(url) = self.issuer_url {
            document["issuer"]["url"] = json!(url);
            fields.push(ConnectionField::Issuer);
        }
        if let Some(urls) = self.signaling_urls.filter(|urls| !urls.is_empty()) {
            let signaling: Vec<_> = urls
                .into_iter()
                .enumerate()
                .map(|(index, url)| {
                    provider_signaling_endpoint(&defaults.provider_id, url, index as u32)
                })
                .collect();
            document["provider"]["signaling"] = json!(signaling);
            fields.push(ConnectionField::Signaling);
        }
        if self.stun_urls.is_some() || self.turn_urls.is_some() {
            if self.stun_urls.is_some() {
                fields.push(ConnectionField::Stun);
            }
            if self.turn_urls.is_some() {
                fields.push(ConnectionField::Turn);
            }
            let stun = self.stun_urls.unwrap_or_else(|| stun_urls(&defaults.ice));
            let mut ice = Vec::new();
            if !stun.is_empty() {
                ice.push(IceEndpoint {
                    urls: stun,
                    credential_audience: None,
                });
            }
            match self.turn_urls {
                Some(urls) if !urls.is_empty() => ice.push(IceEndpoint {
                    urls,
                    credential_audience: Some(TURN_CREDENTIAL_AUDIENCE.to_owned()),
                }),
                Some(_) => {}
                None => ice.extend(turn_groups(&defaults.ice)),
            }
            document["provider"]["ice"] = json!(ice);
        }
        if !fields.is_empty() {
            document[OVERRIDES_MEMBER] = json!(fields);
        }
    }
}

fn signaling_urls(endpoints: &[SignalingEndpoint]) -> Vec<String> {
    endpoints
        .iter()
        .map(|endpoint| endpoint.url.clone())
        .collect()
}

fn is_stun(url: &str) -> bool {
    url.starts_with("stun:") || url.starts_with("stuns:")
}

fn is_turn(url: &str) -> bool {
    url.starts_with("turn:") || url.starts_with("turns:")
}

fn stun_urls(ice: &[IceEndpoint]) -> Vec<String> {
    ice.iter()
        .flat_map(|endpoint| &endpoint.urls)
        .filter(|url| is_stun(url))
        .cloned()
        .collect()
}

fn turn_urls(ice: &[IceEndpoint]) -> Vec<String> {
    ice.iter()
        .flat_map(|endpoint| &endpoint.urls)
        .filter(|url| is_turn(url))
        .cloned()
        .collect()
}

fn turn_groups(ice: &[IceEndpoint]) -> Vec<IceEndpoint> {
    ice.iter()
        .filter_map(|endpoint| {
            let urls: Vec<_> = endpoint
                .urls
                .iter()
                .filter(|url| is_turn(url))
                .cloned()
                .collect();
            (!urls.is_empty()).then(|| IceEndpoint {
                urls,
                credential_audience: endpoint.credential_audience.clone(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> ProviderEndpoints {
        ProviderEndpoints {
            provider_id: "provider.example".to_owned(),
            issuer_url: "https://provider.example/issuer".to_owned(),
            signaling: vec![provider_signaling_endpoint(
                "provider.example",
                "wss://signal.provider.example/ws".to_owned(),
                0,
            )],
            ice: vec![
                IceEndpoint {
                    urls: vec!["stun:stun.provider.example:3478".to_owned()],
                    credential_audience: None,
                },
                IceEndpoint {
                    urls: vec!["turns:turn.provider.example:5349".to_owned()],
                    credential_audience: Some(TURN_CREDENTIAL_AUDIENCE.to_owned()),
                },
            ],
            apps_base: "https://provider.example/actr/apps/".to_owned(),
        }
    }

    fn base_document(defaults: &ProviderEndpoints) -> Value {
        json!({
            "issuer": { "url": defaults.issuer_url },
            "provider": {
                "id": defaults.provider_id,
                "signaling": defaults.signaling,
                "ice": defaults.ice,
            }
        })
    }

    #[test]
    fn empty_signaling_override_inherits_provider_defaults() {
        let defaults = defaults();
        let mut document = base_document(&defaults);
        let overrides = ConnectionOverrides {
            signaling_urls: Some(Vec::new()),
            ..Default::default()
        };
        overrides.validate().expect("empty signaling list is valid");
        overrides.apply(&mut document, &defaults);

        assert_eq!(document["provider"]["signaling"], json!(defaults.signaling));
        assert!(document.get(OVERRIDES_MEMBER).is_none());
    }

    #[test]
    fn turn_override_uses_fixed_actr_turn_audience() {
        let defaults = defaults();
        let mut document = base_document(&defaults);
        let overrides = ConnectionOverrides {
            turn_urls: Some(vec!["turns:custom.turn.example:5349".to_owned()]),
            ..Default::default()
        };
        overrides.validate().expect("valid turn url");
        overrides.apply(&mut document, &defaults);

        let ice: Vec<IceEndpoint> =
            serde_json::from_value(document["provider"]["ice"].clone()).expect("ice");
        assert_eq!(
            ice,
            vec![
                IceEndpoint {
                    urls: vec!["stun:stun.provider.example:3478".to_owned()],
                    credential_audience: None,
                },
                IceEndpoint {
                    urls: vec!["turns:custom.turn.example:5349".to_owned()],
                    credential_audience: Some("actr.turn".to_owned()),
                },
            ]
        );
        assert_eq!(document[OVERRIDES_MEMBER], json!(["turn"]));
    }

    #[test]
    fn rejects_custom_turn_audience_field_and_invalid_turn_scheme() {
        assert!(
            serde_json::from_value::<ConnectionOverrides>(json!({
                "turn": [{"urls": ["turns:turn.example:5349"], "credential_audience": "notes.turn"}]
            }))
            .is_err()
        );

        let invalid = ConnectionOverrides {
            turn_urls: Some(vec!["stun:stun.example:3478".to_owned()]),
            ..Default::default()
        };
        let error = invalid.validate().expect_err("rejects stun in turn_urls");
        assert!(error.contains("TURN URL"));
    }
}
