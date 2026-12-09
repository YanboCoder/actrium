const { createHash, generateKeyPairSync, sign } = require('node:crypto');
const { execFileSync } = require('node:child_process');
const { mkdirSync, readFileSync, writeFileSync } = require('node:fs');
const { join } = require('node:path');

const directory = process.argv[2];
const guestPath = process.argv[3];
const capabilityPath = process.argv[4];
mkdirSync(directory, { recursive: true });
const realm = 'echo@realm.example';
const publisher = 'publisher.example';
const realmKey = createKey('realm-key');
const remainingRealmKey = createKey('remaining-realm-key');
const publisherKey = createKey('publisher-key');
const packageKey = createKey();
const nextPackageKey = createKey();

function sha256(bytes) {
  return createHash('sha256').update(bytes).digest('hex');
}

function createKey(id) {
  const { privateKey, publicKey } = generateKeyPairSync('ed25519');
  const raw = Buffer.from(publicKey.export({ format: 'jwk' }).x, 'base64url');
  return {
    privateKey,
    info: {
      id: id ?? 'actr-pub-' + sha256(raw).slice(0, 16),
      algorithm: 'Ed25519',
      public_key: raw.toString('base64'),
      status: 'active',
    },
  };
}

function sorted(value) {
  if (Array.isArray(value)) return value.map(sorted);
  if (value === null || typeof value !== 'object') return value;
  return Object.fromEntries(Object.keys(value).sort().map(key => [key, sorted(value[key])]));
}

function signed(fields, key) {
  const bytes = Buffer.from(JSON.stringify(sorted(fields)));
  return {
    ...fields,
    signature: {
      key_id: key.info.id,
      algorithm: 'Ed25519',
      value: sign(null, bytes, key.privateKey).toString('base64'),
    },
  };
}

function write(name, value) {
  writeFileSync(join(directory, name), typeof value === 'string' || Buffer.isBuffer(value)
    ? value
    : JSON.stringify(value));
}

const guest = guestPath ? readFileSync(guestPath) : Buffer.from('globalThis.echo = "\u4F60\u597D";\n');
const capabilities = guestPath && !capabilityPath ? '["actor.call", "ui.render"]' : '["ui.render"]';
const contract = Buffer.from(`syntax = "proto3";
package echo;
message Message { string text = 1; }
service Echo { rpc Ping(Message) returns (Message); }
`);
const capabilityManifest = capabilityPath ? readFileSync(capabilityPath) : Buffer.from(JSON.stringify({
  schemaVersion: 1,
  guestEntry: 'workload/guest.js',
  keelApi: '1.0',
  imports: [],
  hostModules: { service: { rpc: ['echo.Echo.Ping'] } },
}));
const manifest = `format = "actr-package/2"
[actr]
publisher = "${publisher}"
name = "echo-front"
version = "1.0.0"
[workload]
profile = "keel.guest/1"
entry = "workload/guest.js"
[workload.keel]
runtime = "js"
guest-api = "keel.guest/1"
capabilities = "workload/capabilities.json"
[host]
profile = "actr.host/1"
api = "^1"
required-capabilities = ${capabilities}
optional-capabilities = ["host:local-storage"]
[extensions.actrium]
title = "Echo"
[dependencies.service]
actr = "${publisher}/echo"
version = "^1"
required = true
contract = "contracts/echo.proto"
[signature]
algorithm = "ed25519"
key-id = "${packageKey.info.id}"
[[files]]
path = "workload/guest.js"
role = "workload"
media-type = "text/javascript"
size = ${guest.length}
sha256 = "${sha256(guest)}"
[[files]]
path = "contracts/echo.proto"
role = "contract"
media-type = "application/protobuf"
size = ${contract.length}
sha256 = "${sha256(contract)}"
[[files]]
path = "workload/capabilities.json"
role = "profile"
media-type = "application/json"
size = ${capabilityManifest.length}
sha256 = "${sha256(capabilityManifest)}"
`;

write('manifest.toml', manifest);
write('manifest.sig', sign(null, Buffer.from(manifest), packageKey.privateKey));
mkdirSync(join(directory, 'workload'), { recursive: true });
mkdirSync(join(directory, 'contracts'), { recursive: true });
write('workload/guest.js', guest);
write('workload/capabilities.json', capabilityManifest);
write('contracts/echo.proto', contract);
execFileSync('tar.exe', ['-a', '--options', 'zip:compression=store', '-cf', 'echo-front.zip',
  'manifest.toml', 'manifest.sig', 'workload/guest.js', 'contracts/echo.proto', 'workload/capabilities.json'],
  { cwd: directory, stdio: 'inherit' });
write('package-key.bin', Buffer.from(packageKey.info.public_key, 'base64'));
write('wrong-key.bin', Buffer.from(nextPackageKey.info.public_key, 'base64'));
write('invite.txt', 'ri_' + Buffer.from(JSON.stringify({
  schema: 'actr.realm-invite/v1',
  realm,
  secret: Buffer.alloc(32, 1).toString('base64url'),
})).toString('base64url'));

function authorityDescriptor(sequence, keys, key) {
  return {
    version: 1,
    authority: 'actr://realm.example',
    services: [{ rel: 'apps', href: 'https://realm.example/apps', protocol: 'actr-app-profile/1' }],
    app_signing_keys: signed({ sequence, keys }, key),
  };
}

write('authority.json', authorityDescriptor(1, [realmKey.info], realmKey));
write('authority-with-fallback.json', authorityDescriptor(1, [realmKey.info, remainingRealmKey.info], realmKey));
write('authority-revoked.json', authorityDescriptor(2, [remainingRealmKey.info], remainingRealmKey));

function publisherDescriptor(sequence, keys) {
  return {
    version: 1,
    authority: `actr://${publisher}`,
    services: [{ rel: 'contracts', href: `https://${publisher}/contracts` }],
    publisher: signed({
      schema: 'actr.publisher/v1',
      domain: publisher,
      sequence,
      profile_signing_keys: [publisherKey.info],
      keys,
      profile_issued_at: new Date(Date.now() - 60_000).toISOString(),
      profile_expires_at: new Date(Date.now() + 3_600_000).toISOString(),
    }, publisherKey),
  };
}

write('publisher.json', publisherDescriptor(1, [packageKey.info]));
write('publisher-next.json', publisherDescriptor(2, [
  { ...packageKey.info, status: 'retired' },
  nextPackageKey.info,
]));
write('publisher-revoked.json', publisherDescriptor(3, [nextPackageKey.info]));

function target(name, digest) {
  return {
    href: `https://${publisher}/${name}.actr`,
    type: `${publisher}/${name}@1.0.0`,
    sha256: digest,
  };
}

const profile = {
  schema: 'actr.app/v1',
  sequence: 1,
  app: { name: realm, display_name: 'Echo', status: 'active', application_template_id: 'echo' },
  primary_package: 'service',
  front_package: 'front',
  packages: {
    service: target('echo', 'a'.repeat(64)),
    front: {
      ...target('echo-front', sha256(readFileSync(join(directory, 'echo-front.zip')))),
      dependencies: { service: 'service' },
    },
  },
  issuer: { url: 'https://issuer.example', keys: [{ ...realmKey.info, id: '7' }] },
  provider: {
    id: 'provider.example',
    signaling: [{
      url: 'wss://signal.provider.example/ws',
      priority: 10,
      control_plane_id: 'provider.example/v1',
      ticket_audience: 'signal',
    }],
    ice: [{ urls: ['stun:stun.provider.example:3478'] }],
  },
  policy: { membership: 'invite-only' },
  issued_at: new Date(Date.now() - 60_000).toISOString(),
};
write('profile.json', signed(profile, realmKey));
const { app, ...legacyFields } = profile;
write('legacy-profile.json', signed({ ...legacyFields, schema: 'actr.realm/v1', realm: app }, realmKey));
write('profile-local.json', signed({
  ...profile,
  packages: {
    ...profile.packages,
    front: {
      href: 'front.actr',
      type: profile.packages.front.type,
      dependencies: { service: 'service' },
      local_path: { signing_key_id: packageKey.info.id, allow_rebuild: true },
    },
  },
}, realmKey));
write('profile-fallback.json', signed(profile, remainingRealmKey));
write('profile-new.json', signed({ ...profile, sequence: 2 }, realmKey));
write('legacy-profile-upgrade.json', readFileSync(join(__dirname, 'fixtures', 'legacy-profile-upgrade.json')));
write('profile-retired.json', signed({
  ...profile,
  sequence: 3,
  app: { ...profile.app, status: 'retired' },
}, remainingRealmKey));
