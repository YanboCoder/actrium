# Loran Admin

App package verification is optional. The standard Loran installation does
not include actr. To enable **Verify package archives**, install an actr CLI
that supports `actr app check-selection` on the AFP server. Put the binary
on the Loran service's PATH or set `LORAN_ADMIN_ACTR_BIN` to its absolute
path, then restart the service. Check the service's environment, which can
differ from your interactive shell.

The Admin UI disables the preview check when the CLI is unavailable.

## Local Front

On **Create app**, select **Local .actr file** as the Front source. Enter the
file name or absolute path as it appears on the Actrium client and the
Publisher signing key ID. A fixed archive needs its SHA-256 digest. For builds
signed again with the same key, select **Allow rebuilds signed by this key**.
The signed Profile carries the selection, including the path. The client
requests permission and checks the archive before opening it.

## Application Publisher

Use **Applications** to manage instances and **Application Templates** to
manage reusable package configurations. Loran assigns IDs when creating an
application or a template. Create a template from the form or paste a JSON
object with `name` and `selection`. The selection has the same
`primary_package`, `front_package` and
`packages` fields used in Create app. Choose a template in Create app to fill
in its package references. Search published Service or Front packages by their
type, including the publisher, name and version.

## Publisher Releases

Sign in as an administrator and choose **Upload signing files** in **Actr
Publisher**. Select a folder with `manifest.toml` at its root and every file
declared in `[[files]]` at its listed relative path. The manifest uses
`actr-package/2` and identifies the Publisher's signing key in
`signature.key-id`. The browser submits the files declared by the manifest.
Extra top-level metadata is accepted in the upload and omitted from the
package manifest shown for review.

Loran checks the uploaded sizes, SHA-256 digests and Workload Profile before
showing the request for review. After approval, choose **Sign and publish**.
The signed archive goes into Loran's Package Store and appears in the
Application Templates package picker. **Download .actr** retrieves the same
archive. Packages sent to Loran with `actr pkg publish` appear in the same picker.

Configure each Publisher's dedicated Ed25519 key ID in the Signer used by the
Issuer. The matching public key must be active in Publisher Registry.

```toml
[services.packages.release_signers]
"publisher.example" = 42
```

Use `services.packages.store` to set the Package Store location. When Publisher
signing is configured, the default is `package-store` under `sqlite_path`.
Loran keeps the reviewed files privately until publication and stores the
signature and archive digest with the signing request. If an older signing
request lacks an archive, choose **Attach signing files** and submit the
matching release folder to publish it.

## Updating an App's packages

After the Owner connects an Admin device, use **Release packages** from the
App detail page. Set `LORAN_PACKAGE_VERIFIER` in the AFP service environment
to the current `actr` executable. The Issuer verifies the proposed archives
against its Publisher pins before signing an updated Profile.

| Stage | Limit |
| --- | --- |
| Local packaging | `actr pkg pack` limits the combined non-container payloads to 64 MiB. Container packaging uses the OCI package and image limits. |
| Publication and Realm verification | Loran hosts and the Realm verifier downloads signed archives up to 1 GiB for every Workload Profile. Allow space for the download, the private verification snapshot, and any staged OCI payload. |
| Runtime loading | Each runtime applies its own package and resource limits. For example, Hyper defaults to a 64 MiB signed payload budget for WebAssembly components. |

To enable Service cutovers, also set `LORAN_ADMIN_READINESS_DIR` to a directory
managed by the deployment operator. Create one subdirectory per full App ID
such as `echo@realm.example` with these files.

| File | Contents |
| --- | --- |
| `actr.toml` | Probe runtime configuration for this Realm's Issuer and signaling, with a dedicated Realm member key and trust for the Front Publisher. |
| `probe.json` | For example, `{"route":"example.Health.Ready"}`. Use a read-only RPC that succeeds when the target can receive traffic. |
| `request.bin` | Optional encoded RPC request. The verifier sends an empty body when this file is absent. |

Use a downloadable Front archive for Service cutovers so AFP can verify its
contract and use it for the readiness call. Unconfigured probes, failed
verification and unsuccessful RPCs leave the current Profile in place.
A rollback checks the previous Service again when its Front can be downloaded.
When the recorded previous selection uses a local Front, the Issuer verifies
the selection and restores it at a new Profile sequence. Actrium checks the
local archive when opening it.
