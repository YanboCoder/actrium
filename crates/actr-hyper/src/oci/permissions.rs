//! Apply signed package permissions and deployment grants to OCI Host operations.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use actr_config::{OciActrGrant, OciHttpsGrant, OciRuntimeConfig, lock::LockFile};
use actr_framework::Dest;
use actr_pack::egress::{ActrPermission, HttpsPermission, PackagePrivacyContract};
use actr_protocol::oci::{HostOperation, HostRequest};
use actr_protocol::{ActrError, ActrId, ActrResult, ActrType, PayloadType};
use bytes::Bytes;
use prost::Message;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::context::RuntimeContext;
use crate::egress::{
    EgressBroker, EgressOperation, EgressPermit, EgressPolicy, EgressRequest, run_permitted,
};
use crate::request_scope::RequestScope;
use crate::transport::RpcDeadline;
use crate::workload::InvocationContext;

mod https_stream;
use https_stream::STREAM_LIFETIME;
pub(super) use https_stream::{HttpsStreams, StreamAccess};

const BODY_LIMIT: usize = 64 * 1024;
const STREAM_BODY_LIMIT: usize = 3 * 1024 * 1024;
const RESPONSE_LIMIT: usize = 256 * 1024;
const EGRESS_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn host_request_body_limit(operation: HostOperation) -> usize {
    match operation {
        HostOperation::HttpsStreamOpen => STREAM_BODY_LIMIT,
        _ => BODY_LIMIT,
    }
}

pub(super) fn read_https_stream(
    https_streams: &HttpsStreams,
    invocation: &InvocationContext,
    request: &HostRequest,
) -> ActrResult<(Vec<u8>, Arc<StreamAccess>)> {
    let (batch, access) = https_streams.read(invocation, &request.stream_id, request.cursor)?;
    Ok((batch.encode_to_vec(), access))
}

pub(super) struct Permissions {
    deployment: Arc<OciRuntimeConfig>,
    policy: Arc<dyn EgressPolicy>,
    https: EgressBroker,
    package_digest: String,
    contract_digest: String,
    actr: BTreeMap<String, ScopedDependency>,
}

struct ScopedDependency {
    permission: ActrPermission,
    lock: actr_config::lock::LockedDependency,
}

impl Permissions {
    pub(super) fn validate_required_https(
        deployment: &OciRuntimeConfig,
        contract: &PackagePrivacyContract,
        has_custom_policy: bool,
    ) -> anyhow::Result<()> {
        use anyhow::Context as _;

        for (alias, rule) in &contract.egress.https {
            if !rule.required {
                continue;
            }
            let grant = if rule.streaming {
                stream_headers(deployment, alias, rule).map(|_| ())
            } else if !has_custom_policy {
                matching_https_grant(
                    deployment,
                    alias,
                    &rule.url,
                    &rule.method,
                    &rule.data_classes,
                    false,
                )
                .map(|_| ())
            } else {
                continue;
            };
            grant.with_context(|| {
                format!("invalid deployment grant for required HTTPS terminal {alias}")
            })?;
        }
        Ok(())
    }

    pub fn new(
        deployment: Arc<OciRuntimeConfig>,
        custom: Option<Arc<dyn EgressPolicy>>,
        digest: String,
        contract: PackagePrivacyContract,
        lock: Option<&LockFile>,
    ) -> Self {
        let actr = lock
            .into_iter()
            .flat_map(|lock| &lock.dependencies)
            .filter_map(|entry| {
                let permission = contract.egress.actr.get(&entry.alias)?;
                Some((
                    entry.alias.clone(),
                    ScopedDependency {
                        permission: ActrPermission {
                            rpc_routes: permission.rpc_routes.clone(),
                            data_classes: permission.data_classes.clone(),
                            target_actr_type: permission.target_actr_type.clone(),
                        },
                        lock: entry.clone(),
                    },
                ))
            })
            .collect();
        let policy = custom.unwrap_or_else(|| Arc::new(FilePolicy(Arc::clone(&deployment))));
        let contract_digest = contract.sha256.clone();
        let https = EgressBroker::new(Arc::clone(&policy), digest.clone(), contract, lock);
        Self {
            deployment,
            policy,
            https,
            package_digest: digest,
            contract_digest,
            actr,
        }
    }

    pub async fn handle(
        &self,
        request: HostRequest,
        context: RuntimeContext,
        invocation: InvocationContext,
        scope: Arc<RequestScope>,
        https_streams: &HttpsStreams,
    ) -> ActrResult<Vec<u8>> {
        if !scope.is_active() {
            return Err(ActrError::TimedOut);
        }
        let operation = request.operation();
        if request.payload.len() > host_request_body_limit(operation) {
            return Err(denied("OCI request exceeds the egress payload limit"));
        }
        match operation {
            HostOperation::Https => {
                return self
                    .https
                    .https_request(
                        &invocation,
                        &request.alias,
                        request.payload,
                        Some(&scope),
                        Arc::new(OnceLock::new()),
                    )
                    .await;
            }
            HostOperation::HttpsStreamOpen => {
                let rule = self.https.streaming_rule(&request.alias)?;
                let headers = stream_headers(&self.deployment, &request.alias, rule)?;
                let permit = self
                    .https
                    .authorize_https(&invocation, &request.alias, rule, true)?;
                return https_streams
                    .open(&invocation, rule.clone(), headers, permit, request.payload)
                    .map(String::into_bytes);
            }
            _ => {}
        }

        let (dependency, permit) = self.bind(&request, &invocation, operation)?;
        let target = permit
            .target
            .clone()
            .ok_or_else(|| denied("OCI Actr target is not bound"))?;
        if target == invocation.self_id || target.realm != invocation.self_id.realm {
            return Err(denied(
                "OCI Actr target is outside the permitted Realm or is the caller",
            ));
        }
        let operation_deadline = if request.timeout_ms > 0 {
            Instant::now() + EGRESS_TIMEOUT.min(Duration::from_millis(request.timeout_ms as u64))
        } else {
            Instant::now() + EGRESS_TIMEOUT
        };
        let deadline = permit
            .expires_at
            .min(operation_deadline)
            .min(scope.deadline());
        let dispatch_id = OnceLock::new();
        let route = request.route;
        let payload = Bytes::from(request.payload);

        let call = async {
            match operation {
                HostOperation::Call => {
                    let bytes = context
                        .call_raw_with_deadline(
                            &Dest::Peer(target),
                            route,
                            PayloadType::RpcReliable,
                            payload,
                            RpcDeadline::at(deadline),
                            Some(&dispatch_id),
                        )
                        .await?;
                    if bytes.len() > RESPONSE_LIMIT {
                        return Err(ActrError::DeliveryUncertain {
                            operation_id: dispatch_id
                                .get()
                                .cloned()
                                .unwrap_or_else(|| invocation.request_id.clone()),
                            cause: "OCI Actr response exceeds its limit".into(),
                        });
                    }
                    Ok(bytes.to_vec())
                }
                HostOperation::Tell => {
                    context
                        .tell_raw_with_deadline(
                            &Dest::Peer(target),
                            route,
                            PayloadType::RpcReliable,
                            payload,
                            RpcDeadline::at(deadline),
                            Some(&dispatch_id),
                        )
                        .await?;
                    Ok(Vec::new())
                }
                HostOperation::Resolve => {
                    Ok(ActrType::from_string_repr(&dependency.lock.actr_type)
                        .map_err(|error| ActrError::Internal(error.to_string()))?
                        .encode_to_vec())
                }
                HostOperation::Discover => {
                    let actr_type = ActrType::from_string_repr(&dependency.lock.actr_type)
                        .map_err(|error| ActrError::Internal(error.to_string()))?;
                    let discovered = context.discover_service(&actr_type).await?;
                    if discovered != target {
                        return Err(denied("discovery did not resolve the authorized OCI Actr"));
                    }
                    Ok(target.encode_to_vec())
                }
                _ => Err(denied("unknown OCI host operation")),
            }
        };
        run_permitted(&permit, deadline, Some(&scope), Some(&dispatch_id), call).await
    }

    fn bind<'a>(
        &'a self,
        request: &HostRequest,
        invocation: &InvocationContext,
        operation: HostOperation,
    ) -> ActrResult<(&'a ScopedDependency, EgressPermit)> {
        let mut matches = self.actr.iter().filter_map(|(alias, dependency)| {
            if !request.alias.is_empty() && request.alias != *alias {
                return None;
            }
            if request
                .actr_type
                .as_ref()
                .is_some_and(|actr_type| actr_type.to_string_repr() != dependency.lock.actr_type)
            {
                return None;
            }
            let package_sha256 = dependency.lock.package_sha256.as_deref()?;
            let permit = dependency.permission.rpc_routes.iter().find_map(|route| {
                let allowed = match operation {
                    HostOperation::Call | HostOperation::Tell => route == &request.route,
                    HostOperation::Resolve => !request.alias.is_empty(),
                    HostOperation::Discover => request.actr_type.is_some(),
                    _ => false,
                };
                if !allowed {
                    return None;
                }
                let authorization = EgressRequest {
                    invocation,
                    source_package_sha256: &self.package_digest,
                    privacy_contract_sha256: &self.contract_digest,
                    data_classes: &dependency.permission.data_classes,
                    alias,
                    operation: EgressOperation::Actr {
                        route,
                        target_package_sha256: package_sha256,
                        target_actr_type: &dependency.lock.actr_type,
                        contract_fingerprint: &dependency.lock.fingerprint,
                    },
                };
                let permit = self.policy.authorize(authorization).ok()?;
                let target = permit.target.as_ref()?;
                if request
                    .target
                    .as_ref()
                    .is_some_and(|requested| requested != target)
                {
                    return None;
                }
                if operation == HostOperation::Tell {
                    let (grant, _) =
                        matching_actr_grant(&self.deployment, authorization, Some(target)).ok()?;
                    if !grant.allow_tell {
                        return None;
                    }
                }
                Some(permit)
            })?;
            Some((dependency, permit))
        });
        let first = matches
            .next()
            .ok_or_else(|| denied("OCI dependency or operation is not authorized"))?;
        if matches.next().is_some() {
            return Err(denied(
                "OCI request matches more than one authorized dependency",
            ));
        }
        Ok(first)
    }
}

struct FilePolicy(Arc<OciRuntimeConfig>);

impl EgressPolicy for FilePolicy {
    fn authorize(&self, request: EgressRequest<'_>) -> ActrResult<EgressPermit> {
        if self.0.package_sha256 != request.source_package_sha256 {
            return Err(denied("OCI egress grant does not match the source package"));
        }
        let (target, duration) = match request.operation {
            EgressOperation::Https {
                url,
                method,
                streaming,
                ..
            } => {
                matching_https_grant(
                    &self.0,
                    request.alias,
                    url,
                    method,
                    request.data_classes,
                    streaming,
                )?;
                (
                    None,
                    if streaming {
                        STREAM_LIFETIME
                    } else {
                        EGRESS_TIMEOUT
                    },
                )
            }
            EgressOperation::Actr { .. } => (
                Some(matching_actr_grant(&self.0, request, None)?.1),
                EGRESS_TIMEOUT,
            ),
        };
        Ok(EgressPermit {
            expires_at: Instant::now() + duration,
            revocation: CancellationToken::new(),
            target,
        })
    }

    fn authorize_inbound(
        &self,
        _: &InvocationContext,
        _: &str,
        _: &str,
        _: &str,
    ) -> ActrResult<()> {
        Ok(())
    }
}

fn stream_headers(
    deployment: &OciRuntimeConfig,
    alias: &str,
    rule: &HttpsPermission,
) -> ActrResult<reqwest::header::HeaderMap> {
    let grant = matching_https_grant(
        deployment,
        alias,
        &rule.url,
        &rule.method,
        &rule.data_classes,
        true,
    )?;
    https_stream::headers(rule, grant)
}

fn matching_https_grant<'a>(
    deployment: &'a OciRuntimeConfig,
    alias: &str,
    url: &str,
    method: &str,
    data_classes: &[String],
    streaming: bool,
) -> ActrResult<&'a OciHttpsGrant> {
    let mut grants = deployment.https.iter().filter(|grant| {
        grant.alias == alias
            && grant.url == url
            && grant.method == method
            && (!streaming || grant.allow_stream)
            && data_classes
                .iter()
                .all(|class| grant.data_classes.contains(class))
    });
    let grant = grants
        .next()
        .ok_or_else(|| denied("HTTPS terminal is outside the OCI deployment grant"))?;
    if streaming && grants.next().is_some() {
        return Err(denied(
            "HTTPS stream matches more than one deployment grant",
        ));
    }
    Ok(grant)
}

fn matching_actr_grant<'a>(
    deployment: &'a OciRuntimeConfig,
    request: EgressRequest<'_>,
    target: Option<&ActrId>,
) -> ActrResult<(&'a OciActrGrant, ActrId)> {
    let EgressOperation::Actr {
        route,
        target_package_sha256,
        target_actr_type,
        contract_fingerprint,
    } = request.operation
    else {
        return Err(denied("expected an Actr grant"));
    };
    for grant in &deployment.actrs {
        if grant.alias == request.alias
            && grant.package_sha256 == target_package_sha256
            && grant.contract_fingerprint == contract_fingerprint
            && grant.actr_type == target_actr_type
            && grant.routes.iter().any(|allowed| allowed == route)
            && request
                .data_classes
                .iter()
                .all(|class| grant.data_classes.contains(class))
        {
            let granted = ActrId::from_string_repr(&grant.target)
                .map_err(|_| denied("OCI deployment has an invalid Actr ID"))?;
            if target.is_none_or(|target| target == &granted) {
                return Ok((grant, granted));
            }
        }
    }
    Err(denied(
        "Actr route or target is outside the OCI deployment grant",
    ))
}

fn denied(message: &str) -> ActrError {
    ActrError::PermissionDenied(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use actr_config::lock::LockedDependency;
    use actr_pack::egress::EgressPermissions;

    fn settings() -> OciRuntimeConfig {
        toml::from_str(
            r#"
syd-oci = "/unused"
umoci = "/unused"
bubblewrap = "/unused"
supervisor = "/unused"
state-dir = "/unused"
image-dir = "/unused"
policy = "/unused"
cgroup-parent = "/unused"
package-sha256 = "source-digest"
"#,
        )
        .unwrap()
    }

    #[test]
    fn required_sse_terminal_uses_the_same_deployment_grant_as_open() {
        let mut settings = settings();
        let rule = HttpsPermission {
            url: "https://example.org/events".into(),
            method: "POST".into(),
            required: true,
            data_classes: vec!["public".into()],
            streaming: true,
            bearer: true,
        };
        let mut contract = PackagePrivacyContract {
            sha256: "privacy-digest".into(),
            dependency_digests: BTreeMap::new(),
            egress: EgressPermissions {
                https: BTreeMap::from([("events".into(), rule.clone())]),
                ..Default::default()
            },
        };
        settings.https.push(OciHttpsGrant {
            alias: "events".into(),
            url: rule.url.clone(),
            method: rule.method.clone(),
            data_classes: rule.data_classes.clone(),
            allow_stream: false,
            bearer_token_env: None,
        });

        assert!(Permissions::validate_required_https(&settings, &contract, false).is_err());
        settings.https[0].allow_stream = true;
        assert!(Permissions::validate_required_https(&settings, &contract, false).is_err());
        assert!(Permissions::validate_required_https(&settings, &contract, true).is_err());

        contract.egress.https.get_mut("events").unwrap().bearer = false;
        assert!(Permissions::validate_required_https(&settings, &contract, false).is_ok());
        settings.https.push(settings.https[0].clone());
        assert!(Permissions::validate_required_https(&settings, &contract, false).is_err());
    }

    #[test]
    fn tell_requires_the_grant_for_the_requested_route_and_target() {
        let mut settings = settings();
        let peer = ActrId {
            realm: "test@example.com".into(),
            serial_number: 2,
        };
        let other = ActrId {
            serial_number: 3,
            ..peer.clone()
        };
        let actr_type = "local/Echo@1.0.0";
        let talk = "echo.Echo.Talk";
        let ping = "echo.Echo.Ping";
        let grant = OciActrGrant {
            alias: "echo".into(),
            target: peer.to_string_repr(),
            actr_type: actr_type.into(),
            package_sha256: "target-digest".into(),
            contract_fingerprint: "fingerprint".into(),
            routes: vec![talk.into()],
            data_classes: vec!["public".into()],
            allow_tell: true,
        };
        settings.actrs = vec![
            grant.clone(),
            OciActrGrant {
                routes: vec![ping.into()],
                allow_tell: false,
                ..grant.clone()
            },
            OciActrGrant {
                routes: vec![ping.into()],
                target: other.to_string_repr(),
                ..grant
            },
        ];
        let lock = LockFile {
            metadata: None,
            dependencies: vec![LockedDependency {
                name: "Echo".into(),
                alias: "echo".into(),
                actr_type: actr_type.into(),
                package_sha256: Some("target-digest".into()),
                description: None,
                fingerprint: "fingerprint".into(),
                published_at: None,
                tags: vec![],
                cached_at: "2026-01-01T00:00:00Z".into(),
                files: vec![],
            }],
        };
        let contract = PackagePrivacyContract {
            sha256: "privacy-digest".into(),
            dependency_digests: BTreeMap::new(),
            egress: EgressPermissions {
                https: BTreeMap::new(),
                actr: BTreeMap::from([(
                    "echo".into(),
                    ActrPermission {
                        rpc_routes: vec![talk.into(), ping.into()],
                        data_classes: vec!["public".into()],
                        target_actr_type: actr_type.into(),
                    },
                )]),
            },
        };
        let permissions = Permissions::new(
            Arc::new(settings),
            None,
            "source-digest".into(),
            contract,
            Some(&lock),
        );
        let invocation = InvocationContext {
            self_id: ActrId {
                serial_number: 1,
                ..peer.clone()
            },
            caller_id: None,
            request_id: "test".into(),
        };
        let request = |route: &str| HostRequest {
            alias: "echo".into(),
            route: route.into(),
            target: Some(peer.clone()),
            ..HostRequest::default()
        };
        assert!(
            permissions
                .bind(&request(talk), &invocation, HostOperation::Tell)
                .is_ok()
        );
        assert!(
            permissions
                .bind(&request(ping), &invocation, HostOperation::Call)
                .is_ok()
        );
        assert!(matches!(
            permissions.bind(&request(ping), &invocation, HostOperation::Tell),
            Err(ActrError::PermissionDenied(_))
        ));
    }
}
