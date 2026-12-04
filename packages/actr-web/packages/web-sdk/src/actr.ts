/**
 * Unified Actr API
 *
 * Peer-to-peer Actr runtime:
 * - signaling and WebRTC coordination
 * - WASM handler (UnifiedDispatcher)
 * - callRaw / call on a peer actr
 *
 * Kotlin uses UnifiedHandler + ContextBridge.
 */

import { initActrDom, type ActrDomRuntime } from '@actrium/actr-dom';
import { ActrRef } from './actr-ref';
import type { ActrClientConfig } from './config';
import { DEFAULT_CONFIG } from './config';
import { ActrError } from './errors';
import type { ConnectionState, RpcOptions, SubscriptionCallback, UnsubscribeFn } from './types';

/**
 * Actr configuration.
 */
export interface ActrConfig extends ActrClientConfig {
  /**
   * WASM handler URL.
   *
   * The Service Worker hosts the WASM handler; the handler itself
   * registers a workload and routes outbound calls through
   * `ctx.call_raw()`.
   */
  wasmUrl?: string;
}

/**
 * Actr runtime.
 *
 * Peer-to-peer Actr wrapper.
 */
export class Actr {
  private config: Required<ActrConfig>;
  private domRuntime: ActrDomRuntime | null = null;
  private actrRef: ActrRef | null = null;
  private connectionState: ConnectionState;
  private eventListeners: Map<string, Set<(...args: unknown[]) => void>>;

  private constructor(config: Required<ActrConfig>) {
    this.config = config;
    this.connectionState = 'disconnected' as ConnectionState;
    this.eventListeners = new Map();
  }

  /**
   *  Actr
   */
  static async create(config: ActrConfig): Promise<Actr> {
    const fullConfig = {
      ...DEFAULT_CONFIG,
      ...config,
      retry: {
        ...DEFAULT_CONFIG.retry,
        ...config.retry,
      },
    } as Required<ActrConfig>;

    if (!fullConfig.signalingUrl) {
      throw ActrError.configError('signalingUrl is required');
    }
    if (!fullConfig.realm) {
      throw ActrError.configError('realm is required');
    }

    const actr = new Actr(fullConfig);
    await actr.initialize();
    return actr;
  }

  /**
   *
   */
  private async initialize(): Promise<void> {
    try {
      this.connectionState = 'connecting' as ConnectionState;
      this.emit('stateChange', this.connectionState);

      this.domRuntime = await initActrDom({
        serviceWorkerUrl: this.config.serviceWorkerPath || '/actr.sw.js',
        webrtcConfig: {
          iceServers: this.config.iceServers || [{ urls: 'stun:stun.l.google.com:19302' }],
          iceTransportPolicy: this.config.iceTransportPolicy,
        },
        runtimeConfig: this.config.runtimeConfig as unknown as Record<string, unknown> | undefined,
      });

      this.actrRef = new ActrRef(this.domRuntime);

      this.actrRef.on('stateChange', ((state: ConnectionState) => {
        this.connectionState = state;
        this.emit('stateChange', state);
      }) as (...args: unknown[]) => void);

      this.connectionState = 'connected' as ConnectionState;
      this.emit('stateChange', this.connectionState);

      if (this.config.debug) {
        console.log('[Actr] Initialized successfully');
      }
    } catch (error) {
      this.connectionState = 'failed' as ConnectionState;
      this.emit('stateChange', this.connectionState);
      throw ActrError.fromWasmError(error);
    }
  }

  /**
   *  ActrRef
   */
  getActrRef(): ActrRef {
    if (!this.actrRef) {
      throw ActrError.connectionError('Actr not initialized');
    }
    return this.actrRef;
  }

  /**
   * Perform RPC call (raw payload).
   */
  async callRaw(routeKey: string, payload: Uint8Array, timeout?: number): Promise<Uint8Array> {
    if (!this.actrRef) {
      throw ActrError.connectionError('Actr not initialized');
    }

    try {
      const response = await this.actrRef.callRaw(routeKey, payload, timeout);
      if (this.config.debug) {
        console.log(`[Actr] callRaw ${routeKey}`);
      }
      return response;
    } catch (error) {
      throw ActrError.fromWasmError(error);
    }
  }

  /**
   *  RPC
   */
  async call<TRequest, TResponse>(
    service: string,
    method: string,
    request: TRequest,
    options?: RpcOptions
  ): Promise<TResponse> {
    if (!this.actrRef) {
      throw ActrError.connectionError('Actr not initialized');
    }

    try {
      const timeout = options?.timeout || this.config.connectionTimeout;
      const response = await this.actrRef.call<TRequest, TResponse>(
        service,
        method,
        request,
        timeout
      );

      if (this.config.debug) {
        console.log(`[Actr] Called ${service}.${method}`);
      }
      return response;
    } catch (error) {
      throw ActrError.fromWasmError(error);
    }
  }

  /**
   *
   */
  async subscribe<T>(topic: string, callback: SubscriptionCallback<T>): Promise<UnsubscribeFn> {
    if (!this.actrRef) {
      throw ActrError.connectionError('Actr not initialized');
    }

    try {
      return await this.actrRef.subscribe<T>(topic, callback);
    } catch (error) {
      throw ActrError.fromWasmError(error);
    }
  }

  getConnectionState(): ConnectionState {
    return this.connectionState;
  }

  isConnected(): boolean {
    return this.connectionState === ('connected' as ConnectionState);
  }

  on(event: string, listener: (...args: unknown[]) => void): void {
    if (!this.eventListeners.has(event)) {
      this.eventListeners.set(event, new Set());
    }
    this.eventListeners.get(event)?.add(listener);
  }

  off(event: string, listener: (...args: unknown[]) => void): void {
    this.eventListeners.get(event)?.delete(listener);
  }

  private emit(event: string, ...args: unknown[]): void {
    this.eventListeners.get(event)?.forEach((listener) => listener(...args));
  }

  async close(): Promise<void> {
    if (this.actrRef) {
      this.actrRef.dispose();
      this.actrRef = null;
    }
    if (this.domRuntime) {
      this.domRuntime.dispose();
      this.domRuntime = null;
    }
    this.connectionState = 'disconnected' as ConnectionState;
    this.emit('stateChange', this.connectionState);

    if (this.config.debug) {
      console.log('[Actr] Closed');
    }
  }
}

/**
 * Create an Actr (high-level API).
 *
 * @example
 * ```typescript
 * import { createActr } from '@actrium/actr-web';
 *
 * const actr = await createActr({
 *   signalingUrl: 'ws://localhost:8081/signaling/ws',
 *   realm: 'demo',
 *   serviceWorkerPath: '/actr.sw.js',
 * });
 *
 * // Use the actr
 * const response = await actr.callRaw('echo.EchoService.Echo', encoded);
 * ```
 */
export async function createActr(config: ActrConfig): Promise<Actr> {
  return Actr.create(config);
}
