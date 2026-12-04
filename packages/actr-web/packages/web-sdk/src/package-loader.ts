/**
 * Unverified .actr package inspection helpers.
 *
 * These helpers only parse the ZIP and manifest. They DO NOT verify
 * manifest.sig, signing trust, or any manifest-declared content hash. Every
 * returned field is attacker-controlled when the input package is untrusted.
 * Never eval the returned JavaScript or instantiate the returned WASM.
 *
 * Executable workload loading belongs to actr.sw.js, which delegates package
 * verification to the Rust Web host before extracting binary or glue content.
 *
 * .actr ZIP structure (all entries STORE / no compression):
 *   manifest.toml             - package manifest (TOML)
 *   manifest.sig              - Ed25519 signature (64 bytes)
 *   bin/actr.wasm        - WASM binary
 *   resources/glue.js     - wasm-bindgen JS glue
 *   resources/actr.sw.js - Service Worker entry
 */

import { parse } from 'smol-toml';

/**
 * Parsed manifest.toml manifest
 */
export interface UnverifiedActrManifest {
  format: 'actr-package/2';
  actr: { publisher: string; name: string; version: string };
  workload: { profile: string; entry: string };
  signature: { algorithm: string; 'key-id': string };
  files: Array<{ path: string; role: string; 'media-type': string; sha256: string; size: number }>;
}

/**
 * Result of parsing a .actr package
 */
export interface UnverifiedLoadedActrPackage {
  /** Unverified manifest text parsed from manifest.toml. */
  manifest: UnverifiedActrManifest;
  /** Unverified raw WASM bytes. Never instantiate these bytes. */
  wasmBytes: Uint8Array;
  /** Unverified JS source text. Never evaluate this text. */
  jsGlue: string | null;
  /** Unverified Service Worker source text. Never register or evaluate it. */
  actrSwJs: string | null;
  /** Unverified ZIP entries: filename → bytes. */
  files: Map<string, Uint8Array>;
}

/** @deprecated Use UnverifiedActrManifest; this parser does not verify packages. */
export type ActrManifest = UnverifiedActrManifest;

/**
 * @deprecated Use UnverifiedLoadedActrPackage; none of its contents are
 * authenticated and executable fields must not be executed.
 */
export type LoadedActrPackage = UnverifiedLoadedActrPackage;

// ── ZIP parser (STORE-only) ──

/**
 * Parse a ZIP file with STORE compression (no deflate).
 * .actr packages always use CompressionMethod::Stored.
 */
function parseStoreZip(buffer: ArrayBuffer): Map<string, Uint8Array> {
  const view = new DataView(buffer);
  const bytes = new Uint8Array(buffer);
  const entries = new Map<string, Uint8Array>();
  let offset = 0;

  while (offset + 30 <= buffer.byteLength) {
    const sig = view.getUint32(offset, true);
    if (sig !== 0x04034b50) break; // not a Local File Header

    const compressedSize = view.getUint32(offset + 18, true);
    const filenameLen = view.getUint16(offset + 26, true);
    const extraLen = view.getUint16(offset + 28, true);

    const filenameBytes = bytes.subarray(offset + 30, offset + 30 + filenameLen);
    const filename = new TextDecoder().decode(filenameBytes);

    const dataStart = offset + 30 + filenameLen + extraLen;
    const dataEnd = dataStart + compressedSize;

    if (dataEnd > buffer.byteLength) break;

    entries.set(filename, bytes.slice(dataStart, dataEnd));
    offset = dataEnd;
  }

  return entries;
}

function manifestTable(value: unknown, name: string): Record<string, unknown> {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    throw new Error(`Invalid .actr package: expected a ${name} table`);
  }
  return value as Record<string, unknown>;
}

function manifestString(table: Record<string, unknown>, field: string): string {
  const value = table[field];
  if (typeof value !== 'string' || value.trim() === '') {
    throw new Error(`Invalid .actr package: expected a nonempty ${field} string`);
  }
  return value;
}

function parseActrToml(text: string): UnverifiedActrManifest {
  const { format, actr, workload, signature, files } = parse(text);
  if (format !== 'actr-package/2') throw new Error('Invalid .actr package: expected actr-package/2');
  if (!Array.isArray(files)) throw new Error('Invalid .actr package: expected a files array');

  const actrTable = manifestTable(actr, 'actr');
  const workloadTable = manifestTable(workload, 'workload');
  const signatureTable = manifestTable(signature, 'signature');

  return {
    format,
    actr: {
      publisher: manifestString(actrTable, 'publisher'),
      name: manifestString(actrTable, 'name'),
      version: manifestString(actrTable, 'version'),
    },
    workload: {
      profile: manifestString(workloadTable, 'profile'),
      entry: manifestString(workloadTable, 'entry'),
    },
    signature: {
      algorithm: manifestString(signatureTable, 'algorithm'),
      'key-id': manifestString(signatureTable, 'key-id'),
    },
    files: files.map((entry) => {
      const table = manifestTable(entry, 'file');
      const { size } = table;
      if (typeof size !== 'number' || !Number.isSafeInteger(size) || size < 0) {
        throw new Error('Invalid .actr package: expected a nonnegative integer file size');
      }
      return {
        path: manifestString(table, 'path'),
        role: manifestString(table, 'role'),
        'media-type': manifestString(table, 'media-type'),
        sha256: manifestString(table, 'sha256'),
        size,
      };
    }),
  };
}

// ── Public API ──

/**
 * Fetch and inspect a .actr package from a URL without verification.
 *
 * This is suitable only for non-security-sensitive display and diagnostics.
 * It does not perform pre-validation. Do not execute any returned content.
 *
 * @param url - URL of the .actr package
 * @returns Unverified package contents
 */
export async function loadUnverifiedActrPackage(
  url: string
): Promise<UnverifiedLoadedActrPackage> {
  const resp = await fetch(url);
  if (!resp.ok) {
    throw new Error(`Failed to fetch .actr package: ${resp.status} ${resp.statusText} (${url})`);
  }
  const buffer = await resp.arrayBuffer();
  return parseUnverifiedActrPackage(buffer);
}

/**
 * Inspect raw .actr package bytes without verification.
 *
 * The result has not passed signature or hash verification. It must never be
 * used as an executable workload or as trusted package metadata.
 *
 * @param buffer - Raw .actr ZIP bytes
 * @returns Unverified package contents
 */
export function parseUnverifiedActrPackage(buffer: ArrayBuffer): UnverifiedLoadedActrPackage {
  const files = parseStoreZip(buffer);

  // Parse manifest
  const tomlBytes = files.get('manifest.toml');
  if (!tomlBytes) {
    throw new Error('Invalid .actr package: missing manifest.toml');
  }
  const manifest = parseActrToml(new TextDecoder().decode(tomlBytes));

  const entry = manifest.workload.entry;
  const declaredWasm = manifest.files.some(
    (file) =>
      file.path === entry && file.role === 'workload' && file['media-type'] === 'application/wasm',
  );
  const wasmBytes = declaredWasm ? files.get(entry) : undefined;
  if (!wasmBytes) throw new Error('Invalid .actr package: missing declared WASM workload');

  const resource = (path: string): string | null => {
    if (!manifest.files.some(file => file.path === path && file.role === 'resource')) return null;
    const bytes = files.get(path);
    return bytes ? new TextDecoder().decode(bytes) : null;
  };
  const jsGlue = resource('resources/glue.js');
  const actrSwJs = resource('resources/actr.sw.js');

  return { manifest, wasmBytes, jsGlue, actrSwJs, files };
}

/**
 * @deprecated Use loadUnverifiedActrPackage. Despite its historical name,
 * this function does not verify signatures or hashes. Never execute its output.
 */
export async function loadActrPackage(url: string): Promise<LoadedActrPackage> {
  return loadUnverifiedActrPackage(url);
}

/**
 * @deprecated Use parseUnverifiedActrPackage. Despite its historical name,
 * this function does not verify signatures or hashes. Never execute its output.
 */
export function parseActrPackage(buffer: ArrayBuffer): LoadedActrPackage {
  return parseUnverifiedActrPackage(buffer);
}
