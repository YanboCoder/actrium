import { expect, test } from 'vitest';
import { parseUnverifiedActrPackage } from './package-loader.js';

function storedEntries(entries: Array<[string, Uint8Array]>): ArrayBuffer {
  const encoder = new TextEncoder();
  const members = entries.map(([path, content]) => ({ path: encoder.encode(path), content }));
  const bytes = new Uint8Array(
    members.reduce((size, { path, content }) => size + 30 + path.length + content.length, 0),
  );
  const view = new DataView(bytes.buffer);
  let offset = 0;
  for (const { path, content } of members) {
    view.setUint32(offset, 0x04034b50, true);
    view.setUint32(offset + 18, content.length, true);
    view.setUint32(offset + 22, content.length, true);
    view.setUint16(offset + 26, path.length, true);
    bytes.set(path, offset + 30);
    bytes.set(content, offset + 30 + path.length);
    offset += 30 + path.length + content.length;
  }
  return bytes.buffer;
}

test('inspects a v2 manifest with TOML comments and an extensionless workload', () => {
  const wasm = Uint8Array.of(0, 97, 115, 109, 1, 0, 0, 0);
  const manifest = `
format = "actr-package/2"

[actr] # Package identity
publisher = "acme"
name = "echo"
version = "1.0.0"

[ workload ] # The declared path is authoritative.
profile = "actr.browser/1"
entry = "bin/actr"

[signature]
algorithm = "ed25519"
"key-id" = "fixture"

[[files]] # The workload file inventory
path = "bin/actr"
role = "workload"
media-type = "application/wasm"
sha256 = "${'0'.repeat(64)}"
size = 0x8
`;
  const archive = storedEntries([
    ['manifest.toml', new TextEncoder().encode(manifest)],
    ['bin/actr', wasm],
  ]);
  const parsed = parseUnverifiedActrPackage(archive);

  expect(parsed.manifest.actr.name).toBe('echo');
  expect(parsed.manifest.workload.entry).toBe('bin/actr');
  expect(parsed.manifest.files[0].size).toBe(wasm.byteLength);
  expect(parsed.wasmBytes).toEqual(wasm);
});
