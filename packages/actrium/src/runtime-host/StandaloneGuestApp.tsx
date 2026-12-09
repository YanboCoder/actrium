import React from 'react';
import {
  ActivityIndicator as NativeActivityIndicator,
  Image as NativeImage,
  NativeEventEmitter,
  NativeModules,
  Platform,
  Text as NativeText,
  type ViewStyle,
  View as NativeView,
} from 'react-native';
import { EventHandler } from 'askit/host-events';
import { Engine, type ComponentMap } from 'keel/host';
import {
  FlatList,
  ScrollView as NativeScrollView,
  Switch,
  Text,
  View,
} from 'keel/host/preset';

import { GuestTextInput } from './GuestTextInput';
import { ActrErrorPage } from './ActrErrorPage';
import { describeActrError } from './actr-error';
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
import { GuestPressable } from './GuestPressable';
import { GuestTTS, type GuestTTSBridge } from './guest-tts';
import { guestImage } from './GuestFileImage';
import {
  createFilePreviewRequests,
  fileImageSource,
  isAllowedImageSource,
  pickGuestImageProps,
  selectedFileImageURI,
} from './image-asset';
import { bindNativeLocalStorage } from './local-storage';
import {
  RecoverableScrollView,
  ScrollRecoveryProvider,
  type TabViewState,
} from './scroll-recovery';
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
  <GuestPressable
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
  </GuestPressable>
);

type GuestImageProps = React.ComponentProps<typeof NativeImage>;
type ResolveImageAsset = (path: string) => Promise<string>;

const GuestImage: React.FC<GuestImageProps & { resolveAsset?: ResolveImageAsset }> = ({ resolveAsset, ...props }) => {
  const [asset, setAsset] = React.useState<{ path: string; uri?: string }>();
  const source = props.source;
  const allowed = isAllowedImageSource(source);
  const path = !allowed && source && typeof source === 'object' && 'uri' in source &&
    Object.keys(source).length === 1 && typeof source.uri === 'string' ? source.uri : undefined;
  React.useEffect(() => {
    if (!resolveAsset || !path) return;
    let current = true;
    void resolveAsset(path).then(
      (uri) => { if (current) setAsset({ path, uri }); },
      () => { if (current) setAsset({ path }); },
    );
    return () => { current = false; };
  }, [resolveAsset, path]);
  if (!allowed && (!path || asset?.path !== path)) return null;
  if (!allowed && !asset?.uri) return <NativeText>Could not open the package image.</NativeText>;
  return (
    <NativeImage
      {...(pickGuestImageProps(props as Record<string, unknown>) as React.ComponentProps<typeof NativeImage>)}
      source={allowed ? source : { uri: asset?.uri }}
    />
  );
};

const GuestFlatList = React.forwardRef<unknown, Record<string, unknown>>((props, ref) =>
  React.createElement(FlatList as unknown as React.ComponentType<Record<string, unknown>>, {
    ...props, ref, nativeEndFollowing: Platform.OS === 'macos',
  }));

const hostComponents: ComponentMap = {
  Button: GuestButton as unknown as React.ComponentType<
    Record<string, unknown>
  >,
  FlatList: GuestFlatList,
  ...(Supramark && { Supramark }),
  ...(Svg && { Svg: Svg as unknown as ComponentMap[string] }),
  ScrollView: RecoverableScrollView as React.ComponentType<Record<string, unknown>>,
  Switch: Switch as unknown as React.ComponentType<Record<string, unknown>>,
  Text: Text as React.ComponentType<Record<string, unknown>>,
  TextInput: GuestTextInput as React.ComponentType<Record<string, unknown>>,
  View: View as React.ComponentType<Record<string, unknown>>,
};

type Props = {
  onLoadState?: (error?: string, code?: string) => void;
  nativeModules?: typeof NativeModules;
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
  setTitle?: (title: string, tabId: string, reloadKey: number) => void | Promise<void>;
};

type TabViewStateBridge = {
  reportViewState?: (state: TabViewState) => void;
};

const reportTabViewState = (state: TabViewState): void => {
  const bridge = NativeModules.TabModule as TabViewStateBridge | undefined;
  bridge?.reportViewState?.(state);
};

/** Runtime tab title update, analogous to `document.title`. */
const setTabTitle = (tabId: string, reloadKey: number, title: string,
  bridge: TabTitleBridge | undefined = NativeModules.TabTitle): void | Promise<void> => {
  if (!bridge?.setTitle) {
    throw new Error('The host tab title bridge is not available.');
  }
  return bridge.setTitle(title, tabId, reloadKey);
};

type CapabilityPermissionBridge = {
  requestGrant?: (tabId: string, capability: string) => void | Promise<void>;
};

type NativePick = (
  tabId: string, reloadKey: number, source: NonNullable<FileImportPickInput['source']>,
  accept: string[], multiple: boolean
) => Promise<FileImportPickOutput>;
type CachedFileResult = { read: { filename: string; base64: string }; preview: string; release: void };
type FileImportBridge = {
  pick?: NativePick;
  pickCached?: NativePick;
  pickReferenced?: NativePick;
  accessFile?(
    tabId: string, reloadKey: number, operation: 'read' | 'release' | 'image' | 'thumbnail',
    fileId: string, offset: number
  ): Promise<string | null>;
  cachedAttachment?<Action extends keyof CachedFileResult>(
    tabId: string, reloadKey: number, action: Action, fileId: string
  ): Promise<CachedFileResult[Action]>;
};
type FileExportBridge = {
  save?(tabId: string, reloadKey: number, name: string, base64: string): Promise<FileExportSaveOutput>;
};

const requestNativeCapabilityGrant = (
  tabId: string,
  capability: string,
  bridge: CapabilityPermissionBridge | undefined
): void | Promise<void> => {
  if (!bridge?.requestGrant) {
    throw new Error('The native capability permission bridge is not available.');
  }
  return bridge.requestGrant(tabId, capability);
};

export const StandaloneGuestApp: React.FC<Props> = ({
  tab,
  isOverviewMode,
  containerWidth,
  containerHeight,
  onLoadState,
  nativeModules,
}) => {
  const [content, setContent] = React.useState<React.ReactElement | null>(null);
  const [error, setError] = React.useState<{ code: string; detail?: string } | null>(null);
  const [preview, setPreview] = React.useState<{ fileId: string; uri: string } | null>(null);
  const [previewRequests] = React.useState(createFilePreviewRequests);
  const [voiceNotice, setVoiceNotice] = React.useState<{ message: string } | null>(null);
  React.useEffect(() => {
    if (!voiceNotice) return;
    const timer = setTimeout(() => setVoiceNotice(null), 4000);
    return () => clearTimeout(timer);
  }, [voiceNotice]);

  const didRender = content !== null;
  React.useEffect(() => {
    if (error) {
      const copy = describeActrError(error.code, error.detail);
      onLoadState?.(copy.detail ?? copy.message, copy.code);
    } else if (didRender) {
      onLoadState?.();
    }
  }, [didRender, error, onLoadState]);
  const guestScript = tab.unifiedScript || tab.guestScript;
  const declarations = [...(tab.permissions ?? []), ...(tab.optionalPermissions ?? [])];
  const hasServiceCapability = hasDeclaredCapability(
    declarations,
    'service.call'
  );
  const hasServiceOnCapability = hasDeclaredCapability(
    declarations,
    'service.on'
  );
  const permissionsKey = JSON.stringify([tab.permissions, tab.optionalPermissions]);
  const serviceBridge = nativeModules?.RealmService ?? NativeModules.RealmService;
  const storageBridge = nativeModules?.GuestLocalStorage ?? NativeModules.GuestLocalStorage;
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
      (capability) => requestNativeCapabilityGrant(tab.id, capability,
        nativeModules?.CapabilityPermission ?? NativeModules.CapabilityPermission)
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
    previewRequests.invalidate();
    setPreview(null);
    setVoiceNotice(null);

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
      : verifyV1RuntimeGuest(guestScript, capabilityManifestJSON, declarations);
    const verification = v1 ?? verifyRuntimeCapabilityManifestJSON(
      capabilityManifestJSON,
      declarations
    );
    if (!verification.ok) {
      fail(verification.code ?? 'capability_mismatch', verification.details.join(' '), verification.userDetail);
      return;
    }
    const requiresModule = (moduleId: string) => tab.optionalPermissions !== undefined
      ? hasDeclaredCapability(tab.permissions ?? [], moduleId)
      : v1?.ok && v1.linkage.links.some(([id]) => id === moduleId);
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
    }, nativeModules?.GuestMenu);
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
        return callNativeService(serviceBridge, tab.id, request, tab.reloadKey ?? 0);
      }
      logToNative(`[StandaloneGuestApp] service call ${request.route}`);
      return callHttpService(tab.serviceCallUrl, request);
    };
    const localStorage = bindNativeLocalStorage(
      storageBridge, tab.id, tab.localStorageDocumentId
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
                serviceBridge,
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

    const fileImport = (nativeModules?.GuestFileImport ?? NativeModules.GuestFileImport) as FileImportBridge | undefined;
    const fileExport = (nativeModules?.GuestFileExport ?? NativeModules.GuestFileExport) as FileExportBridge | undefined;
    const nativeSave = fileExport?.save?.bind(fileExport, tab.id, tab.reloadKey ?? 0);
    const nativePick = fileImport?.pick?.bind(fileImport, tab.id, tab.reloadKey ?? 0);
    const nativePickCached = fileImport?.pickCached?.bind(fileImport, tab.id, tab.reloadKey ?? 0);
    const nativePickReferenced = fileImport?.pickReferenced?.bind(fileImport, tab.id, tab.reloadKey ?? 0);
    const accessReferencedFile = fileImport?.accessFile?.bind(fileImport, tab.id, tab.reloadKey ?? 0);
    if (requiresModule('host:file-import') && !nativePick) {
      failMissingFeature('File import is unavailable.');
      return;
    }
    if (requiresModule('host:file-export') && !nativeSave) {
      failMissingFeature('File export is unavailable.');
      return;
    }
    const speechAvailable = isGuestSpeechAvailable();
    const ttsBridge = (nativeModules?.GuestTTS ?? NativeModules.GuestTTS) as GuestTTSBridge | undefined;
    const ttsLinked = v1?.ok && v1.linkage.links.some(([id]) => id === 'host:tts');
    const reportTTSCleanupError = () => {
      logToNative('[StandaloneGuestApp] Could not stop text-to-speech playback.');
    };
    const ttsAvailable = typeof ttsBridge?.speak === 'function' && typeof ttsBridge.stop === 'function';
    const tts = ttsLinked && ttsAvailable
      ? new GuestTTS({
          bridge: ttsBridge,
          authorize: (capability) => authorizer.authorize(capability),
          onRevoked: (capability, listener) => authorizer.onRevoked(capability, listener),
          onCleanupError: reportTTSCleanupError,
        })
      : undefined;
    const streamBridge = !tab.serviceCallUrl && !legacyEchoTab ? serviceBridge : undefined;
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
      previewRequests.invalidate();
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
    const resolveFileImage = async (fileId: string, variant: 'image' | 'thumbnail') => {
      if (disposed || !accessReferencedFile) throw new Error('The selected image is unavailable.');
      return (await accessReferencedFile(variant, fileId, 0)) ?? null;
    };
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
      writeClipboardText: nativeModules?.Clipboard?.setString ?? writeClipboardText,
      setTabTitle: (title) => setTabTitle(tab.id, tab.reloadKey ?? 0, title, nativeModules?.TabTitle),
      localStorage,
      saveFile: nativeSave && ((input: FileExportSaveInput) => {
        if (disposed) throw new Error('The file export session has ended.');
        return nativeSave(input.name, input.base64);
      }),
      pickFiles: nativePick && ((input) => {
        const pick = input.reference ? nativePickReferenced : input.cache ? nativePickCached : nativePick;
        if (disposed || !pick) throw new Error('The requested file selection is unavailable.');
        return pick(input.source ?? 'files', input.accept ?? [], input.multiple ?? false);
      }),
      readFile: async ({ fileId, offset }) => {
        if (disposed || !accessReferencedFile) throw new Error('The selected file reader is unavailable.');
        const data = await accessReferencedFile('read', fileId, offset);
        if (typeof data !== 'string') throw new Error('The selected file did not return a read chunk.');
        return data;
      },
      fileThumbnail: (fileId) => resolveFileImage(fileId, 'thumbnail'),
      openFilePreview: async (fileId, reference) => {
        if (disposed) throw new Error('The attachment preview is unavailable.');
        await previewRequests.open(fileId, async () => {
          if (reference) {
            const base64 = await resolveFileImage(fileId, 'image');
            if (!base64) throw new Error('The selected file cannot be displayed as an image.');
            return selectedFileImageURI(base64);
          }
          if (!fileImport?.cachedAttachment) throw new Error('The attachment preview is unavailable.');
          const uri = await fileImport.cachedAttachment(tab.id, tab.reloadKey ?? 0, 'preview', fileId);
          if (typeof uri !== 'string' || !uri.startsWith('file:///')) throw new Error('Invalid native attachment preview.');
          return uri;
        }, (uri) => setPreview({ fileId, uri }));
      },
      releaseCachedFile: async (fileId, reference) => {
        if (reference) {
          if (disposed || !accessReferencedFile) throw new Error('The selected file session has ended.');
          await accessReferencedFile('release', fileId, 0);
        } else {
          if (disposed || !fileImport?.cachedAttachment) throw new Error('The attachment cache is unavailable.');
          await fileImport.cachedAttachment(tab.id, tab.reloadKey ?? 0, 'release', fileId);
        }
        if (disposed) return;
        previewRequests.invalidate(fileId);
        setPreview((current) => current?.fileId === fileId ? null : current);
      },
      recognizeSpeech: speechAvailable ? (input, onInterim, onState) => {
        if (disposed) throw new Error('The speech recognition session has ended.');
        return recognizeSpeech(input, onInterim, onState);
      } : undefined,
      stopSpeech: speechAvailable ? async () => {
        if (!disposed) await stopSpeech();
      } : undefined,
      tts,
      onVoiceUnavailable: (message) => {
        if (!disposed) setVoiceNotice({ message });
      },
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
    const resolveAsset = nativeModules?.GuestImage?.resolve as ResolveImageAsset | undefined;
    const FileImage = guestImage(resolveFileImage);
    const image = resolveAsset
      ? (props: GuestImageProps) => fileImageSource(props.source)
        ? <FileImage {...props} />
        : <GuestImage {...props} resolveAsset={resolveAsset} />
      : FileImage;
    const components = {
      ...hostComponents,
      // The SDK's Image alias and v1 ImageAsset share the same verified asset source.
      Image: image as unknown as ComponentMap[string],
      ImageAsset: image as unknown as ComponentMap[string],
    };
    engine.register(
      linked
        ? Object.fromEntries(
            Object.entries({ ...components, ...menus }).filter(([name]) =>
              linked.manifest.components.includes(name === 'Image' ? 'ImageAsset' : name)
            )
          )
        : components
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
    previewRequests,
    recognizeSpeech,
    stopSpeech,
    cancelSpeech,
    nativeModules,
    onLoadState,
  ]);

  if (error) {
    return <ActrErrorPage code={error.code} detail={error.detail} />;
  }

  const body = (
    <ScrollRecoveryProvider
      tabId={tab.id}
      scrollOffsets={tab.scrollOffsets}
      scrollViewComponent={NativeScrollView}
      reportViewState={reportTabViewState}
    >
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
        {preview ? <CachedImagePreview key={preview.uri} uri={preview.uri} close={() => {
          previewRequests.invalidate();
          setPreview(null);
        }} /> : null}
        {voiceNotice && (
          <NativeView pointerEvents="none" style={{
            position: 'absolute', bottom: 24, left: 16, right: 16, alignItems: 'center',
          }}>
            <NativeText accessibilityLiveRegion="polite" style={{
              color: '#fff', backgroundColor: '#25272c', borderRadius: 6,
              paddingHorizontal: 12, paddingVertical: 8, fontSize: 13,
            }}>
              {voiceNotice.message}
            </NativeText>
          </NativeView>
        )}
      </>
    </ScrollRecoveryProvider>
  );
  return Supramark && !nativeModules?.Clipboard ? (
    <DocumentSelectionSurface key={tab.id} tabId={tab.id} writeText={setClipboardText}>
      {body}
    </DocumentSelectionSurface>
  ) : <NativeView collapsable={false} style={{ flex: 1 }}>{body}</NativeView>;
};
