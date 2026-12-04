use super::*;
use crate::util::test_utils::utils::setup_test_db;
use actr_protocol::realm_membership::client_key_id;
use serial_test::serial;

const REALM: &str = "k7m2q9xh@acme.com";

#[tokio::test]
#[serial]
async fn console_registration_never_replaces_owner_and_console_invites_are_single_use() {
    let owner = realm_with_owner().await;
    let recovery = issue_owner_invite(REALM, BY_OPERATOR).await.unwrap();
    let recovery = invite_secret_hash(&secret_of(&recovery)).unwrap();
    assert_eq!(
        code(join_owner_device(REALM, &recovery, &key(2), "", LIMITS, OwnerDevice::First).await),
        Code::Conflict
    );
    assert_eq!(signer(1).await, owner);

    let invite = create_invite(
        &owner,
        None,
        Some(&owner.member_id),
        now_secs() + 600,
        LIMITS,
    )
    .await
    .unwrap();
    let hash = invite_secret_hash(&secret_of(&invite)).unwrap();
    sqlx::query("UPDATE realm_invite SET owner_device_only=1,expires_at=? WHERE secret_hash=?")
        .bind(now_secs() - 1)
        .bind(&hash)
        .execute(get_database().get_pool())
        .await
        .unwrap();
    let redeem = async |public_key| {
        join_with_mode(
            REALM,
            &hash,
            &public_key,
            "",
            LIMITS,
            DevJoinMode::ReusableInvite,
        )
        .await
    };
    assert_eq!(code(redeem(key(2)).await), Code::InviteExpired);
    sqlx::query("UPDATE realm_invite SET expires_at=? WHERE secret_hash=?")
        .bind(now_secs() + 600)
        .bind(&hash)
        .execute(get_database().get_pool())
        .await
        .unwrap();
    let reply = redeem(key(2)).await.unwrap();
    assert_eq!(reply["member_id"], owner.member_id);
    assert_eq!(reply["role"], "owner");
    assert_eq!(redeem(key(2)).await.unwrap(), reply);
    assert_eq!(code(redeem(key(3)).await), Code::InviteUsed);
}

#[tokio::test]
#[serial]
async fn open_admission_is_idempotent_and_enforces_revocation_and_quotas() {
    let owner = realm_with_owner().await;
    Realm::set_unsigned_policy(
        REALM,
        RealmPolicy {
            membership: MembershipMode::Open,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let public_key = key(2);
    let (a, b) = tokio::join!(
        join_open(REALM, &public_key, "a", LIMITS),
        join_open(REALM, &public_key, "b", LIMITS),
    );
    let joined = a.unwrap();
    assert_eq!(joined, b.unwrap());
    let again = join_open(REALM, &key(2), "retry", LIMITS).await.unwrap();
    assert_eq!(again, joined);
    assert_eq!(again["role"], "viewer");
    let viewer = join_open(REALM, &key(3), "viewer", LIMITS).await.unwrap();
    assert_eq!(viewer["role"], "viewer");
    assert_eq!(
        code(join_open(REALM, &key(4), "", LIMITS).await),
        Code::Quota
    );
    revoke_client(&owner, &client_key_id(&key(2)))
        .await
        .unwrap();
    assert_eq!(
        code(join_open(REALM, &key(2), "", LIMITS).await),
        Code::ClientRevoked
    );
    remove_member(&owner, viewer["member_id"].as_str().unwrap())
        .await
        .unwrap();
    assert!(join_open(REALM, &key(3), "", LIMITS).await.is_err());
    assert_eq!(
        code(join_open("missing@acme.com", &key(5), "", LIMITS).await),
        Code::RealmUnavailable
    );
    sqlx::query("UPDATE realm SET status = 'retired' WHERE name = ?")
        .bind(REALM)
        .execute(get_database().get_pool())
        .await
        .unwrap();
    assert_eq!(
        code(join_open(REALM, &key(1), "", LIMITS).await),
        Code::RealmUnavailable
    );
}

#[tokio::test]
#[serial]
async fn open_join_rate_is_rolling_and_retries_do_not_consume_it() {
    let owner = realm_with_owner().await;
    let policy = RealmPolicy {
        membership: MembershipMode::Open,
        open_joins_per_minute: std::num::NonZeroU32::new(1),
        ..Default::default()
    };
    Realm::set_unsigned_policy(REALM, policy).await.unwrap();
    let first = join_open(REALM, &key(2), "", LIMITS).await.unwrap();
    assert_eq!(join_open(REALM, &key(2), "", LIMITS).await.unwrap(), first);
    remove_member(&owner, first["member_id"].as_str().unwrap())
        .await
        .unwrap();
    let refused = join_open(REALM, &key(3), "", LIMITS).await.unwrap_err();
    assert_eq!(refused.code, Code::JoinRateLimited);
    assert!((1..=60).contains(&refused.retry_after_secs.unwrap()));
    sqlx::query("UPDATE realm_open_join SET admitted_at = admitted_at - 60 WHERE realm=?")
        .bind(REALM)
        .execute(get_database().get_pool())
        .await
        .unwrap();
    assert_eq!(
        join_open(REALM, &key(3), "", LIMITS).await.unwrap()["role"],
        "viewer"
    );
}

#[tokio::test]
#[serial]
async fn reusable_admission_keeps_invitations_revocable_and_checks_expiry() {
    let owner = realm_with_owner().await;
    let invitation = create_invite(&owner, Some(Role::Editor), None, now_secs() + 3600, LIMITS)
        .await
        .unwrap();
    let hash = invite_secret_hash(&secret_of(&invitation)).unwrap();
    let redeem = |seed| {
        let hash = &hash;
        async move {
            join_with_mode(
                REALM,
                hash,
                &key(seed),
                "",
                LIMITS,
                DevJoinMode::ReusableInvite,
            )
            .await
        }
    };
    let first = redeem(2).await.unwrap();
    let second = redeem(3).await.unwrap();
    assert_ne!(first["member_id"], second["member_id"]);
    assert_eq!(first, redeem(2).await.unwrap());
    revoke_client(&owner, &client_key_id(&key(2)))
        .await
        .unwrap();
    assert_eq!(code(redeem(2).await), Code::ClientRevoked);
    sqlx::query("UPDATE realm_invite SET expires_at = 1 WHERE invite_id = ?")
        .bind(&invitation.invite_id)
        .execute(get_database().get_pool())
        .await
        .unwrap();
    assert_eq!(code(redeem(4).await), Code::InviteExpired);
    revoke_invite(&owner, &invitation.invite_id).await.unwrap();
    assert_eq!(code(redeem(4).await), Code::InviteRevoked);
}

#[tokio::test]
#[serial]
async fn reusable_owner_client_invites_preserve_other_devices_and_recovery_stays_single_use() {
    let owner = realm_with_owner().await;
    let invitation = create_invite(
        &owner,
        None,
        Some(&owner.member_id),
        now_secs() + 3600,
        LIMITS,
    )
    .await
    .unwrap();
    let hash = invite_secret_hash(&secret_of(&invitation)).unwrap();
    let joined = join_with_mode(
        REALM,
        &hash,
        &key(2),
        "",
        LIMITS,
        DevJoinMode::ReusableInvite,
    )
    .await
    .unwrap();
    assert_eq!(joined["member_id"], owner.member_id);
    assert_eq!(joined["role"], "owner");
    assert_eq!(signer(1).await.member_id, owner.member_id);
    assert_eq!(
        code(
            join_with_mode(
                REALM,
                &hash,
                &key(3),
                "",
                LIMITS,
                DevJoinMode::ReusableInvite
            )
            .await
        ),
        Code::Quota
    );
    let recovery = issue_owner_invite(REALM, BY_OPERATOR).await.unwrap();
    let hash = invite_secret_hash(&secret_of(&recovery)).unwrap();
    join_with_mode(
        REALM,
        &hash,
        &key(3),
        "",
        LIMITS,
        DevJoinMode::ReusableInvite,
    )
    .await
    .unwrap();
    assert_eq!(
        code(
            join_with_mode(
                REALM,
                &hash,
                &key(4),
                "",
                LIMITS,
                DevJoinMode::ReusableInvite
            )
            .await
        ),
        Code::InviteUsed
    );
}

const LIMITS: Limits = Limits {
    max_members: 3,
    max_clients_per_member: 2,
    max_open_invites: 4,
};

fn key(seed: u8) -> [u8; 32] {
    ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
        .verifying_key()
        .to_bytes()
}

fn secret_of(invite: &IssuedInvite) -> String {
    RealmInvite::decode(&invite.invite).unwrap().secret
}

async fn redeem(invite: &IssuedInvite, seed: u8) -> Result<Value, MembershipError> {
    let hash = invite_secret_hash(&secret_of(invite)).unwrap();
    join(REALM, &hash, &key(seed), "test", LIMITS).await
}

async fn signer(seed: u8) -> Signer {
    let key = client_key(REALM, &client_key_id(&key(seed)))
        .await
        .unwrap()
        .unwrap();
    authenticate(key).await.unwrap()
}

fn code<T: std::fmt::Debug>(result: Result<T, MembershipError>) -> Code {
    result.unwrap_err().code
}

/// A Realm whose owner holds the key of seed 1.
async fn realm_with_owner() -> Signer {
    setup_test_db().await.unwrap();
    Realm::create(REALM.to_string()).await.unwrap();
    let invite = issue_owner_invite(REALM, BY_OPERATOR).await.unwrap();
    let joined = redeem(&invite, 1).await.unwrap();
    assert_eq!(joined["role"], "owner");
    signer(1).await
}

async fn invite_member(owner: &Signer, role: Role, seed: u8) -> Signer {
    let invite = create_invite(owner, Some(role), None, now_secs() + 3600, LIMITS)
        .await
        .unwrap();
    redeem(&invite, seed).await.unwrap();
    signer(seed).await
}

async fn bind_actr(signer: &Signer, serial: i64) -> ActrId {
    sqlx::query(
        "INSERT INTO issued_actr_identity
            (realm, serial_number, actr_type, member_id, client_key_id, issued_at)
         VALUES (?, ?, 'acme.com/notes@1', ?, ?, 1)",
    )
    .bind(REALM)
    .bind(serial)
    .bind(&signer.member_id)
    .bind(&signer.key_id)
    .execute(get_database().get_pool())
    .await
    .unwrap();
    ActrId {
        realm: REALM.to_string(),
        serial_number: serial as u64,
    }
}

#[tokio::test]
#[serial]
async fn invites_are_single_use_and_distinguish_their_failures() {
    let owner = realm_with_owner().await;
    let invite = create_invite(&owner, Some(Role::Editor), None, now_secs() + 3600, LIMITS)
        .await
        .unwrap();
    let joined = redeem(&invite, 2).await.unwrap();
    assert_eq!(joined["role"], "editor");
    // A retry by the same key returns the first result; another key fails.
    assert_eq!(redeem(&invite, 2).await.unwrap(), joined);
    assert_eq!(code(redeem(&invite, 3).await), Code::InviteUsed);

    let revoked = create_invite(&owner, Some(Role::Viewer), None, now_secs() + 3600, LIMITS)
        .await
        .unwrap();
    revoke_invite(&owner, &revoked.invite_id).await.unwrap();
    // Revoking again is fine.
    revoke_invite(&owner, &revoked.invite_id).await.unwrap();
    assert_eq!(code(redeem(&revoked, 3).await), Code::InviteRevoked);

    let expired = create_invite(&owner, Some(Role::Viewer), None, now_secs() + 3600, LIMITS)
        .await
        .unwrap();
    sqlx::query("UPDATE realm_invite SET expires_at = 1 WHERE invite_id = ?")
        .bind(&expired.invite_id)
        .execute(get_database().get_pool())
        .await
        .unwrap();
    assert_eq!(code(redeem(&expired, 3).await), Code::InviteExpired);
    let unknown = invite_secret_hash(&URL_SAFE_NO_PAD.encode([0u8; 32])).unwrap();
    assert_eq!(
        code(join(REALM, &unknown, &key(3), "", LIMITS).await),
        Code::InviteUnknown
    );

    // The same key cannot register twice.
    let again = create_invite(&owner, Some(Role::Viewer), None, now_secs() + 3600, LIMITS)
        .await
        .unwrap();
    assert_eq!(code(redeem(&again, 2).await), Code::Conflict);

    Realm::set_enabled(REALM, false).await.unwrap();
    assert_eq!(code(redeem(&expired, 3).await), Code::InviteExpired);
    assert_eq!(code(redeem(&invite, 3).await), Code::InviteUsed);
    assert_eq!(code(redeem(&invite, 2).await), Code::RealmUnavailable);
}

#[tokio::test]
#[serial]
async fn only_the_owner_manages_members() {
    let owner = realm_with_owner().await;
    let editor = invite_member(&owner, Role::Editor, 2).await;
    let viewer = invite_member(&owner, Role::Viewer, 3).await;

    assert_eq!(
        code(create_invite(&editor, Some(Role::Viewer), None, now_secs() + 60, LIMITS).await),
        Code::Forbidden
    );
    // A member invites a client for itself only.
    create_invite(
        &editor,
        None,
        Some(&editor.member_id),
        now_secs() + 60,
        LIMITS,
    )
    .await
    .unwrap();
    assert_eq!(
        code(
            create_invite(
                &editor,
                None,
                Some(&viewer.member_id),
                now_secs() + 60,
                LIMITS
            )
            .await
        ),
        Code::Forbidden
    );
    // Roles are checked before targets.
    assert_eq!(
        code(remove_member(&editor, "0000000000000000").await),
        Code::Forbidden
    );
    assert_eq!(
        code(remove_member(&owner, "0000000000000000").await),
        Code::NotFound
    );
    assert_eq!(
        code(set_role(&owner, &viewer.member_id, Role::Owner).await),
        Code::InvalidRequest
    );
    assert_eq!(
        code(create_invite(&owner, Some(Role::Owner), None, now_secs() + 60, LIMITS).await),
        Code::InvalidRequest
    );
    assert_eq!(
        code(
            create_invite(
                &owner,
                Some(Role::Viewer),
                None,
                now_secs() + 31 * 86400,
                LIMITS
            )
            .await
        ),
        Code::InvalidRequest
    );
    set_role(&owner, &viewer.member_id, Role::Editor)
        .await
        .unwrap();
    assert_eq!(signer(3).await.role, Role::Editor);

    // A fourth member exceeds max_members.
    let invite = create_invite(&owner, Some(Role::Viewer), None, now_secs() + 60, LIMITS)
        .await
        .unwrap();
    assert_eq!(code(redeem(&invite, 4).await), Code::Quota);
    // The invite was not used up.
    remove_member(&owner, &viewer.member_id).await.unwrap();
    redeem(&invite, 4).await.unwrap();
}

#[tokio::test]
#[serial]
async fn members_see_only_themselves() {
    let owner = realm_with_owner().await;
    let editor = invite_member(&owner, Role::Editor, 2).await;
    create_invite(
        &editor,
        None,
        Some(&editor.member_id),
        now_secs() + 60,
        LIMITS,
    )
    .await
    .unwrap();
    create_invite(&owner, Some(Role::Viewer), None, now_secs() + 60, LIMITS)
        .await
        .unwrap();

    let all = list_members(REALM, Some(&owner)).await.unwrap();
    assert_eq!(all["members"].as_array().unwrap().len(), 2);
    assert_eq!(all["invites"].as_array().unwrap().len(), 2);
    assert_eq!(list_members(REALM, None).await.unwrap(), all);

    let own = list_members(REALM, Some(&editor)).await.unwrap();
    let members = own["members"].as_array().unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["member_id"], editor.member_id.as_str());
    assert_eq!(members[0]["clients"][0]["key_id"], editor.key_id.as_str());
    assert_eq!(own["invites"].as_array().unwrap().len(), 1);
}

#[tokio::test]
#[serial]
async fn revoking_a_key_disables_its_actrs_and_its_invites() {
    let owner = realm_with_owner().await;
    let editor = invite_member(&owner, Role::Editor, 2).await;
    let second = create_invite(
        &editor,
        None,
        Some(&editor.member_id),
        now_secs() + 60,
        LIMITS,
    )
    .await
    .unwrap();
    let pending = create_invite(
        &editor,
        None,
        Some(&editor.member_id),
        now_secs() + 60,
        LIMITS,
    )
    .await
    .unwrap();
    redeem(&second, 5).await.unwrap();
    let actr = bind_actr(&editor, 42).await;
    assert!(!actr_disabled(&actr).await.unwrap());

    let mut changes = changes::subscribe_actrs();
    // A member revokes another member's client: refused.
    let viewer = invite_member(&owner, Role::Viewer, 3).await;
    assert_eq!(
        code(revoke_client(&viewer, &editor.key_id).await),
        Code::Forbidden
    );
    revoke_client(&editor, &editor.key_id).await.unwrap();
    assert_eq!(changes.recv().await.unwrap(), actr);
    assert!(actr_disabled(&actr).await.unwrap());
    assert_eq!(disabled_actrs().await.unwrap(), vec![actr.clone()]);
    // The invite the revoked key signed is gone too.
    assert_eq!(code(redeem(&pending, 6).await), Code::InviteRevoked);
    // The revoked key can no longer sign; the other client can.
    let revoked = client_key(REALM, &editor.key_id).await.unwrap().unwrap();
    assert_eq!(code(authenticate(revoked).await), Code::ClientRevoked);
    signer(5).await;
}

#[tokio::test]
#[serial]
async fn a_credential_of_a_key_the_actr_moved_from_is_refused() {
    let owner = realm_with_owner().await;
    let editor = invite_member(&owner, Role::Editor, 2).await;
    let second = create_invite(
        &editor,
        None,
        Some(&editor.member_id),
        now_secs() + 60,
        LIMITS,
    )
    .await
    .unwrap();
    redeem(&second, 5).await.unwrap();
    let moved_to = signer(5).await;
    let actr = bind_actr(&editor, 43).await;
    assert!(!credential_refused(&actr, &editor.key_id).await.unwrap());

    // A reissue moves the Actr to the member's other key.
    sqlx::query("UPDATE issued_actr_identity SET client_key_id = ? WHERE serial_number = 43")
        .bind(&moved_to.key_id)
        .execute(get_database().get_pool())
        .await
        .unwrap();
    assert!(!credential_refused(&actr, &moved_to.key_id).await.unwrap());
    assert!(credential_refused(&actr, &editor.key_id).await.unwrap());
    // Revoking the old key does not disable the Actr; its old credential
    // stays refused.
    revoke_client(&editor, &editor.key_id).await.unwrap();
    assert!(!actr_disabled(&actr).await.unwrap());
    assert!(credential_refused(&actr, &editor.key_id).await.unwrap());
    // A disabled Actr is refused whatever the key.
    revoke_client(&owner, &moved_to.key_id).await.unwrap();
    assert!(credential_refused(&actr, &moved_to.key_id).await.unwrap());
}

#[tokio::test]
#[serial]
async fn the_owner_keeps_a_client_and_transfers_before_leaving() {
    let owner = realm_with_owner().await;
    let editor = invite_member(&owner, Role::Editor, 2).await;
    assert_eq!(
        code(revoke_client(&owner, &owner.key_id).await),
        Code::OwnerLastClient
    );
    assert_eq!(code(leave(&owner).await), Code::OwnerMustTransfer);
    assert_eq!(
        code(remove_member(&owner, &owner.member_id).await),
        Code::OwnerMustTransfer
    );

    // A member without a client cannot become the owner.
    revoke_client(&editor, &editor.key_id).await.unwrap();
    assert_eq!(
        code(transfer_owner(&owner, &editor.member_id, Role::Viewer).await),
        Code::Conflict
    );
    let client = create_invite(
        &owner,
        None,
        Some(&editor.member_id),
        now_secs() + 60,
        LIMITS,
    )
    .await
    .unwrap();
    redeem(&client, 7).await.unwrap();
    transfer_owner(&owner, &editor.member_id, Role::Viewer)
        .await
        .unwrap();
    assert_eq!(signer(7).await.role, Role::Owner);
    assert_eq!(signer(1).await.role, Role::Viewer);
    // The old owner's next request sees its new role.
    assert_eq!(
        code(create_invite(&owner, Some(Role::Viewer), None, now_secs() + 60, LIMITS).await),
        Code::Forbidden
    );
    leave(&signer(1).await).await.unwrap();
    let gone = client_key(REALM, &owner.key_id).await.unwrap().unwrap();
    assert_eq!(code(authenticate(gone).await), Code::ClientRevoked);
}

#[tokio::test]
#[serial]
async fn an_owner_invite_recovers_the_owner() {
    let owner = realm_with_owner().await;
    let actr = bind_actr(&owner, 7).await;
    let stolen = create_invite(
        &owner,
        None,
        Some(&owner.member_id),
        now_secs() + 60,
        LIMITS,
    )
    .await
    .unwrap();
    let first = issue_owner_invite(REALM, BY_OPERATOR).await.unwrap();
    let recovery = issue_owner_invite(REALM, BY_OPERATOR).await.unwrap();
    // A newer owner invite replaces the unused older one.
    assert_eq!(code(redeem(&first, 8).await), Code::InviteRevoked);

    let joined = redeem(&recovery, 8).await.unwrap();
    assert_eq!(joined["member_id"], owner.member_id.as_str());
    assert_eq!(joined["role"], "owner");
    assert!(actr_disabled(&actr).await.unwrap());
    // The old key and what it signed are gone.
    let old = client_key(REALM, &owner.key_id).await.unwrap().unwrap();
    assert_eq!(code(authenticate(old).await), Code::ClientRevoked);
    assert_eq!(code(redeem(&stolen, 9).await), Code::InviteRevoked);
}

#[tokio::test]
#[serial]
async fn only_an_active_realm_takes_members() {
    setup_test_db().await.unwrap();
    Realm::create(REALM.to_string()).await.unwrap();
    let invite = issue_owner_invite(REALM, BY_OPERATOR).await.unwrap();
    Realm::set_enabled(REALM, false).await.unwrap();
    assert_eq!(code(redeem(&invite, 1).await), Code::RealmUnavailable);
    Realm::set_enabled(REALM, true).await.unwrap();
    redeem(&invite, 1).await.unwrap();

    // Retirement drops the invites; keys and members stay.
    let open = create_invite(
        &signer(1).await,
        Some(Role::Viewer),
        None,
        now_secs() + 60,
        LIMITS,
    )
    .await
    .unwrap();
    Realm::retire(REALM).await.unwrap();
    assert_eq!(code(redeem(&open, 2).await), Code::InviteUnknown);
    assert_eq!(
        code(issue_owner_invite(REALM, BY_OPERATOR).await),
        Code::Conflict
    );
    assert!(
        client_key(REALM, &signer(1).await.key_id)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
#[serial]
async fn concurrent_redemptions_of_one_invite_succeed_once() {
    let owner = realm_with_owner().await;
    let invite = create_invite(&owner, Some(Role::Viewer), None, now_secs() + 60, LIMITS)
        .await
        .unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    for seed in 10..16 {
        let invite = invite.clone();
        tasks.spawn(async move { redeem(&invite, seed).await });
    }
    let results = tasks.join_all().await;
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert!(
        results
            .iter()
            .filter_map(|result| result.as_ref().err())
            .all(|error| error.code == Code::InviteUsed)
    );
}
