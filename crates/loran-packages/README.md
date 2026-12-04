# loran-packages

`loran-packages` is Loran's content-addressed hosting for `.actr` files. It is
a plain static download service: each configured file is served by its
SHA-256 digest, so a Realm Profile's `packages[ref].href` may point at it.

The component does not resolve URI targets and is not advertised in the
authority descriptor. It is independent of authority discovery and of the
Publisher Registry:

- `/.well-known/actr` publishes the authority descriptor;
- the Publisher Registry manages Publisher identities and signing keys;
- `loran-packages` serves package bytes.

The default Loran daemon mounts the component at `/actr/packages`. Local files
are listed under `[services.packages]` as absolute `.actr` paths:

```toml
[[services.packages.artifacts]]
path = "/srv/actr/packages/echo-ui-1.0.0.actr"
publisher_public_key = "<base64 Ed25519 public key>"
```

Use the `public_key` value from the Publisher's public key file. Loran verifies
the signed `actr-package/2` archive with that key before indexing it. Each file
is served at `/actr/packages/artifact?sha256=<digest>`. The digest is
computed at startup; a file whose bytes change afterwards is no longer served
under the old digest. Each download streams a temporary file verified against
the requested digest. Consumers still verify the SHA-256 given by the Realm
Profile. Package hosting can equally move to another Loran node, an object
store, or a CDN without changing the Actr.

See the [Actr Realm Profile specification](../../actr/protocols/realm-profile.md).

## Publish a package

Publication and Realm download verification require signed `actr-package/2`
archives and support up to 1 GiB for every Workload Profile. Local `actr pkg pack` caps the
sum of non-container payloads at 64 MiB. Each runtime applies its own loading
limits.

Loran stops an upload or download after 30 seconds without progress or
30 minutes total and releases its transfer slot.

Set `[services.packages].store` to an absolute operator-managed directory.
Give the Loran service account write access to the store and enable the Loran
Admin API. Obtain a Bearer token from `POST /admin/api/auth/login`, set
`ACTR_ADMIN_TOKEN`, and publish a signed package:

```sh
actr pkg publish --package service.actr \
  --to https://packages.example
```

The CLI uses the configured Publisher keychain or `--pubkey` to supply a
verification key. It uploads missing segments over authenticated HTTPS and
reuses completed segments on retry. A client can also send the signed archive
as an `application/octet-stream` body to `POST /admin/api/packages` using
`Authorization: Bearer <token>`. That endpoint uses the registered Publisher
key by default or an operator-selected hexadecimal Ed25519 public key in
`X-Actr-Publisher-Key`. Loran verifies the complete archive before promoting
its segments and publishing the index. Downloads can reuse verified content.

Uncommitted segments expire after an hour. Loran reclaims expired segments
every five minutes and evicts the oldest pending segments as needed to stay
within 2 GiB and 8,192 segments. A retry can reuse pending segments that are
still available. Loran also reclaims pending segments under disk pressure
before reserving space for incoming data. After a restart, Loran checks any
interrupted publication and reclaims its unreferenced promoted segments.

The result includes the whole-archive SHA-256 and download URL. With the standard route, use
`https://packages.example/actr/packages/artifact?sha256=<digest>` as the
Realm Profile package URL. `actr realm fetch-packages` verifies the downloaded
archive against the selected digest and the Publisher Profile. An ordinary
full-archive download remains available when content reuse is unavailable.
