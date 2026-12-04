/**
 * ActrRef - Actr reference
 *
 * Bridges: @actrium/actr-dom and Service Worker WASM
 */

import {
  ActrDomRuntime,
  RpcResponsePayload,
  SubscriptionDataPayload,
  WebRtcEventPayload,
} from '@actrium/actr-dom';
import type { SubscriptionCallback, UnsubscribeFn } from './types';

/**
 * RPC
 */
export interface RpcRequest<T = unknown> {
  service: string;
  method: string;
  params: T;
  timeout?: number;
}

/**
 * Actr reference.
 *
 * High-level API:
 * - call(): RPC (State Path, 30-40ms)
 * - subscribe(): subscribe to topic (Fast Path, 6-13ms)
 * - on(): event listener (<5ms)
 */
export class ActrRef {
  private domRuntime: ActrDomRuntime;
  private requestId = 0;

  /** Pending RPC requests */
  private pendingRequests = new Map<
    string,
    {
      resolve: (value: Uint8Array) => void;
      reject: (error: Error) => void;
      timeout: number;
    }
  >();

  /**  */
  private subscriptions = new Map<string, Set<SubscriptionCallback<any>>>();

  /**  */
  private eventListeners = new Map<string, Set<(...args: any[]) => void>>();
  private peerPaths = new Map<string, { rtc: boolean; relay: boolean }>();
  private openRpcChannels = new Set<string>();
  private disconnectedRtcPeers = new Set<string>();

  constructor(domRuntime: ActrDomRuntime) {
    this.domRuntime = domRuntime;
    this.setupMessageHandlers();
  }

  /**
   * Set up Service Worker message handlers.
   */
  private setupMessageHandlers(): void {
    const bridge = this.domRuntime.getSWBridge();

    bridge.onMessage((message) => {
      switch (message.type) {
        case 'control_response':
          this.handleRpcResponse(message.payload);
          break;

        case 'subscription_data':
          this.handleSubscriptionData(message.payload);
          break;

        case 'webrtc_event':
          this.handleWebRtcEvent(message.payload);
          break;

        case 'webrtc_command':
          // Handled by WebRTC Coordinator, ignore here
          break;

        default:
          console.warn(`[ActrRef] Unknown message type: ${(message as any).type}`);
      }
    });
  }

  /**
   * Handle RPC response.
   */
  private handleRpcResponse(payload: RpcResponsePayload): void {
    const { request_id, data, error } = payload;

    const pending = this.pendingRequests.get(request_id);
    if (!pending) {
      console.warn(`[ActrRef] No pending request for ${request_id}`);
      return;
    }

    clearTimeout(pending.timeout);
    this.pendingRequests.delete(request_id);

    if (error) {
      pending.reject(new Error(`RPC error [${error.code}]: ${error.message}`));
    } else {
      pending.resolve(data ?? new Uint8Array());
    }
  }

  /**
   * Handle subscription data.
   */
  private handleSubscriptionData(payload: SubscriptionDataPayload): void {
    const { topic, data } = payload;

    const callbacks = this.subscriptions.get(topic);
    if (!callbacks || callbacks.size === 0) {
      return;
    }

    for (const callback of callbacks) {
      try {
        callback(data);
      } catch (error) {
        console.error(`[ActrRef] Subscription callback error:`, error);
      }
    }
  }

  /**
   *  WebRTC
   */
  private handleWebRtcEvent(payload: WebRtcEventPayload): void {
    const { eventType, data } = payload;

    switch (eventType) {
      case 'connection_state_changed':
        this.emit('stateChange', data.state);
        this.emit('connectionStateChanged', {
          state: data.state,
          peerId: data.peerId,
        });
        if (data.state === 'connected') {
          this.disconnectedRtcPeers.delete(data.peerId);
          if (this.openRpcChannels.has(data.peerId)) {
            this.updatePeerPath(data.peerId, 'rtc', true);
          }
        } else if (data.state === 'disconnected') {
          this.disconnectedRtcPeers.add(data.peerId);
          this.updatePeerPath(data.peerId, 'rtc', false);
        } else if (data.state === 'failed' || data.state === 'closed') {
          this.openRpcChannels.delete(data.peerId);
          this.disconnectedRtcPeers.delete(data.peerId);
          this.updatePeerPath(data.peerId, 'rtc', false);
        }
        break;

      case 'datachannel_open':
        if (data.channelId === 0) {
          this.openRpcChannels.add(data.peerId);
          if (!this.disconnectedRtcPeers.has(data.peerId)) {
            this.updatePeerPath(data.peerId, 'rtc', true);
          }
        }
        break;

      case 'datachannel_close':
        if (data.channelId === 0) {
          this.openRpcChannels.delete(data.peerId);
          this.updatePeerPath(data.peerId, 'rtc', false);
        }
        break;

      case 'relay_state_changed':
        this.updatePeerPath(data.peerId, 'relay', data.connected);
        break;

      case 'network_path_changed':
        break;

      default:
        console.log(`[ActrRef] WebRTC event: ${eventType}`, data);
    }
  }

  private updatePeerPath(peerId: string, path: 'rtc' | 'relay', connected: boolean): void {
    const paths = this.peerPaths.get(peerId) ?? { rtc: false, relay: false };
    const wasConnected = paths.rtc || paths.relay;
    paths[path] = connected;
    const isConnected = paths.rtc || paths.relay;
    if (isConnected) this.peerPaths.set(peerId, paths);
    else this.peerPaths.delete(peerId);
    if (wasConnected !== isConnected) {
      this.emit(isConnected ? 'peerConnected' : 'peerDisconnected', { peerId });
    }
    // An individual wire failure never rejects unrelated RPCs or bypasses
    // their delivery/deadline handling in the Service Worker.
  }

  /**
   * call() - RPC call (State Path)
   *
   * @param service - service name
   * @param method - method name
   * @param params - request params
   * @param timeout - timeout in ms, default 30000ms
   */
  async call<TReq = unknown, TRes = unknown>(
    service: string,
    method: string,
    params: TReq,
    timeout: number = 30000
  ): Promise<TRes> {
    const requestId = `req_${++this.requestId}_${Date.now()}`;

    const promise = new Promise<TRes>((resolve, reject) => {
      const timeoutHandle = window.setTimeout(() => {
        this.pendingRequests.delete(requestId);
        reject(new Error(`RPC timeout after ${timeout}ms`));
      }, timeout);

      this.pendingRequests.set(requestId, {
        resolve: (data: Uint8Array) => resolve(data as unknown as TRes),
        reject,
        timeout: timeoutHandle,
      });
    });

    const request: RpcRequest<TReq> = {
      service,
      method,
      params,
      timeout,
    };

    this.domRuntime.getSWBridge().sendToSW({
      type: 'control',
      payload: {
        action: 'rpc_call',
        request_id: requestId,
        request,
      },
    });

    return promise;
  }

  /**
   * callRaw() - Send raw RPC payload (Raw bytes).
   * TODO: Prefer typed call() once Phase 1 RPC path is fully wired.
   */
  async callRaw(
    routeKey: string,
    payload: Uint8Array,
    timeout: number = 30000
  ): Promise<Uint8Array> {
    // TODO: Prefer typed call() once Phase 1 RPC path is fully wired.
    const requestId = `req_${++this.requestId}_${Date.now()}`;

    const promise = new Promise<Uint8Array>((resolve, reject) => {
      const timeoutHandle = window.setTimeout(() => {
        this.pendingRequests.delete(requestId);
        reject(new Error(`RPC timeout after ${timeout}ms`));
      }, timeout);

      this.pendingRequests.set(requestId, {
        resolve,
        reject,
        timeout: timeoutHandle,
      });
    });

    this.domRuntime.getSWBridge().sendToSW({
      type: 'control',
      payload: {
        action: 'rpc_call',
        request_id: requestId,
        request: {
          route_key: routeKey,
          payload,
          timeout,
        },
      },
    });

    return promise;
  }

  /**
   * subscribe() - subscribe to topic (Fast Path)
   *
   * @param topic -
   * @param callback -
   */
  async subscribe<T = unknown>(
    topic: string,
    callback: SubscriptionCallback<T>
  ): Promise<UnsubscribeFn> {
    let callbacks = this.subscriptions.get(topic);
    if (!callbacks) {
      callbacks = new Set();
      this.subscriptions.set(topic, callbacks);

      this.domRuntime.getSWBridge().sendToSW({
        type: 'control',
        payload: {
          action: 'subscribe',
          topic,
        },
      });
    }

    callbacks.add(callback);

    return () => {
      const currentCallbacks = this.subscriptions.get(topic);
      if (!currentCallbacks) return;

      currentCallbacks.delete(callback);

      if (currentCallbacks.size === 0) {
        this.subscriptions.delete(topic);

        this.domRuntime.getSWBridge().sendToSW({
          type: 'control',
          payload: {
            action: 'unsubscribe',
            topic,
          },
        });
      }
    };
  }

  /**
   * on() -
   *
   * @param event -
   * @param callback -
   */
  on(event: string, callback: (...args: unknown[]) => void): UnsubscribeFn {
    let callbacks = this.eventListeners.get(event);
    if (!callbacks) {
      callbacks = new Set();
      this.eventListeners.set(event, callbacks);
    }

    callbacks.add(callback);

    return () => {
      const currentCallbacks = this.eventListeners.get(event);
      if (!currentCallbacks) return;

      currentCallbacks.delete(callback);

      if (currentCallbacks.size === 0) {
        this.eventListeners.delete(event);
      }
    };
  }

  /**
   * emit() - emit event to listeners
   */
  private emit(event: string, data: unknown): void {
    const callbacks = this.eventListeners.get(event);
    if (!callbacks || callbacks.size === 0) {
      return;
    }

    for (const callback of callbacks) {
      try {
        callback(data);
      } catch (error) {
        console.error(`[ActrRef] Event listener error:`, error);
      }
    }
  }

  /**
   * Handle subscription data.
   */
  dispose(): void {
    this.peerPaths.clear();
    this.openRpcChannels.clear();
    this.disconnectedRtcPeers.clear();
    for (const [_requestId, pending] of this.pendingRequests) {
      clearTimeout(pending.timeout);
      pending.reject(new Error('ActrRef disposed'));
    }
    this.pendingRequests.clear();

    for (const topic of this.subscriptions.keys()) {
      this.domRuntime.getSWBridge().sendToSW({
        type: 'control',
        payload: {
          action: 'unsubscribe',
          topic,
        },
      });
    }
    this.subscriptions.clear();

    this.eventListeners.clear();
  }
}
