import React from 'react';
import {
  ActivityIndicator as NativeActivityIndicator,
  Image as NativeImage,
  NativeEventEmitter,
  NativeModules,
  Pressable as NativePressable,
  Text as NativeText,
  type ViewStyle,
  View as NativeView,
} from 'react-native';
import { EventHandler } from 'askit/host-events';
import { Engine, type ComponentMap } from 'keel/host';
import {
  FlatList,
  ScrollView,
  Switch,
  Text,
  View,
} from 'keel/host/preset';

import { GuestTextInput } from './GuestTextInput';
import { ActrErrorPage } from './ActrErrorPage';
import { hasDeclaredCapability } from './capabilities';
import {
  capabilitiesFromSnapshotJSON,
  CapabilityAuthorizer,
  evaluateCapabilityAccess,
} from './capability-authorization';
import {
  contract, type FileExportSaveInput, type FileExportSaveOutput, type FileImportPickInput, type FileImportPickOutput,
} from './contract';
import { createHostModules, type ActrCall } from './host-modules';
import { createGuestMenuComponents, guestMenuNames } from './guest-menu';
import { GuestTTS, type GuestTTSBridge } from './guest-tts';
import { isAllowedImageSource, pickGuestImageProps } from './image-asset';
import { bindNativeLocalStorage } from './local-storage';
import { Supramark } from './guest-markdown-renderer';
import { Svg } from './guest-svg-renderer';
import { DocumentSelectionSurface } from './DocumentSelectionSurface';
import { CachedImagePreview } from './CachedImagePreview';
import { verifyRuntimeCapabilityManifestJSON } from './runtime-capability-verify';
import { callHttpService, callNativeService, closeNativeServiceUpload, sendNativeServiceUpload } from './service-call';
import { NativeServiceStreams } from './service-streams';
import {
  createHttpServiceEventSource,
  createNativeServiceEventSource,
  serviceEventsFromManifest,
  type CapabilityManifestV1,
  type ServiceEventSource,
} from './service-events';
import { bindV1HostModules, verifyV1RuntimeGuest } from './v1-guest';
import type { TabConfig } from './types';
import { isGuestSpeechAvailable, useGuestSpeech } from './use-guest-speech';

type GuestButtonProps = {
  title: string;
  onPress?: () => void;
  color?: string;
  disabled?: boolean;
  style?: ViewStyle;
  children?: React.ReactNode;
  accessibilityLabel?: string;
  testID?: string;
};

const GuestButton: React.FC<GuestButtonProps> = ({
  title,
  onPress,
  color = '#2563eb',
  disabled = false,
  style,
  children,
  accessibilityLabel,
  testID,
}) => (
  <NativePressable
    accessibilityRole='button'
    accessibilityLabel={accessibilityLabel ?? title}
    testID={testID}
    disabled={disabled}
    onPress={() => onPress?.()}
    style={({ pressed }) => [{
      alignItems: 'center',
      backgroundColor: disabled ? '#31527f' : color,
      borderRadius: 10,
      padding: 14,
    }, style, pressed && { opacity: 0.8 }]}
  >
    {children ?? <NativeText style={{ color: '#ffffff', fontSize: 16, fontWeight: '600' }}>
      {title}
    </NativeText>}
  </NativePressable>
);

const GuestImage: React.FC<React.ComponentProps<typeof NativeImage>> = (
  props
) => {
  if (!isAllowedImageSource(props.source)) {
    return null;
  }
  return (
    <NativeImage
      {...(pickGuestImageProps(props as Record<string, unknown>) as React.ComponentProps<typeof NativeImage>)}
    />
  );
};

const hostComponents: ComponentMap = {
  Button: GuestButton as unknown as React.ComponentType<
    Record<string, unknown>
  >,
  FlatList: FlatList as unknown as React.ComponentType<Record<string, unknown>>,
  // v1 exposes images as `ImageAsset`; the guest SDK still emits `Image`.
  Image: GuestImage as unknown as React.ComponentType<Record<string, unknown>>,
  ImageAsset: GuestImage as unknown as React.ComponentType<
    Record<string, unknown>
  >,
  ...(Supramark && { Supramark }),
  ...(Svg && { Svg: Svg as unknown as ComponentMap[string] }),
  ScrollView: ScrollView as React.ComponentType<Record<string, unknown>>,
  Switch: Switch as unknown as React.ComponentType<Record<string, unknown>>,
  Text: Text as React.ComponentType<Record<string, unknown>>,
  TextInput: GuestTextInput as React.ComponentType<Record<string, unknown>>,
  View: View as React.ComponentType<Record<string, unknown>>,
};

type Props = {
  tab: TabConfig;
  isOverviewMode?: boolean;
  containerWidth?: number;
  containerHeight?: number;
};

const logToNative = (message: string) => {
  console.log(message);
  try {
    NativeModules.NativeLogger?.log?.(message);
  } catch {
    // Logging must never affect guest execution.
  }
};

/**
 * RN's Clipboard JS wrapper is deprecated; call the native module directly.
 * RCTClipboard is part of react-native-macos and exports `setString`.
 */
const setClipboardText = (text: string): void => {
  const clipboard = NativeModules.Clipboard as
    | { setString?: (value: string) => void }
    | undefined;
  if (!clipboard?.setString) {
    throw new Error('The host clipboard module is not available.');
  }
  clipboard.setString(text);
};

const writeClipboardText = async (text: string): Promise<void> => setClipboardText(text);

type TabTitleBridge = {
  setTitle?: (title: string, tabId: string, reloadKey: number) => void;
};

/** Runtime tab title update, analogous to `document.title`. */
const setTabTitle = (tabId: string, reloadKey: number, title: string): void => {
  const bridge = NativeModules.TabTitle as TabTitleBridge | undefined;
  if (!bridge?.setTitle) {
    throw new Error('The host tab title bridge is not available.');
  }
  bridge.setTitle(title, tabId, reloadKey);
};

type CapabilityPermissionBridge = {
  requestGrant?: (tabId: string, capability: string) => void;
};

type NativePick = (
  tabId: string, reloadKey: number, source: NonNullable<FileImportPickInput['source']>,
  accept: string[], multiple: boolean
) => Promise<FileImportPickOutput>;
type CachedFileResult = { read: { filename: string; base64: string }; preview: string; release: void };
type FileImportBridge = {
  pick?: NativePick;
  pickCached?: NativePick;
  cachedAttachment?<Action extends keyof CachedFileResult>(
    tabId: string, reloadKey: number, action: Action, fileId: string
  ): Promise<CachedFileResult[Action]>;
};
type FileExportBridge = {
  save?(tabId: string, reloadKey: number, name: string, base64: string): Promise<FileExportSaveOutput>;
};

const requestNativeCapabilityGrant = (
  tabId: string,
  capability: string
): void => {
  const bridge = NativeModules.CapabilityPermission as
    | CapabilityPermissionBridge
    | undefined;
  if (!bridge?.requestGrant) {
    throw new Error('The native capability permission bridge is not available.');
  }
  bridge.requestGrant(tabId, capability);
};

export const StandaloneGuestApp: React.FC<Props> = ({
  tab,
  isOverviewMode,
  containerWidth,
  containerHeight,
}) => {
  const [content, setContent] = React.useState<React.ReactElement | null>(null);
  const [error, setError] = React.useState<{ code: string; detail?: string } | null>(null);
  const [preview, setPreview] = React.useState<{ fileId: string; uri: string } | null>(null);
  const guestScript = tab.unifiedScript || tab.guestScript;
  const hasServiceCapability = hasDeclaredCapability(
    tab.permissions ?? [],
    'service.call'
  );
  const hasServiceOnCapability = hasDeclaredCapability(
    tab.permissions ?? [],
    'service.on'
  );
  const permissionsKey = [...(tab.permissions ?? [])].sort().join(',');
  const capabilitySnapshot = React.useMemo(
    () =>
      tab.capabilitySnapshotJSON
        ? capabilitiesFromSnapshotJSON(tab.capabilitySnapshotJSON)
        : null,
    [tab.capabilitySnapshotJSON]
  );
  const capabilitySnapshotAvailable = capabilitySnapshot !== null;
  const { active: speechActive, request: recognizeSpeech, stop: stopSpeech, cancel: cancelSpeech } = useGuestSpeech(
    isOverviewMode === false && capabilitySnapshot !== null &&
      evaluateCapabilityAccess('host:speech.recognize', capabilitySnapshot).allowed
  );
  const authorizerRef = React.useRef<CapabilityAuthorizer | null>(null);
  if (!authorizerRef.current && capabilitySnapshot) {
    authorizerRef.current = new CapabilityAuthorizer(
      capabilitySnapshot,
      (capability) => requestNativeCapabilityGrant(tab.id, capability)
    );
  }

  React.useEffect(() => {
    if (capabilitySnapshot) {
      authorizerRef.current?.update(capabilitySnapshot);
    }
  }, [capabilitySnapshot]);

  React.useEffect(
    () => () => {
      authorizerRef.current?.dispose();
    },
    [tab.id]
  );

  React.useEffect(() => {
    // A reload must start from a clean state, otherwise a previous load
    // failure keeps rendering even after the new bundle loads successfully.
    setError(null);
    setContent(null);
    setPreview(null);

    const fail = (code: string, diagnostic: unknown, detail?: string) => {
      logToNative(`[StandaloneGuestApp] ${code}: ${String(diagnostic)}`);
      setError({ code, detail });
    };
    const failMissingFeature = (detail: string) => fail('ACTR_HOST_FEATURE_MISSING', detail, detail);
    if (!guestScript) {
      fail('PACKAGE_INVALID', 'The application does not contain a Keel guest bundle.');
      return;
    }
    const capabilityManifestJSON = tab.capabilityManifestJSON;
    if (!capabilityManifestJSON) {
      fail('PACKAGE_INVALID', 'The package does not contain a capability manifest.');
      return;
    }
    // Only the Host-designated Echo demo may use the earlier Guest bundle format.
    const legacyEchoTab = tab.legacyActrBridge === true;
    const v1 = legacyEchoTab
      ? undefined
      : verifyV1RuntimeGuest(guestScript, capabilityManifestJSON, tab.permissions ?? []);
    const verification = v1 ?? verifyRuntimeCapabilityManifestJSON(
      capabilityManifestJSON,
      tab.permissions ?? []
    );
    if (!verification.ok) {
      fail(verification.code ?? 'capability_mismatch', verification.details.join(' '), verification.userDetail);
      return;
    }
    if (v1?.ok && v1.manifest.components.includes('Supramark') && !Supramark) {
      failMissingFeature('Supramark rendering is unavailable.');
      return;
    }
    if (v1?.ok && v1.manifest.components.includes('Svg') && !Svg) {
      failMissingFeature('SVG rendering is unavailable.');
      return;
    }
    const menus = createGuestMenuComponents(tab.id, tab.reloadKey ?? 0, (error) => {
      logToNative(`[StandaloneGuestApp] Guest menu failed: ${String(error)}`);
    });
    if (v1?.ok && !menus && guestMenuNames.some((name) => v1.manifest.components.includes(name))) {
      failMissingFeature('Native menus are unavailable.');
      return;
    }
    const authorizer = authorizerRef.current;
    if (!authorizer) {
      fail('GUEST_START_FAILED', 'The Native capability authorization snapshot is unavailable.');
      return;
    }

    let disposed = false;
    const callLegacyActr: ActrCall = (request) => {
      const gatewayUrl =
        globalThis.__ACTRIUM_ACTR_GATEWAY_URL__ ??
        'http://127.0.0.1:8391/v1/call';
      logToNative(`[StandaloneGuestApp] legacy actr call ${request.route}`);
      return callHttpService(gatewayUrl, request);
    };
    const callServiceActr: ActrCall = (request) => {
      // The global echo gateway is legacy-bridge only. New service calls must
      // target the tab's attached Service actr.
      if (!tab.serviceCallUrl) {
        return callNativeService(NativeModules.RealmService, tab.id, request, tab.reloadKey ?? 0);
      }
      logToNative(`[StandaloneGuestApp] service call ${request.route}`);
      return callHttpService(tab.serviceCallUrl, request);
    };
    const localStorage = bindNativeLocalStorage(
      NativeModules.GuestLocalStorage, tab.id, tab.localStorageDocumentId
    );
    if (v1?.ok && v1.linkage.links.some(([id]) => id === 'host:local-storage') && !localStorage) {
      failMissingFeature('Local storage is unavailable.');
      return;
    }

    let serviceEventSource: ServiceEventSource | undefined;
    if (hasServiceOnCapability && capabilityManifestJSON) {
      try {
        const manifest = JSON.parse(capabilityManifestJSON) as CapabilityManifestV1;
        const events = serviceEventsFromManifest(manifest);
        if (events.length > 0) {
          serviceEventSource = tab.serviceEventsUrl
            ? createHttpServiceEventSource(tab.serviceEventsUrl, events)
            : createNativeServiceEventSource(
                NativeModules.RealmService,
                tab.id,
                events
              );
        }
      } catch {
        // Verification above has already surfaced the malformed manifest; keep
        // the source undefined so the engine can still load non-event guests.
      }
    }

    // Track complete Host cleanups, including revocation listeners, so engine
    // reload/tab close works even if the Guest forgets to unsubscribe.
    const eventSubscriptions = new Set<() => void>();
    const trackServiceEventSubscription = (cleanup: () => void): (() => void) => {
      if (disposed) {
        cleanup();
        return () => {};
      }
      eventSubscriptions.add(cleanup);
      return () => {
        eventSubscriptions.delete(cleanup);
      };
    };

    const fileImport = NativeModules.GuestFileImport as FileImportBridge | undefined;
    const fileExport = NativeModules.GuestFileExport as FileExportBridge | undefined;
    const nativeSave = fileExport?.save?.bind(fileExport, tab.id, tab.reloadKey ?? 0);
    const nativePick = fileImport?.pick?.bind(fileImport, tab.id, tab.reloadKey ?? 0);
    const nativePickCached = fileImport?.pickCached?.bind(fileImport, tab.id, tab.reloadKey ?? 0);
    if (v1?.ok && v1.linkage.links.some(([id]) => id === 'host:file-import') && !nativePick) {
      failMissingFeature('File import is unavailable.');
      return;
    }
    const speechAvailable = isGuestSpeechAvailable();
    if (v1?.ok && v1.linkage.links.some(([id]) => id === 'host:speech') && !speechAvailable) {
      failMissingFeature('Speech recognition is unavailable.');
      return;
    }
    const ttsBridge = NativeModules.GuestTTS as GuestTTSBridge | undefined;
    const ttsLinked = v1?.ok && v1.linkage.links.some(([id]) => id === 'host:tts');
    const reportTTSCleanupError = () => {
      logToNative('[StandaloneGuestApp] Could not stop text-to-speech playback.');
    };
    const tts = ttsLinked && typeof ttsBridge?.speak === 'function' && typeof ttsBridge.stop === 'function'
      ? new GuestTTS({
          bridge: ttsBridge,
          authorize: (capability) => authorizer.authorize(capability),
          onRevoked: (capability, listener) => authorizer.onRevoked(capability, listener),
          onCleanupError: reportTTSCleanupError,
        })
      : undefined;
    if (ttsLinked && !tts) {
      failMissingFeature('Text-to-speech is unavailable.');
      return;
    }
    const streamBridge = !tab.serviceCallUrl && !legacyEchoTab ? NativeModules.RealmService : undefined;
    const serviceStreams = streamBridge?.subscribeServiceStream && streamBridge?.unsubscribeServiceEvents
      ? new NativeServiceStreams(tab.id, streamBridge, (handler) => {
          const listener = new NativeEventEmitter(streamBridge).addListener('realmServiceEvent', handler);
          return () => listener.remove();
        })
      : undefined;
    let stopEngine: (() => void) | undefined;
    const dispose = () => {
      if (disposed) return;
      disposed = true;
      try {
        cancelSpeech();
        void tts?.dispose().catch(reportTTSCleanupError);
        for (const cleanup of [...eventSubscriptions]) cleanup();
        eventSubscriptions.clear();
        serviceStreams?.dispose();
      } finally {
        stopEngine?.();
      }
    };
    const start = async () => {
      if (disposed) return;
    const hostModules = createHostModules({
      hasServiceCapability,
      hasServiceOnCapability,
      callActr: callServiceActr,
      serviceEventSource,
      serviceStreams,
      sendServiceUpload: (input) => sendNativeServiceUpload(streamBridge, tab.id, tab.reloadKey ?? 0, input),
      closeServiceUpload: (input) => closeNativeServiceUpload(streamBridge, tab.id, tab.reloadKey ?? 0, input),
      authorizeCapability: (capability) => authorizer.authorize(capability),
      onCapabilityRevoked: (capability, listener) =>
        authorizer.onRevoked(capability, listener),
      trackServiceEventSubscription,
      writeClipboardText,
      setTabTitle: (title) => setTabTitle(tab.id, tab.reloadKey ?? 0, title),
      localStorage,
      saveFile: nativeSave && ((input: FileExportSaveInput) => {
        if (disposed) throw new Error('The file export session has ended.');
        return nativeSave(input.name, input.base64);
      }),
      pickFiles: nativePick && ((input) => {
        const pick = input.cache ? nativePickCached : nativePick;
        if (!pick) throw new Error('Cached file selection is unavailable.');
        return pick(input.source ?? 'files', input.accept ?? [], input.multiple ?? false);
      }),
      openFilePreview: async (fileId) => {
        if (disposed || !fileImport?.cachedAttachment) throw new Error('The attachment preview is unavailable.');
        const uri = await fileImport.cachedAttachment(tab.id, tab.reloadKey ?? 0, 'preview', fileId);
        if (typeof uri !== 'string' || !uri.startsWith('file:///')) throw new Error('Invalid native attachment preview.');
        if (!disposed) setPreview({ fileId, uri });
      },
      releaseCachedFile: async (fileId) => {
        if (disposed || !fileImport?.cachedAttachment) throw new Error('The attachment cache is unavailable.');
        await fileImport.cachedAttachment(tab.id, tab.reloadKey ?? 0, 'release', fileId);
        if (!disposed) setPreview((current) => current?.fileId === fileId ? null : current);
      },
      recognizeSpeech: speechAvailable ? (input, onInterim, onState) => {
        if (disposed) throw new Error('The speech recognition session has ended.');
        return recognizeSpeech(input, onInterim, onState);
      } : undefined,
      stopSpeech: speechAvailable ? async () => {
        if (!disposed) await stopSpeech();
      } : undefined,
      tts,
    });
    // Expose exactly the verified method and component set to this Guest Engine.
    const linked = v1?.ok ? v1 : undefined;
    const engine = linked
      ? new Engine({
          debug: false,
          reportRootRenderErrors: true,
          ...bindV1HostModules(linked.linkage, hostModules, (capability) =>
            authorizer.authorize(capability)
          ),
          requireWhitelist: linked.manifest.imports.filter((id) => !id.startsWith('host:')),
          restrictToRegisteredComponents: true,
          // Implicit text needs a renderer even when Text is absent from the manifest.
          textNodeRenderer: Text,
        })
      : new Engine({ debug: false, reportRootRenderErrors: true, contract, hostModules });
    engine.register(
      linked
        ? Object.fromEntries(
            Object.entries({ ...hostComponents, ...menus }).filter(([name]) =>
              linked.manifest.components.includes(name === 'Image' ? 'ImageAsset' : name)
            )
          )
        : hostComponents
    );
    engine.createReceiver();

    const update = () => {
      if (disposed) return;
      const next = engine.getReceiver()?.render();
      setContent(next as React.ReactElement | null);
    };
    const unsubscribeUpdate = engine.on('update', update);
    const unsubscribeRootError = engine.on('rootRenderError', (cause) => {
      if (disposed) return;
      fail('GUEST_ROOT_CRASHED', cause);
      dispose();
    });
    // The legacy bridge is confined to the host-designated demo package. The
    // designation comes from launch configuration, never from package data.
    // Every other package must use the per-tab host:service path.
    const unsubscribeEvents = legacyEchoTab
      ? EventHandler.setup(engine, {
      tabId: tab.id,
      onLog: (direction, event) => {
        logToNative(`[StandaloneGuestApp] ${direction}: ${event}`);
      },
      handlers: {
        ACTR_CALL: {
          responseEvent: 'ACTR_CALL_RESULT',
          handle: async (payload: {
            requestId?: string;
            routeKey?: unknown;
            payloadBase64?: unknown;
            timeoutMs?: unknown;
          }) => {
            const requestId = payload?.requestId;
            if (!hasServiceCapability) {
              return {
                requestId,
                success: false,
                error:
                  'The application does not declare the service capability.',
              };
            }
            if (
              typeof payload?.routeKey !== 'string' ||
              typeof payload?.payloadBase64 !== 'string'
            ) {
              return {
                requestId,
                success: false,
                error: 'ACTR_CALL requires routeKey and payloadBase64 strings.',
              };
            }

            logToNative(`[StandaloneGuestApp] ACTR_CALL ${payload.routeKey}`);
            const response = await callLegacyActr({
              requestId: requestId ?? `actr-${Date.now()}`,
              route: payload.routeKey,
              payloadBase64: payload.payloadBase64,
              timeoutMs:
                typeof payload.timeoutMs === 'number'
                  ? payload.timeoutMs
                  : 30_000,
            });
            logToNative(
              `[StandaloneGuestApp] ACTR_CALL completed: ${response.success ? 'success' : 'failure'}`,
            );
            return {
              requestId,
              success: response.success,
              payloadBase64: response.payloadBase64,
              error: response.message,
            };
          },
        },
      },
    })
      : () => {};

      stopEngine = () => {
        unsubscribeEvents();
        unsubscribeUpdate();
        unsubscribeRootError();
        engine.destroy();
      };
      await engine.loadBundle(guestScript, { containerHeight, containerWidth });
      update();
      setTimeout(update, 0);
    };
    void start().catch((cause) => {
      if (disposed) return;
      fail('GUEST_START_FAILED', cause);
      dispose();
    });

    return dispose;
  }, [
    // Do not recreate the engine on window resize. The first layout size is
    // enough for the guest bundle, and RN handles later size changes.
    // reloadKey still forces a clean reload when the package changes.
    guestScript,
    hasServiceCapability,
    hasServiceOnCapability,
    tab.id,
    tab.legacyActrBridge,
    tab.serviceCallUrl,
    tab.serviceEventsUrl,
    tab.reloadKey,
    tab.capabilityManifestJSON,
    tab.localStorageDocumentId,
    permissionsKey,
    capabilitySnapshotAvailable,
    recognizeSpeech,
    stopSpeech,
    cancelSpeech,
  ]);

  if (error) {
    return <ActrErrorPage code={error.code} detail={error.detail} />;
  }

  const body = (
    <>
      {speechActive && (
        <NativeView style={{ flexDirection: 'row', alignItems: 'center', gap: 12, padding: 8 }}>
          <NativeText accessibilityLiveRegion='polite'>Speech recognition in progress</NativeText>
          <GuestButton title='Cancel' onPress={cancelSpeech} />
        </NativeView>
      )}
      {content ?? (
        <NativeView
          style={{
            flex: 1,
            alignItems: 'center',
            justifyContent: 'center',
            backgroundColor: '#101827',
          }}
        >
          <NativeActivityIndicator color='#60a5fa' />
        </NativeView>
      )}
      {preview ? <CachedImagePreview key={preview.uri} uri={preview.uri} close={() => setPreview(null)} /> : null}
    </>
  );
  return Supramark ? (
    <DocumentSelectionSurface key={tab.id} tabId={tab.id} writeText={setClipboardText}>
      {body}
    </DocumentSelectionSurface>
  ) : <NativeView collapsable={false} style={{ flex: 1 }}>{body}</NativeView>;
};
