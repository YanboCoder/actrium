//! `POST /issuer/membership`: Realm membership requests
//! (`actr/protocols/realm-membership.md` section 4).
//!
//! Each request is an Actr management envelope signed by a Realm client
//! key; `join` is signed by the key it registers. Checks run in the order
//! of section 4.3 so an unauthenticated caller learns nothing about the
//! Realm: envelope, signing key or invite, then role, then target.

use actr_protocol::realm_membership::{
    MAX_LABEL_CHARS, MembershipOp, MembershipRequest, Role, invite_secret_hash,
};
use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use platform::realm::membership::{self, Code, MembershipError, Signer};
use platform::realm::{
    AppPackageReleaseRecord, AppProfileRecord, MembershipMode, Realm, RealmError,
};
use serde_json::{Value, json};

use crate::app_profile::{ProfileChange, ProfileError};
use crate::handlers::{IssuerState, expected_provider_id};

fn fail<T>(code: Code, message: impl Into<String>) -> Result<T, MembershipError> {
    Err(MembershipError::new(code, message))
}

pub(crate) async fn post_membership(
    State(state): State<IssuerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let no_store = [(header::CACHE_CONTROL, "no-store")];
    match handle(&state, &headers, &body).await {
        Ok(reply) => (no_store, Json(reply)).into_response(),
        Err(error) => {
            if error.code == Code::Unavailable {
                platform::recording::warn!("Membership request failed: {}", error.message);
            }
            let status =
                StatusCode::from_u16(error.code.status()).unwrap_or(StatusCode::BAD_REQUEST);
            let mut body = json!({ "error": error.code.as_str(), "message": error.message });
            if let Some(seconds) = error.retry_after_secs {
                body["retry_after_secs"] = json!(seconds);
            }
            let mut response = (status, no_store, Json(body)).into_response();
            if let Some(seconds) = error.retry_after_secs {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, seconds.into());
            }
            response
        }
    }
}

async fn handle(
    state: &IssuerState,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Value, MembershipError> {
    let invalid = |error: &dyn std::fmt::Display| {
        MembershipError::new(Code::InvalidRequest, error.to_string())
    };
    let request = MembershipRequest::parse(body).map_err(|e| invalid(&e))?;
    let provider = expected_provider_id(state, &request.realm, &request.provider_id, headers).await;
    request
        .check(&provider, Utc::now())
        .map_err(|e| invalid(&e))?;
    let expires_at = chrono::DateTime::parse_from_rfc3339(&request.expires_at)
        .map_err(|e| invalid(&e))?
        .timestamp();

    if request.op == MembershipOp::Join {
        return join(state, &request, expires_at).await;
    }

    let unknown = || MembershipError::new(Code::ClientUnknown, "unknown Realm client key");
    let key = membership::client_key(&request.realm, request.signer_key_id())
        .await?
        .ok_or_else(unknown)?;
    request.verify(&key.public_key).map_err(|_| unknown())?;
    let signer = membership::authenticate(key).await?;
    use_nonce(&request.nonce, expires_at).await?;

    match request.op {
        MembershipOp::Join => unreachable!("handled above"),
        MembershipOp::CreateInvite => {
            let invite_expires_at = request
                .invite_expires_at
                .as_deref()
                .ok_or_else(|| invalid(&"create_invite needs invite_expires_at"))?;
            let invite_expires_at = chrono::DateTime::parse_from_rfc3339(invite_expires_at)
                .map_err(|e| invalid(&e))?
                .timestamp();
            membership::create_invite(
                &signer,
                request.role,
                request.member_id.as_deref(),
                invite_expires_at,
                state.limits,
            )
            .await
            .map(|invite| invite.to_json())
        }
        MembershipOp::RevokeInvite => {
            let invite_id = required(&request.invite_id, "invite_id")?;
            membership::revoke_invite(&signer, invite_id).await
        }
        MembershipOp::ListMembers => membership::list_members(&request.realm, Some(&signer)).await,
        MembershipOp::RevokeClient => {
            let key_id = required(&request.key_id, "key_id")?;
            membership::revoke_client(&signer, key_id).await
        }
        MembershipOp::RemoveMember => {
            let member_id = required(&request.member_id, "member_id")?;
            membership::remove_member(&signer, member_id).await
        }
        MembershipOp::SetRole => {
            let member_id = required(&request.member_id, "member_id")?;
            let role = request
                .role
                .ok_or_else(|| invalid(&"set_role needs role"))?;
            membership::set_role(&signer, member_id, role).await
        }
        MembershipOp::TransferOwner => {
            let member_id = required(&request.member_id, "member_id")?;
            let previous = request.previous_owner_role.unwrap_or(Role::Editor);
            membership::transfer_owner(&signer, member_id, previous).await
        }
        MembershipOp::Leave => membership::leave(&signer).await,
        MembershipOp::UpdateRealm | MembershipOp::UpdateFront | MembershipOp::SwitchService => {
            update_realm(state, &signer, &request).await
        }
    }
}

fn required<'a>(value: &'a Option<String>, member: &str) -> Result<&'a str, MembershipError> {
    value
        .as_deref()
        .ok_or_else(|| MembershipError::new(Code::InvalidRequest, format!("{member} is missing")))
}

async fn use_nonce(nonce: &str, expires_at: i64) -> Result<(), MembershipError> {
    match platform::realm::management::use_nonce(nonce, expires_at).await {
        Ok(true) => Ok(()),
        Ok(false) => fail(Code::InvalidRequest, "nonce was already used"),
        Err(error) => fail(Code::Unavailable, error.to_string()),
    }
}

/// An active, open Realm records the signed request's nonce before either join path.
/// All other joins require a matching invitation before recording the nonce.
async fn join(
    state: &IssuerState,
    request: &MembershipRequest,
    expires_at: i64,
) -> Result<Value, MembershipError> {
    let invalid = |error: &dyn std::fmt::Display| {
        MembershipError::new(Code::InvalidRequest, error.to_string())
    };
    let public_key = request.verify_join().map_err(|e| invalid(&e))?;
    let label = request.label.clone().unwrap_or_default();
    if label.chars().count() > MAX_LABEL_CHARS {
        return fail(
            Code::InvalidRequest,
            format!("label has more than {MAX_LABEL_CHARS} characters"),
        );
    }
    let open = Realm::get(&request.realm)
        .await?
        .is_some_and(|realm| realm.is_active() && realm.policy.membership == MembershipMode::Open);
    if open {
        use_nonce(&request.nonce, expires_at).await?;
    }
    let mut owner_device_only = false;
    let invited = async {
        let secret = request
            .invite
            .as_deref()
            .ok_or_else(|| invalid(&"join needs invite"))?;
        let secret_hash = invite_secret_hash(secret).map_err(|e| invalid(&e))?;
        let Some((realm, strict)) = membership::locate_invite(&secret_hash).await? else {
            return fail(Code::InviteUnknown, "no such invite");
        };
        owner_device_only = strict;
        if realm != request.realm {
            return fail(
                Code::InviteRealmMismatch,
                "the invite belongs to another Realm",
            );
        }
        if !open {
            use_nonce(&request.nonce, expires_at).await?;
        }
        membership::join_with_mode(
            &request.realm,
            &secret_hash,
            &public_key,
            &label,
            state.limits,
            state.invite_mode,
        )
        .await
    }
    .await;
    match invited {
        Err(error)
            if open
                && !owner_device_only
                && matches!(
                    error.code,
                    Code::InvalidRequest
                        | Code::InviteUnknown
                        | Code::InviteRealmMismatch
                        | Code::InviteExpired
                        | Code::InviteUsed
                        | Code::InviteRevoked
                        | Code::Conflict
                        | Code::MemberRemoved
                ) =>
        {
            membership::join_open(&request.realm, &public_key, &label, state.limits).await
        }
        result => result,
    }
}

/// `update_realm`: the owner updates or retires a Realm under this Actr Facility
/// Provider's domain, whose App Profile Loran signs. The ownership is
/// checked again where the signed Profile is stored.
async fn update_realm(
    state: &IssuerState,
    signer: &Signer,
    request: &MembershipRequest,
) -> Result<Value, MembershipError> {
    if signer.role != Role::Owner {
        return fail(Code::Forbidden, "only the owner may update the Realm");
    }
    let Some(profiles) = state
        .profiles
        .as_ref()
        .filter(|profiles| profiles.holds_key_for(&signer.realm))
    else {
        return fail(
            Code::Forbidden,
            "the Realm signing key holder updates this Realm",
        );
    };
    match platform::realm::Realm::get(&signer.realm).await? {
        Some(realm) if realm.is_active() => {}
        _ => return fail(Code::RealmUnavailable, "the Realm is not active"),
    }
    if let Some(update) = request
        .front_update
        .as_ref()
        .or(request.service_update.as_ref())
    {
        let Some(selection) = &request.selection else {
            return fail(
                Code::InvalidRequest,
                "a package release needs a complete selection",
            );
        };
        if request.status.is_some() || request.display_name.is_some() {
            return fail(
                Code::InvalidRequest,
                "a package release only changes the selection",
            );
        }
        let realm = &signer.realm;
        if let Some(receipt) = AppPackageReleaseRecord::get(realm, update, selection).await? {
            return Ok(receipt.reply(realm, update)?);
        }
        let issued = profiles
            .issue(
                realm,
                ProfileChange {
                    selection: Some(selection.clone()),
                    owner: Some(signer.clone()),
                    front_update: request.front_update.clone(),
                    service_update: request.service_update.clone(),
                    ..Default::default()
                },
            )
            .await;
        if let Err(error) = issued {
            match error {
                ProfileError::Realm(RealmError::Conflict(message)) => {
                    if let Some(receipt) =
                        AppPackageReleaseRecord::get(realm, update, selection).await?
                    {
                        return Ok(receipt.reply(realm, update)?);
                    }
                    return fail(Code::Conflict, message);
                }
                ProfileError::Invalid(message) => return fail(Code::InvalidRequest, message),
                ProfileError::Realm(RealmError::Membership(error)) => return Err(error),
                error => return fail(Code::Unavailable, error.to_string()),
            }
        }
        let Some(receipt) = AppPackageReleaseRecord::get(realm, update, selection).await? else {
            return fail(Code::Unavailable, "package release receipt missing");
        };
        platform::recording::info!(
            "Realm {realm}: {:?} operation {} accepted at sequence {}",
            request.op,
            update.operation_id,
            receipt.sequence
        );
        return Ok(receipt.reply(realm, update)?);
    }
    let change = match request.status.as_deref() {
        Some("retired") => {
            if request.selection.is_some() || request.display_name.is_some() {
                return fail(
                    Code::InvalidRequest,
                    "status retired excludes package selection and display_name",
                );
            }
            ProfileChange {
                retire: true,
                owner: Some(signer.clone()),
                ..Default::default()
            }
        }
        Some(status) => {
            return fail(
                Code::InvalidRequest,
                format!("status may only be retired, not {status}"),
            );
        }
        None if request.selection.is_none() && request.display_name.is_none() => {
            return fail(
                Code::InvalidRequest,
                "update_realm needs a package selection, display_name or status",
            );
        }
        None => ProfileChange {
            selection: request.selection.clone(),
            display_name: request.display_name.clone(),
            owner: Some(signer.clone()),
            ..Default::default()
        },
    };
    profiles
        .issue(&signer.realm, change)
        .await
        .map_err(|error| match error {
            ProfileError::Invalid(message) => MembershipError::new(Code::InvalidRequest, message),
            ProfileError::Realm(RealmError::Membership(error)) => error,
            ProfileError::Realm(RealmError::Retired) => {
                MembershipError::new(Code::RealmUnavailable, "the Realm is retired")
            }
            error => MembershipError::new(Code::Unavailable, error.to_string()),
        })?;
    let sequence = AppProfileRecord::get(&signer.realm)
        .await?
        .map_or(0, |record| record.sequence);
    Ok(json!({ "realm": signer.realm, "sequence": sequence }))
}
