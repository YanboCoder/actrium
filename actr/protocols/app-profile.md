# Actr App Profile

Language: **English** | [简体中文](app-profile.zh.md)

Status: initial draft.

This document defines how an Actr Host or Actr Facility Provider (AFP)
resolves a Realm name to a verified App Profile, the `actr.app/v1` format,
and the Realm management requests an Actr Facility Provider accepts.

## 1. Scope

A Realm is the trust boundary of one application instance. Creating an
application instance creates a new Realm. A Realm is named `<realm_id>@<domain>`,
for example `k7m2q9xh@acme.com`; the syntax is defined in
[Actr URI](uri.md), Section 5.1.

An App Profile is a signed public document naming the instance’s Service, Front, any additional packages, and the Issuer and Actr Facility Provider that serve the Realm. A Realm signing key of the Realm domain signs
it, so the App Profile can be stored anywhere: on the domain's own static
hosting, at an Actr Facility Provider, or embedded in a Realm invitation. Where it was
fetched from does not affect its validity.

A Realm is served by one Actr Facility Provider for its whole life. An Actr Facility Provider
is a running deployment, run by some operator, that provides the Realm's
signaling, TURN, and Issuer. Moving an application to another operator means
creating a new Realm there and migrating application data; the old Realm is
retired.

This document does not define the signaling, identity, or ICE protocols an
Actr Facility Provider exposes, the Actr credential format, or application
permissions inside an application instance. Realm membership (members, Realm
invites, and Realm client keys) is defined in
[Actr Realm Membership](realm-membership.md).

The keywords **MUST**, **MUST NOT**, **SHOULD**, **SHOULD NOT**, and **MAY** are
to be interpreted as described by BCP 14 when they appear in uppercase.

## 2. Realm domains

Every Realm lives under a Realm domain, which serves only as its naming root:
an existing, globally unique name whose ownership can be verified. Without a
domain there is no Realm, except for local Realms (Section 2.2).

### 2.1 DNS domains

A DNS Realm domain is the domain in `actr://<domain>`. Its owner is the **Realm signing key holder**: its Ed25519
Realm signing keys are the long-term trust root of every Realm under the
domain. Their publication, rotation, and rollback protection are defined by
[Actr Authority Discovery](authority-discovery.md), Section 4.4. A domain
publishes its Realm signing keys once; creating a Realm does not change the
domain's hosting.

The domain owner may hold the keys itself, typically in a signing service, or
delegate their custody to an Actr Facility Provider. A person without a domain of their
own obtains Realms under an Actr Facility Provider's domain; that Actr Facility Provider owns
the domain and holds its keys. Whoever holds the keys is the trust root of the
domain's Realms.

A Realm is **under an Actr Facility Provider's domain** when, compared as normalized
A-labels, its Realm domain equals the Actr Facility Provider ID of its App Profile or
ends with `"."` followed by that Actr Facility Provider ID (on a label boundary). Only
in that case do Actr Hosts show the Actr Facility Provider as the trust root; otherwise
they show the Realm domain. A domain owner that delegated custody of its keys
to an Actr Facility Provider is not visible to Actr Hosts (Section 9).

### 2.2 Local Realms

A local Realm uses the pseudo-domain `<installation-id>.actr.alt` under the
RFC 9476 `.alt` suffix. `installation-id` is 128 random bits generated at
installation, encoded as 26 characters of lowercase RFC 4648 base32 without
padding.

Actr Hosts **MUST NOT** resolve `.actr.alt` names through DNS or send them to
any Actr Facility Provider. Local Realms have no App Profile, no Actr Facility Provider, and
no Realm management requests; the Actr Host stores the selected Service and Front locally with their exact types, sources (download URLs or local files) and archive digests.
A local Realm name is usable only on that installation. The rest of this
document applies to DNS Realm domains only.

## 3. Locating an App Profile

For an App ID `<app_id>@<domain>`, which is also its full Realm name, an Actr Host:

1. obtains and verifies the authority descriptor of `actr://<domain>` and its
   `app_signing_keys` member, as defined by Actr Authority Discovery;
2. selects the service links with `rel` `apps` and protocol
   `actr-app-profile/1`;
3. for each link in document order, removes any trailing `/` from `href` and
   sends `GET <href>/<app_id>` with `Accept: application/json`, stopping at the
   first response that yields a valid Profile.

An `apps` href **MUST NOT** contain a query or fragment. It **MAY** point to
the domain's own hosting or to an Actr Facility Provider, and **MAY** carry an explicit
port. If no link yields a valid App Profile (because of `404 Not Found`,
another error, a timeout, or an invalid document), the App Profile is
unavailable.

Loran advertises `/actr/apps/<domain>` on its authority origin. Its public
Profile route is `GET /actr/apps/<domain>/<app_id>`, where `<app_id>` is the
part before `@`.

The request is public. Actr Hosts **MUST** use HTTPS and **MUST NOT** send
`Authorization` headers, cookies, or other credentials. Redirects follow the
rules of Actr Authority Discovery: at most five, every hop over HTTPS. A
privileged process, such as an Actr Facility Provider, **MUST** additionally apply
server-side request forgery checks on every hop: reject non-public addresses,
pin each hop to the pre-checked address, and limit the response to 64 KiB.

An App Profile **MAY** also be delivered out of band, for example embedded in
a Realm invitation. An Actr Host verifies such an App Profile exactly as one
fetched over HTTPS.

## 4. Profile format

An App Profile is a UTF-8 JSON object. Member names use snake_case.

[Complete signed Echo Profile](examples/app-profile.json). The endpoints and archive digests are illustrative. The test Realm public key is `11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=`.

| Member | Meaning |
| --- | --- |
| `schema` | **MUST** be `actr.app/v1`. |
| `sequence` | App Profile sequence: a non-negative integer that increases with every App Profile published for this Realm. |
| `app.name` | The full App ID `<app_id>@<domain>`. It **MUST** equal the App ID being resolved. |
| `app.display_name` | Human-readable title. It is not an identifier. |
| `app.status` | `active` or `retired`. |
| `app.application_template_id` | Required template ID from the application catalog used to create this application. |
| `primary_package` | A key in `packages` selecting the instance's default Service package. |
| `front_package` | A key in `packages` selecting the Front for this instance. |
| `packages` | Map of archive references selected for this application instance. |
| `packages[ref].href` | HTTPS download address, or an absolute local path when `local_path` is present. Existing filename hints are supported. |
| `packages[ref].sha256` | SHA-256 of all archive bytes, as 64 lowercase hexadecimal digits. Omit only for a local Front with `allow_rebuild: true`. |
| `packages[ref].local_path` | Optional signed declaration for the selected Front: `signing_key_id` and `allow_rebuild`. |
| `packages[ref].type` | Exact Actr type `publisher/program@version` declared by that archive's manifest. |
| `packages[ref].dependencies` | Optional map from a dependency alias in that package's manifest to a selected key in `packages`. See Section 4.3. |
| `issuer.url` | Registration and verification endpoint of the Issuer. |
| `issuer.keys` | Realm issuer public keys used to verify Actr credentials, 1 to 3 entries (Section 6.1). |
| `provider.id` | Actr Facility Provider ID: the Actr Facility Provider's canonical DNS authority. It never changes during the Realm's life. |
| `provider.signaling` | Signaling endpoints. Entries sharing a `control_plane_id` are replicas or failover entries of one Actr Facility Provider control plane, not a federation. |
| `provider.ice` | STUN and TURN endpoints. TURN entries name the `credential_audience` for short-lived TURN credentials. |
| `policy` | `membership` is `invite-only` (default) or `open`. Optional positive integers `open_joins_per_minute` and `max_members` limit admissions. See [Realm Membership](realm-membership.md#41-redemption). |
| `issued_at` | RFC 3339 time the App Profile was signed. It is informational; App Profiles do not expire. |
| `signature` | Detached signature by a Realm signing key. |

`app.application_template_id` **MUST** start with an ASCII letter or digit and contain at most 64 ASCII letters, digits, dots, underscores or hyphens. The ID is part of the signed Profile and Profile writers **SHOULD** retain it on later revisions. Hosts use the signed `packages` and selectors to resolve packages.

Every endpoint **MUST** contain a nonempty host. Each `packages[ref].href` and `issuer.url` **MUST** use HTTPS.
`provider.signaling[].url` **MUST** use WSS. Each
`provider.ice[].urls` list **MUST** be nonempty and contain STUN/TURN addresses
following [RFC 7064](https://www.rfc-editor.org/rfc/rfc7064) or
[RFC 7065](https://www.rfc-editor.org/rfc/rfc7065): `scheme:host[:port]`, with
brackets around IP literals and an optional `?transport=...` only for TURN.
ICE addresses **MUST NOT** contain `//`, userinfo, a path or a fragment.
Consumers **MUST** reject malformed endpoints even when the Profile signature
is valid.

An App Profile **MUST NOT** contain secrets, private keys, access tokens,
member lists, or user-specific data. Actr Hosts **MUST** ignore unknown
members.

### 4.1 Application-instance package selection

The Realm selects its Service and Front by naming two entries in `packages`. Other entries are available to authorized deployments. Membership, Actr identity, routing and startup are governed separately.

### 4.2 Package-selection validation

1. An `active` Profile **MUST** supply `primary_package`, `front_package` and `packages`. A `retired` Profile may omit the entire selection. Reject partial selections.
2. `packages` is a JSON object with 2–32 entries. Keys consist of 1–63 lowercase ASCII letters, digits or hyphens and start and end with a letter or digit.
3. When a selection is present, `primary_package` and `front_package` **MUST** exactly match two distinct map keys whose entries have different Actr types.
4. Each entry **MUST** include an exact `type` (`publisher/program@version`). Download entries require HTTPS `href` and a fixed `sha256`. The selected Front alone may declare `local_path`, with an absolute local `.actr` path or a legacy filename hint as `href`, and a `service` dependency bound to `primary_package`. Fixed entries retain an immutable digest for each exact type. Receivers **MUST** reject version ranges and `latest`.
5. The complete signed Profile is at most 64 KiB. Receivers **MUST** reject oversized documents and duplicate JSON members.
6. If supplied, `packages[ref].dependencies` **MUST** be a JSON object. Keys are nonempty dependency aliases without leading or trailing whitespace; each value **MUST** exactly match a key in `packages`. Reject references to missing packages.

### 4.3 Dependency selections between packages

`packages[ref].dependencies` describes the archive chosen for a package's dependency alias in this Realm release. This package-map excerpt omits the required `href`, `sha256` and `type` of each entry:

```json
{
  "packages": {
    "ui": { "dependencies": { "service": "notes" } },
    "notes": { "dependencies": { "index": "index" } },
    "index": {}
  }
}
```

Here `ui` selects the `notes` package for its `service` dependency, and `notes` selects the `index` package for its `index` dependency. See [realm-package-dependencies.json](examples/realm-package-dependencies.json) for a complete package selection.

- Aliases are case-sensitive and **MUST** match dependencies in the source package's verified, signed manifest. Consumers using a binding **MUST** check that the target's exact type satisfies the manifest's `actr` and `version`, and continue to enforce contracts and dependency locks. A Profile cannot override constraints signed by the package Publisher.
- If the selected Front binds its `service` alias, the target **MUST** be `primary_package`. Reject a conflicting selection before loading the Front.
- The field may be absent or bind only some aliases. Unlisted aliases continue to use the package's normal dependency resolution. An absent field or empty object does not assert that a package has no dependencies; `required` remains defined by the package manifest.
- Cycles, including self-references, are allowed. These are package selections, not startup order, Actr instances, replica counts or ActrId route bindings. They grant no authority to create or call instances.
- Bindings are part of the signed package selection. Changes **MUST** increase the Profile `sequence` and atomically replace both selectors and the complete `packages` map.

Existing Profiles can omit this field. Older consumers that ignore unknown members do not interpret it; deployments cannot assume that a Host implements dependency startup or binding merely because the description is present.

## 5. Verification

`signature` is a detached Ed25519 signature over the RFC 8785 JCS canonical
form of the App Profile with the `signature` member removed. The Realm
signing key holder **MUST** use an `active` Realm signing key.
The signed payload covers both selectors, every entry in `packages`, and unknown members.
Receivers retain the signed document and use its complete JCS payload for verification.

An Actr Host or Actr Facility Provider accepts an App Profile only when all of the
following hold:

1. `schema` is `actr.app/v1`, and `app.name` equals the Realm name being
   resolved;
2. `signature.key_id` names a key listed in the accepted `app_signing_keys`
   member of the Realm's domain (Actr Authority Discovery, Section 4.4), and
   the signature verifies with that key;
3. the selection passes the field checks in Section 4.2 and the update checks in Section 7.2.
4. if an App Profile for this Realm was accepted before:
   - its App Profile sequence is not lower than the highest accepted one,
     and if equal, its complete JCS payload matches the accepted one;
   - `provider.id` equals that of the accepted App Profile;
   - the accepted App Profile is not retired.

Validity depends only on these checks, never on the URL the App Profile came
from. An Actr Facility Provider that stores an App Profile is therefore not a trust
root.

A retired App Profile (`status` `retired`) is permanent. After accepting
it, an Actr Host **MUST** stop using the Realm.

## 6. Using a Realm

Resolve the Service reference from `packages[primary_package]` and the Front reference from
`packages[front_package]`. For a downloadable Front, the client opening an existing Realm fetches the Front archive. It
checks the Front's required Service dependency against the Service reference's exact Actr type
and confirms the RPC contract with the authenticated Service during Attach, before running the Guest.
The Service Host verifies the Service archive and checks the selected Front's dependency and RPC
contract against it before admitting the Front.

Downloads **MUST** use the selected `href` and a credential-free HTTPS GET. Check fixed archives
against their whole-archive `sha256`. Before loading any archive, verify its `manifest.sig` over
the raw `manifest.toml` with the
trusted key of the Publisher named in `type`. Check the manifest's exact Actr type, signed payloads,
Workload, Host requirements, platform policy and dependency locks. See [Actr Package](actr-package.zh.md).

A `local_path` Front with an absolute `href` requires explicit user approval for that path
before any file access. Absolute paths must be outside protected system directories. On macOS,
use the canonical `/Users/…` path for files under a home directory.
A legacy filename hint requires explicit local file selection. From one read snapshot, the Host
checks the pinned Publisher signing key, exact Front Actr type, signed RPC declaration and
dependency on the selected Service type. In either flow,
the archive must be a regular file on a local volume. The Host rejects symbolic links to the file
and traverses approved absolute paths without following symbolic links. The Host checks a fixed
digest and may use a retired package key to verify that archive. With `allow_rebuild` enabled,
the key must be active. The Host computes a digest for each loaded build and may read a
replacement of the approved filename on refresh. Realm and Publisher verification still apply
on refresh. Management tools validate the declaration and downloadable archives.

The primary Actr type identifies the instance's Service. Finding zero or multiple Actrs of that
type in the Realm is an error. Authorized deployment configuration determines which other packages to
run, on which Hosts, and with which identities and state. Stopping Actrs, deleting state and revoking
credentials require separate operations.

An Actr Host reaches a Realm only through the Issuer and Actr Facility Provider named
by its accepted App Profile. Actr credentials for the Realm name the Realm
as their issuer and are verified with the Realm issuer keys in `issuer.keys` (Section 6.1).
Realm membership means that a client has registered its Realm client key in
the Realm and has not been revoked; it admits the client to the instance's
network, and the Issuer issues Actr credentials only to registered,
unrevoked Realm client keys ([Actr Realm Membership](realm-membership.md)); application
permissions inside the instance are decided by the application, not by this
document.

An Actr Host **SHOULD** refresh the domain's `app_signing_keys` member and
the App Profile from its `apps` location when it establishes a session
with the Realm, and at least every 24 hours while it stays connected. An Actr Facility
Provider **SHOULD** refresh both for the Realms it serves at the same
interval, and stops issuing Actr credentials for a Realm whose latest App
Profile is retired or no longer lists the Realm issuer key it signs with.

If the key that signed an accepted App Profile has been removed from the
domain's `keys` (a revocation; Actr Authority Discovery, Section 4.4), the
Actr Host or Actr Facility Provider discards that App Profile together with its
App Profile sequence and `provider.id` baseline, and falls back to the last
accepted App Profile signed by a still-listed key; if there is none, it
obtains the App Profile again as if none had been accepted. This lets a
domain owner purge App Profiles signed with a compromised key, including
ones with an inflated sequence, by removing the key and re-signing the
affected App Profiles with an active key.

When a refresh finds the App Profile unavailable, the Actr Host keeps using
its accepted App Profile. When a fetched App Profile fails verification,
the Actr Host ignores it, keeps the accepted one, and reports the failure.
When no App Profile has ever been accepted and none can be obtained, the
Actr Host **MUST** report an error. In every case the Actr Host **MUST NOT**
use any Actr Facility Provider other than the one named by the accepted App Profile,
including services listed in the authority descriptor.

### 6.1 Realm issuer keys

`issuer.keys` lists 1 to 3 Realm issuer keys, each with an `id`, `algorithm`
(`Ed25519`), a base64 `public_key`, and `status`. An Actr credential header
carries an unsigned 32-bit integer `key_id`; `id` **MUST** be that integer in
decimal without leading zeros, for example `"7"`. An `id` names one public key
for the whole history of the Realm and **MUST NOT** be reused.

To verify an Actr credential, a verifier takes the accepted App Profile of
the credential's Realm, finds the key in its `issuer.keys` whose `id` matches
`key_id` (`active` or `retired`), verifies the signature with it, and checks
the validity period; it **MUST NOT** use keys of another Realm. When no key
matches, the verifier **SHOULD** refresh that App Profile and try again, at
most once every 60 seconds per Realm; if there is still no match, it rejects
the credential.

The Issuer signs only with an `active` key, and with one key at a time. A
`retired` key no longer signs; unexpired credentials it signed stay valid.
Removing a key from `issuer.keys` revokes it: the credentials it signed stop
being valid at once, and Actrs must obtain new ones.

Rotation follows "publish, then use, then remove", each step being a App
Profile with a higher sequence:

1. **Pre-publish.** Add the new key (`active`); the Issuer keeps signing with
   the old key.
2. **Switch.** At least 24 hours after the App Profile that lists the new key
   is accepted (the refresh interval of Section 6), the Issuer signs with the
   new key; later App Profiles mark the old key `retired`.
3. **Remove.** Five minutes (allowing for clock skew) after the last credential
   signed by the old key expires, App Profiles may stop listing the old key.

An Actr Facility Provider **SHOULD** rotate every 90 days. A compromised key is removed
at once, without waiting, by publishing an App Profile without it. For a Realm
under the Actr Facility Provider's domain, the Actr Facility Provider signs these App
Profiles itself; for any other Realm, the Actr Facility Provider returns a draft with
the new key in its `draft_profile` response (Section 8), which the Realm
signing key holder signs and submits with `publish_profile`. Until the holder
publishes it, the Actr Facility Provider keeps using the old key.

## 7. Lifecycle

### 7.1 Creation

The Actr Host, the user, or the key holder's policy chooses the Actr Facility
Provider. Every step is authorized by the Realm signing key holder
(Section 7.3).

1. A `create_realm` request (Section 8) goes to the chosen Actr Facility Provider.
   The Actr Facility Provider creates a pending Realm, prepares its Realm issuer key
   and endpoints, and returns the unsigned first App Profile.
2. The Realm signing key holder signs that App Profile and submits it with
   a `publish_profile` request. The Actr Facility Provider verifies it (Section 5),
   activates the Realm, and returns an owner invite once, in that response
   (Actr Realm Membership, Section 5). If the Actr Facility Provider serves the `apps`
   location, it serves the App Profile from then on; otherwise the domain
   owner publishes it there.

For a Realm under the Actr Facility Provider's domain, the Actr Facility Provider signs the
App Profile itself, without Realm management requests (Section 7.3). A
pending Realm that is not activated in time expires and is removed.

### 7.2 Updates

A selection update **MUST** replace the entire selection by submitting both selectors and the complete `packages` map together.
Every change, including a new download URL, requires a higher `sequence` and a new signature.
`provider.id` is fixed. A change to the primary Service's publisher or
program requires a different exact Actr type for the selected Front in
the same Profile. A legacy single-package Profile must first select a
complete pair while preserving the Service's program identity. Each exact
Actr type with a fixed digest retains its archive digest.

For a provider-signed Realm, use a guarded Service release to change the
primary program or its dependency graph. A release can reuse the Service
archive when its signed manifest, dependency locks and RPC contracts allow
the new selection. A Service release or rollback can select a local Front.
The release verifier checks its declaration and Publisher signing key along with
the downloadable archives. An operator can supply the local archive to compare RPC
contracts before publication. Before a forward release changes the Service program,
the current owner must have approved the outgoing program's ACLs so that
the saved selection can be restored. Rollback restores the complete previous
selection at a new sequence. A saved rollback selection can restore a local Front. The Host
checks its archive and declared Service dependency when opening it with the user's consent.
Deployment applies the selection to the running Service.

For an externally signed Realm, `publish_profile` preserves the current
Service program. The provider can also accept a valid signed successor from
the Realm domain's configured `apps` endpoint. When accepting a new
primary program, including during rollback or refresh, the provider checks
that its unrevoked Actr registrations from active members belong to the
Realm owner. The provider checks the package selection against the stored
selection during a refresh, including after removal of the previous signing
key.

Issuer keys, endpoints, `display_name` and `policy` may also change at a higher sequence.
For metadata-only updates and key rotations, drafts and signed Profiles **MUST** retain the accepted selection.

A new App Profile is likewise submitted to the Actr Facility Provider with
`publish_profile` (the holder may first obtain a draft with the Actr Facility
Provider's current issuer and endpoints through `draft_profile`); if the `apps` location is not at the Actr Facility Provider, the
holder also publishes it there. For a Realm under the Actr Facility Provider's domain,
the Actr Facility Provider changes selection or `display_name` at the owner's
`update_realm` request (Actr Realm Membership, Section 4) and signs the new
App Profile.

### 7.3 Authorization by the key holder

Creating a Realm, publishing its App Profile, and reissuing its owner invite
require the authorization of the Realm signing key holder. Version 1 defines
no delegated creation keys. The Actr Host tells the cases apart with the rule
of Section 2.1:

- **A Realm under the Actr Facility Provider's domain.** The Actr Facility Provider is the
  holder. In version 1 only the Actr Facility Provider's operator creates these Realms,
  without Realm management requests, and the owner then updates or retires
  them with membership requests; the operator receives the
  owner invite at creation and hands it to the user out of band (Actr Realm
  Membership, Section 5). Self-service creation by users with Actr Facility Provider
  accounts is future work (Section 10).
- **Any other Realm.** Each Realm management request is an Actr management
  envelope signed by an active Realm signing key (Section 8), obtained from
  the signing service of the Realm signing key holder, whether that is the
  domain owner or an Actr Facility Provider it delegated custody to. How that signing
  service authenticates the people it signs for is outside this document.

### 7.4 Retirement

Retirement has one path: the domain owner publishes a retired App Profile.
Actr Facility Providers learn it by refreshing, write an Actr Facility Provider tombstone, and
stop serving the Realm. The Realm name is never reused. A retired App
Profile keeps the same `provider.id` and has a higher sequence. If the Realm's
Actr Facility Provider has shut down, the domain owner points the `apps` link at a
location it controls and publishes the retired App Profile there. A domain
owned by an Actr Facility Provider disappears with it: its Realms cannot be retired
and can only be recreated elsewhere. For a Realm under the Actr Facility Provider's
domain, the Actr Facility Provider publishes the retired App Profile at the owner's
`update_realm` request.

### 7.5 Realm signing key loss

If every Realm signing private key of a domain is lost, existing Realms can no
longer receive new App Profiles. The domain owner may publish a new Realm
signing key, which Actr Hosts treat as an identity change (Actr Authority
Discovery, Section 4.4), and create new Realms under new RealmIds. Keeping
the lost keys listed as `retired` lets existing Realms keep working with their
current App Profiles.

## 8. Realm management requests

An Actr Facility Provider accepts these Realm management requests as HTTPS `POST`
requests to the `realm-management` service link of its own authority
descriptor, `https://<provider_id>/.well-known/actr` (Actr Authority
Discovery, Section 4.3):

| `op` | Purpose |
| --- | --- |
| `create_realm` | The request includes both selectors and the complete `packages` map. The optional `policy` defaults to invite-only. The AFP pins the selection and policy in the pending Realm and its first draft. |
| `publish_profile` | Submit a signed App Profile in `profile`. The first submission activates the pending Realm and the response carries an owner invite (`owner_invite`) once; later submissions with a higher sequence are updates (including retirement). |
| `reissue_owner_invite` | Issue a new owner invite (response `owner_invite`) and invalidate the Realm's earlier unused owner invites; used to recover when the owner has lost all its clients (Actr Realm Membership, Section 5). |
| `get_admission` | A domain-signed request for one Realm returns its policy, active-member count, effective member cap and invite-free joins per minute. |
| `draft_profile` | For Realms outside the AFP domain, return a draft at the accepted sequence plus one. The unsigned draft retains the accepted selection, `display_name`, `application_template_id` and `policy`, and uses the AFP's current `issuer` and `provider` (Section 6.1). Publication is a separate operation. |

Realm management requests are used only for Realms outside the Actr Facility
Provider's domain (Section 7.3). Each request is an Actr management envelope:
the payload below plus a signature by an active Realm signing key of the Realm
domain.

The payload of a `create_realm` request is:

```json
{
  "op": "create_realm",
  "realm": "echo@realm.example",
  "primary_package": "echo",
  "front_package": "ui",
  "packages": {
    "echo": {
      "href": "https://publisher.example/releases/echo/0.1.1/echo.actr",
      "sha256": "1111111111111111111111111111111111111111111111111111111111111111",
      "type": "publisher.example/echo@0.1.1"
    },
    "ui": {
      "href": "https://publisher.example/releases/echo-ui/0.1.1/echo-ui.actr",
      "sha256": "2222222222222222222222222222222222222222222222222222222222222222",
      "type": "publisher.example/echo-ui@0.1.1"
    }
  },
  "provider_id": "afp.example",
  "requester": "<opaque member id>",
  "nonce": "<random>",
  "issued_at": "2026-11-12T08:00:00Z",
  "expires_at": "2026-11-12T08:05:00Z"
}
```

Before signing the first activation, the caller **MUST** compare both selectors and the complete map in the draft with the requested selection and fill in `app.application_template_id` from its application catalog. Idempotent retries return the existing state. Apply selection changes through Section 7.2.

Other operations use the same envelope with their own `op` and fields.
`requester` is optional: a key holder's signing service sets it to an opaque
identifier of the person it signs for. Other specifications **MAY** reuse the
Actr management envelope with their own `op` values; for example, Actr
Authority Discovery, Section 4.5, uses it to register a publisher, and Actr
Realm Membership uses it for membership requests.

- The payload is canonicalized with RFC 8785 JCS and accompanied by a detached
  Ed25519 signature and its `key_id`.
- `provider_id` **MUST** equal the receiving Actr Facility Provider ID, so a request
  cannot be replayed at another Actr Facility Provider.
- `expires_at` minus `issued_at` **MUST NOT** exceed five minutes. Actr Facility
  Providers reject requests outside that window.
- Actr Facility Providers record each `nonce` until the request expires and reject its
  reuse. The nonce prevents only byte-level replay.
- `create_realm` is idempotent on the Actr Facility Provider idempotency key
  `(realm, requester)`, where the requester is the `requester` field (absent
  means empty). A repeated request from the same requester for its own
  pending or active Realm returns the Realm's state, without an owner invite.
  A request that names a Realm of another requester, or a retired Realm,
  fails with a conflict.
- For an active Realm, `publish_profile` accepts only a higher-sequence App Profile
  and no longer returns an owner invite. If the first activation
  response is lost or the owner invite expires, `reissue_owner_invite` issues
  a new one.

Before accepting a signed request, an Actr Facility Provider verifies the Realm signing
key through Actr Authority Discovery under the same rules as Actr Hosts.
Because this fetch happens before the signature is verified, an Actr Facility Provider
**MUST** rate-limit it per source address and per target domain and **SHOULD**
cache the results, including failures. An Actr Facility Provider **SHOULD** enforce
quotas per Realm domain and per Realm.

## 9. Security and privacy considerations

- Realm signing keys are high-value keys. Offline or hardware storage is
  strongly recommended. An Actr Facility Provider holds Realm signing keys only for
  domains whose owners delegated custody to it, including its own domains.
- App Profiles do not expire. An Actr Host that has never seen a newer App Profile
  may accept an earlier revision delivered out of band, for example in an old
  Realm invitation. Refreshing from the `apps` location bounds this window,
  and the App Profile sequence prevents rollback for any Actr Host that has
  seen the newer App Profile.
- Using only the Actr Facility Provider named by the App Profile prevents an
  attacker who blocks App Profile retrieval from redirecting Actr Hosts to
  an unauthorized Actr Facility Provider.
- The authority descriptor does not list Realms, but a Realm name reveals its
  Realm domain and RealmId wherever it is shared. Actr Hosts **SHOULD**
  generate a random RealmId by default and keep the readable title in
  `display_name`.
- Realm names and ActrIds look like email addresses. Actr Hosts **MUST NOT**
  render them as `mailto:` links and should display them as instance
  addresses ([Actr URI](uri.md), Section 5.1).
- Actr Hosts cannot see that a domain owner delegated custody of its Realm
  signing keys to an Actr Facility Provider; for such Realms they show the Realm domain
  as the trust root. This is an accepted limitation.
- A compromised Realm signing key is revoked by removing it from `keys` and
  re-signing the affected App Profiles (Section 6). An Actr Host that has
  not yet seen the updated `app_signing_keys` member cannot tell; this is a
  residual risk bounded by refreshing.
- Removing a key also drops the retired App Profiles and `provider.id`
  baselines that rest on App Profiles it signed. This is an accepted
  consequence inside the domain owner's trust boundary: "a Realm name is never
  reused" is an obligation on the owner, which Actr Hosts can enforce only for
  App Profiles signed by still-listed keys. Actr Facility Provider tombstones are
  unaffected.
- Actr Hosts use a distinct Realm client key in each Realm, so Realms cannot
  correlate a client by its key. An Actr Facility Provider and a key holder's signing
  service know which Realms they created for whom, since they sign for them;
  Realm members do not see this.

## 10. Open work

- Add package selection to the App Profile schema and interoperability vectors in [`contracts/actr`](../../contracts/actr/README.md#app-profile), and implement validation in SDKs, AFPs and the CLI.
- Define JSON Schemas and signing test vectors for Realm management requests.
- Define delegated creation keys with scoped RealmId prefixes and lifetimes.
- Let users create and manage Realms under an Actr Facility Provider's domain
  themselves with Actr Facility Provider accounts (for example OAuth 2.0 authorization
  code with PKCE), with quotas per account.

## 11. References

- [Actr URI](uri.md)
- [Actr Authority Discovery](authority-discovery.md)
- [Actr Realm Membership](realm-membership.md)
- [RFC 3339: Date and Time on the Internet: Timestamps](https://www.rfc-editor.org/rfc/rfc3339.html)
- [RFC 4648: The Base16, Base32, and Base64 Data Encodings](https://www.rfc-editor.org/rfc/rfc4648.html)
- [RFC 8032: Edwards-Curve Digital Signature Algorithm (EdDSA)](https://www.rfc-editor.org/rfc/rfc8032.html)
- [RFC 8785: JSON Canonicalization Scheme (JCS)](https://www.rfc-editor.org/rfc/rfc8785.html)
- [RFC 9476: The .alt Special-Use Top-Level Domain](https://www.rfc-editor.org/rfc/rfc9476.html)
