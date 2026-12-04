/**
 * Actr Web SDK
 *
 * High-level TypeScript SDK for Actr Web platform
 *
 * WASM-DOM architecture:
 * - DOM layer: @actrium/actr-dom (HAL)
 * - Service Worker layer: hosts WASM runtime
 * - UI layer: SDK wraps WASM for application use
 */

export * from './actr';
export * from './config';
export * from './errors';
export * from './types';
export * from './actr-ref';
// Package inspection only. The explicitly named APIs return unverified data;
// historical short names remain deprecated for source compatibility.
export * from './package-loader';

// Unified API
export { Actr, createActr } from './actr';
export type { ActrConfig } from './actr';
export {
  loadUnverifiedActrPackage,
  parseUnverifiedActrPackage,
  loadActrPackage,
  parseActrPackage,
} from './package-loader';
export type {
  UnverifiedActrManifest,
  UnverifiedLoadedActrPackage,
  ActrManifest,
  LoadedActrPackage,
} from './package-loader';
