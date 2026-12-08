# Native RTC, TURN and SQLite dependencies

The native WebRTC and RTC client crates resolve from crates.io at `0.21.3`.
The separate Loran TURN/STUN server crates remain on crates.io `0.17.3`.
Exact declarations are in the [root `Cargo.toml`](../../Cargo.toml).

| Crates | Published source | Required upstream changes |
| --- | --- | --- |
| `webrtc` | [0.21.3](https://github.com/webrtc-rs/webrtc/releases/tag/v0.21.3) | Includes [#928](https://github.com/webrtc-rs/webrtc/pull/928), [#944](https://github.com/webrtc-rs/webrtc/pull/944), and [#946](https://github.com/webrtc-rs/webrtc/pull/946). |
| `rtc`, `rtc-turn`, `rtc-rtp` and the RTC protocol crates | crates.io `0.21.3` | Includes [rtc #274](https://github.com/webrtc-rs/rtc/pull/274) and subsequent RTC fixes. |
| `turn`, `stun`, `webrtc-util` | crates.io `0.17.3` | Includes [#896](https://github.com/webrtc-rs/webrtc/pull/896), [#927](https://github.com/webrtc-rs/webrtc/pull/927), [#930](https://github.com/webrtc-rs/webrtc/pull/930), [#932](https://github.com/webrtc-rs/webrtc/pull/932), [#934](https://github.com/webrtc-rs/webrtc/pull/934), and [#936](https://github.com/webrtc-rs/webrtc/pull/936). |

## Registry consumers

The workspace and published Actr crates now use the same native RTC source
and compatible types. Generated Rust apps no longer add RTC overrides. When
upgrading an app to a release that includes [#359](https://github.com/Actrium/actrium/issues/359),
remove any old `webrtc`, `rtc`, `rtc-turn`, and `rtc-rtp` Git overrides from its
workspace root and let Cargo update the app lockfile. Unrelated overrides can
remain.

The generated app's default dependency graph uses SQLite through
`actr-hyper` and `rusqlite`. Apps using older registry releases need to upgrade
to an Actr release built with `rusqlite` 0.41 and refresh their lockfile to
receive the bundled SQLite fix for RUSTSEC-2026-0459.

Loran crates such as `loran-server` resolve crates.io `sqlx` `=0.9.1`, which
supports `rusqlite` 0.41's `libsqlite3-sys 0.39` without a `[patch.crates-io]`
override. Consumers upgrading from an older release with a `sqlx` Git override
can remove it and refresh their lockfile.

The `sqlx` 0.9.1 update also moves the PostgreSQL backend from `whoami` 1.6.1 to
2.1.3. For deployments that rely on the OS account lookup for the default
database username, the inferred username can change, especially in containers
where the process UID has no passwd entry. Set the database username explicitly
when relying on a particular PostgreSQL role.

`turn` 0.17.3 provides the APIs required by `loran-stun`. Release Train
Basic Verify checks the registry-resolved STUN package before running the
release dry-run. The release train also checks the package before uploading
Rust crates.

The `turn` implementation provides the UDP TURN/STUN profile used here;
TCP/TLS/DTLS TURN, OAuth, USERHASH, DONT-FRAGMENT socket control, and RFC 5780
NAT behavior discovery remain outside this profile. Each deployment exposes one
configured relay address family. This implementation has not received independent
RFC conformance certification.
