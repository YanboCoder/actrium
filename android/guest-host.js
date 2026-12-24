/**
 * ActriumGuestHost — the RN root component running inside :rendererN processes.
 *
 * The host process verifies the .actr package (four-layer funnel), ships the
 * bytes over Binder, and the renderer extracts guest.bundle.js into
 * RendererGuestModule. This component verifies the signed v1 capability
 * manifest again and exposes the same Host contract used by macOS.
 */
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  AppRegistry,
  BackHandler,
  NativeEventEmitter,
  NativeModules,
  Platform,
  Pressable,
  StyleSheet,
  Text,
  View,
  useColorScheme,
} from 'react-native';
import { Engine } from 'keel';
import Clipboard from '@react-native-clipboard/clipboard';
import { DefaultComponents, EngineView } from 'keel/host/preset';
import { LibraryPage } from './actrium-runtime/src/runtime-host/LibraryPage';
import { ActrDiscoveryPage } from './actrium-runtime/src/system-apps/ActrDiscoveryPage';
import { createHostModules } from './actrium-runtime/src/runtime-host/host-modules';
import { bindV1HostModules, verifyV1RuntimeGuest } from './actrium-runtime/src/runtime-host/v1-guest';
import { createNativeServiceEventSource } from './actrium-runtime/src/runtime-host/service-events';
import { createGuestMenuComponents } from './actrium-runtime/src/runtime-host/guest-menu';
import { NativeServiceStreams } from './actrium-runtime/src/runtime-host/service-streams';
import { GuestTTS } from './actrium-runtime/src/runtime-host/guest-tts';
import { Svg } from './actrium-runtime/src/runtime-host/guest-svg-renderer.rnsvg';
import { Supramark } from './actrium-runtime/src/runtime-host/guest-markdown-renderer.supramark';
import { GuestTextInput } from './actrium-runtime/src/runtime-host/GuestTextInput';
import { GuestFlatList } from './actrium-runtime/src/runtime-host/GuestFlatList';
import { DocumentSelectionSurface } from './actrium-runtime/src/runtime-host/DocumentSelectionSurface';
import { nativePreview } from './actrium-runtime/src/runtime-host/native-preview';
import { AttachmentPreview } from './actrium-runtime/src/runtime-host/AttachmentPreview';
import { textPreview } from './actrium-runtime/src/runtime-host/text-preview';
import { createFilePreviewRequests } from './actrium-runtime/src/runtime-host/image-asset';
import { RecoverableScrollView, ScrollRecoveryProvider } from './actrium-runtime/src/runtime-host/scroll-recovery';

const { RendererGuestModule, KeelSandboxNative } = NativeModules;
// Selection copy is user-initiated Host UI, matching the macOS document menu;
// it does not require the Guest to declare the programmatic clipboard module.
const writeSelectedText = (text) => Clipboard.setString(text);

// Android does not auto-install the sandbox JSI globals (unlike the iOS
// constructor swizzle). Install QuickJS before constructing any Engine.
if (KeelSandboxNative) {
  try {
    const installed = KeelSandboxNative.installEngine('quickjs');
    console.log(`[ActriumGuestHost] QuickJS sandbox JSI install -> ${installed}`);
  } catch (e) {
    console.error('[ActriumGuestHost] sandbox JSI install failed', e);
  }
} else {
  console.error('[ActriumGuestHost] KeelSandboxNative module is missing');
}

const rendererEvents = RendererGuestModule ? new NativeEventEmitter(RendererGuestModule) : null;
const speechSessions = new Map();
const revocationListeners = new Map();
let speechSessionSequence = 0;

rendererEvents?.addListener('guestSpeechEvent', (raw) => {
  const event = parseEventPayload(raw);
  const session = speechSessions.get(event.sessionId);
  if (!session || session.tabId !== event.tabId) return;
  if (event.type === 'interim') session.onInterim?.({ text: event.text ?? '' });
  if (event.type === 'state') session.onState?.({ state: event.state });
});

rendererEvents?.addListener('capabilityRevoked', (raw) => {
  const event = parseEventPayload(raw);
  for (const registration of revocationListeners.get(event.capability) ?? []) {
    // Legacy unscoped events reach every root. Scoped events belong only to
    // the displayed revision; a concurrently mounted candidate must not react.
    if (!eventMatchesRevision(raw, registration.frontRevision)) continue;
    registration.listener();
  }
});

const MAX_PULL_ATTEMPTS = 20;
const PULL_INTERVAL_MS = 300;
// After the host recreated its surface (the file picker returning), the
// embedded child needs a re-configuration or every Guest frame is dropped.
// Ask for it once the Guest UI settles; the renderer also keeps a bounded
// fallback so recovery never waits on a quiet or busy Guest.
const SETTLE_RECONFIGURE_MS = 150;

/** Sends a sandbox capability invocation through the verified tab's renderer
 *  channel. The host resolves the origin from tabId; JS cannot choose it. */
async function invokeHostCapability(tabId, frontRevision, moduleId, exportName, input) {
  if (!RendererGuestModule) throw new Error('RendererGuestModule is unavailable');
  const resultJson = await RendererGuestModule.invokeCapability(
    tabId,
    frontRevision,
    moduleId,
    exportName,
    JSON.stringify(input ?? null),
  );
  return JSON.parse(resultJson);
}

function onCapabilityRevoked(frontRevision, capability, listener) {
  const listeners = revocationListeners.get(capability) ?? new Set();
  const registration = { frontRevision, listener };
  listeners.add(registration);
  revocationListeners.set(capability, listeners);
  return () => {
    listeners.delete(registration);
    if (!listeners.size) revocationListeners.delete(capability);
  };
}

/** Host->renderer broadcasts arrive scoped as { frontRevision, payload }: a
 *  committed candidate and the still-displayed guest can be running at the
 *  same time, and only the revision currently on screen may react. An empty
 *  frontRevision predates any commit and reaches every root. */
function parseEventPayload(raw) {
  const body = raw && typeof raw === 'object' && 'payload' in raw ? raw.payload : raw;
  return typeof body === 'string' ? JSON.parse(body) : body;
}

/** Drops events scoped to another revision; see [parseEventPayload]. */
function eventMatchesRevision(raw, frontRevision) {
  return !raw || typeof raw !== 'object' || !raw.frontRevision ||
    raw.frontRevision === frontRevision;
}

function nativeServiceEmitter(frontRevision) {
  return {
    addListener: (_eventName, listener) => rendererEvents.addListener('realmServiceEvent', (raw) => {
      if (!eventMatchesRevision(raw, frontRevision)) return;
      listener(parseEventPayload(raw));
    }),
  };
}

/** Native adapters shared with the macOS Host implementation. Each operation
 *  crosses the origin-scoped broker; no guest capability is implemented by a
 *  local echo or a synthetic success response. */
function createAndroidHostAdapters(tabId, frontRevision, profile) {
  const invoke = (moduleId, method, input) =>
    invokeHostCapability(tabId, frontRevision, moduleId, method, input);
  const authorizeCapability = (capability) => invoke('host:authorization', 'authorize', { capability });
  const onRevoked = (capability, listener) =>
    onCapabilityRevoked(frontRevision, capability, listener);
  const streamSubscriptions = new Map();
  const serviceBridge = {
    subscribeServiceEvents: async (ownerTabId, events) => {
      const result = await invoke('host:service', 'subscribeEvents', { events });
      return result.subscriptionId;
    },
    unsubscribeServiceEvents: (_ownerTabId, subscriptionId) => {
      const streamId = streamSubscriptions.get(subscriptionId);
      streamSubscriptions.delete(subscriptionId);
      const request = streamId
        ? invoke('host:service-stream', 'unregister', { streamId })
        : invoke('host:service', 'unsubscribeEvents', { subscriptionId });
      void request.catch((error) => {
        console.warn('[ActriumGuestHost] Service unsubscribe failed', error);
      });
    },
    subscribeServiceStream: async (_ownerTabId, streamId) => {
      const result = await invoke('host:service-stream', 'register', { streamId });
      streamSubscriptions.set(result.subscriptionId, streamId);
      return result.subscriptionId;
    },
  };
  const events = JSON.parse(profile.capabilities).hostModules?.service?.events ?? [];
  const serviceEventSource = events.length
    ? createNativeServiceEventSource(serviceBridge, tabId, events, () => nativeServiceEmitter(frontRevision))
    : undefined;
  const serviceStreams = new NativeServiceStreams(
    tabId,
    serviceBridge,
    (listener) => {
      const subscription = nativeServiceEmitter(frontRevision).addListener('realmServiceEvent', listener);
      return () => subscription.remove();
    },
  );
  const tts = new GuestTTS({
    bridge: {
      speak: (sessionId, text, locale, voice) =>
        invoke('host:tts', 'speak', { sessionId, text, locale, voice }),
      stop: (sessionId) => invoke('host:tts', 'stop', { sessionId }),
    },
    authorize: authorizeCapability,
    onRevoked,
    onCleanupError: (error) => console.warn('[ActriumGuestHost] TTS cleanup failed', error),
  });

  return {
    adapters: {
      hasServiceCapability: profile.permissions.includes('service.call'),
      hasServiceOnCapability: profile.permissions.includes('service.on'),
      callActr: (request) => invoke('host:service', 'call', request),
      serviceEventSource,
      serviceStreams,
      sendServiceUpload: (input) => invoke('host:service-stream', 'send', input),
      closeServiceUpload: (input) => invoke('host:service-stream', 'closeUpload', input),
      authorizeCapability,
      onCapabilityRevoked: onRevoked,
      writeClipboardText: async (text) => invoke('host:clipboard', 'writeText', { text }),
      setTabTitle: (title) => {
        void invoke('host:tab', 'setTitle', { title }).catch((error) => {
          console.warn('[ActriumGuestHost] Tab title update failed', error);
        });
      },
      setActiveTopology: (edges) => invoke('host:tab', 'setActiveTopology', { edges }),
      localStorage: (operation, input) => invoke('host:local-storage', operation, input),
      pickFiles: (input) => invoke('host:file-import', 'pick', input),
      readFile: (input) => invoke('host:file-import', 'read', input),
      fileThumbnail: (fileId) => invoke('host:file-import', 'thumbnail', { fileId }),
      saveFile: (input) => invoke('host:file-export', 'save', input),
      openFilePreview: async (fileId, reference, external = false) =>
        invoke('host:file-import', 'openPreview', { fileId, reference, external }),
      video: (fileId, placement) => invoke('host:file-import', 'openPreview', { fileId, reference: true, placement }),
      pdf: (fileId, page) => invoke('host:file-import', 'openPreview', { fileId, reference: true, page: String(page) }),
      releaseCachedFile: async (fileId, reference) =>
        invoke('host:file-import', 'release', reference === undefined ? { fileId } : { fileId, reference }),
      recognizeSpeech: (input, onInterim, onState) => {
        speechSessionSequence += 1;
        const sessionId = `android-speech-${speechSessionSequence}`;
        speechSessions.set(sessionId, { tabId, onInterim, onState });
        return invoke('host:speech', 'recognize', { ...input, sessionId }).finally(() => {
          speechSessions.delete(sessionId);
        });
      },
      stopSpeech: () => invoke('host:speech', 'stop', {}),
      tts,
    },
    cleanup: () => {
      serviceStreams.dispose();
      // This map is shared by every tab in the renderer process.
      for (const [sessionId, session] of speechSessions) {
        if (session.tabId === tabId) speechSessions.delete(sessionId);
      }
      void tts.dispose();
    },
  };
}

// Mirrors the macOS GuestButton in StandaloneGuestApp.tsx: a Pressable that
// renders children when provided (guests nest Svg icons inside Buttons),
// falling back to the title text. The keel preset Button wraps RN Button and
// drops children, so it cannot be used here.
function GuestButton({
  title,
  onPress,
  color = '#2563eb',
  disabled = false,
  style,
  children,
  accessibilityLabel,
  testID,
}) {
  return (
    <Pressable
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
      {children ?? <Text style={{ color: '#ffffff', fontSize: 16, fontWeight: '600' }}>
        {title}
      </Text>}
    </Pressable>
  );
}

function registeredComponents(manifest, tabId) {
  // Android ties popup validity to the committed ReactRootView, not a numeric reload key.
  const menus = createGuestMenuComponents(
    tabId,
    0,
    (menuError) => console.error('[ActriumGuestHost] Guest menu failed', menuError),
    NativeModules.GuestMenu,
  );
  const available = {
    View: DefaultComponents.View,
    Text: DefaultComponents.Text,
    ScrollView: RecoverableScrollView,
    TextInput: GuestTextInput,
    Button: GuestButton,
    FlatList: GuestFlatList,
    Switch: DefaultComponents.Switch,
    Menu: menus?.Menu,
    Select: menus?.Select,
    Svg,
    Supramark,
  };
  const selected = {};
  for (const name of manifest.components) {
    if (name === 'ImageAsset') {
      selected.Image = DefaultComponents.Image;
      selected.ImageAsset = DefaultComponents.Image;
    } else if (available[name]) {
      selected[name] = available[name];
    }
  }
  return selected;
}

// Built-in about: pages render trusted shared RN components directly in the
// host Hermes runtime (outside the Keel QuickJS whitelist). Mutations go back
// to the main process, which re-stages the page with fresh data.
function SystemPageView({ tabId, frontRevision, profile }) {
  const dark = useColorScheme() === 'dark';
  const appType = profile.systemAppType;
  const invoke = useCallback(
    (method, payload) => invokeHostCapability(tabId, frontRevision, 'host:system-page', method, payload),
    [tabId, frontRevision],
  );
  const discoveryBridge = useMemo(
    () => (appType === 'actrDiscovery' ? createDiscoveryBridge(tabId, frontRevision) : null),
    [appType, tabId, frontRevision],
  );

  if (appType === 'actrDiscovery' && discoveryBridge) {
    return <ActrDiscoveryPage tabId={tabId} bridge={discoveryBridge} />;
  }

  if (appType === 'history' || appType === 'bookmarks') {
    return (
      <LibraryPage
        kind={appType}
        items={appType === 'history' ? (profile.historyItems ?? []) : (profile.bookmarks ?? [])}
        page={profile.historyPage}
        actions={{
          open: (id) => {
            void invoke('open', { id }).catch((e) => console.warn('[SystemPageView] open failed', e));
          },
          remove: (id) => {
            void invoke('remove', { id }).catch((e) => console.warn('[SystemPageView] remove failed', e));
          },
          setPage: appType === 'history' ? (index) => {
            void invoke('setPage', { index }).catch((e) => console.warn('[SystemPageView] setPage failed', e));
          } : undefined,
        }}
      />
    );
  }

  const title = appType === 'debug' ? 'Debug' : appType;
  return (
    <View style={[styles.systemPlaceholder, { backgroundColor: dark ? '#202124' : '#f6f8fa' }]}>
      <Text style={[styles.systemPlaceholderTitle, { color: dark ? '#f1f1f4' : '#222329' }]}>{title}</Text>
      <Text style={[styles.systemPlaceholderSubtitle, { color: dark ? '#b6b6bf' : '#585960' }]}>
        System page placeholder
      </Text>
    </View>
  );
}

/** Renderer half of about:actr-discovery. The host owns the verified Realm
 *  Front, the live Service connection and every Verifier call; this bridge
 *  only shapes JSON and keeps progress scoped to this tab's Front revision. */
function createDiscoveryBridge(tabId, frontRevision) {
  // The renderer process has no Activity driving vsync, so a Fabric commit that
  // only re-renders an already-mounted system page can stay off screen. Force
  // the pending frame after each host update, like the Guest settle path.
  let surfaceTimer = null;
  const forceFrame = () => {
    if (surfaceTimer !== null) clearTimeout(surfaceTimer);
    surfaceTimer = setTimeout(() => {
      surfaceTimer = null;
      try {
        RendererGuestModule?.requestSurfaceReconfigure?.(tabId);
      } catch {}
    }, 150);
  };
  const request = async (method, payload) => {
    try {
      const result = await invokeHostCapability(tabId, frontRevision, 'host:system-page', method, payload);
      forceFrame();
      return result;
    } catch (error) {
      forceFrame();
      // Host failures carry a stable Verifier code so the page can tell an
      // expired scope from a transport failure.
      const text = typeof error?.message === 'string' ? error.message : '';
      let parsed = null;
      if (text.startsWith('{')) {
        try {
          parsed = JSON.parse(text);
        } catch {
          parsed = null;
        }
      }
      if (parsed && typeof parsed.message === 'string') {
        throw Object.assign(new Error(parsed.message), { code: parsed.code });
      }
      throw error;
    }
  };
  return {
    listDiscoveryTabs: (discoveryTabId) => request('discoveryTabs', { tabId: discoveryTabId }),
    discover: (discoveryTabId, sourceTabId, sourceBindingId, requestId) =>
      request('discoveryGraph', { tabId: discoveryTabId, sourceTabId, sourceBindingId, requestId }),
    getApplicationAssurance: (scope) => request('discoveryAssurance', scope),
    queryActrAssuranceDetail: (input) => request('discoveryDetail', input),
    subscribeToProgress: (listener) => {
      const subscription = rendererEvents?.addListener('realmDiscoveryProgress', (raw) => {
        if (!eventMatchesRevision(raw, frontRevision)) return;
        listener(parseEventPayload(raw));
        forceFrame();
      });
      return { remove: () => subscription?.remove?.() };
    },
  };
}

function ActriumGuestHost({ tabId, frontRevision }) {
  const [source, setSource] = useState(null);
  const [profile, setProfile] = useState(null);
  const [error, setError] = useState(null);
  const [preview, setPreview] = useState(null);
  const [previewRequests] = useState(createFilePreviewRequests);
  const colorScheme = useColorScheme();
  // Guests resolve "Follow System" from their config (`config.colorScheme`).
  // Capture the launch scheme once for loadBundle; later changes are pushed
  // into the live Engine so the Guest never remounts and loses state.
  const initialGuestPropsRef = useRef(null);
  if (initialGuestPropsRef.current === null) {
    initialGuestPropsRef.current = {
      platformOS: Platform.OS,
      ...(colorScheme ? { colorScheme } : {}),
    };
  }

  const verification = useMemo(() => {
    if (!source || !profile) return null;
    if (typeof profile.capabilities !== 'string' || !Array.isArray(profile.permissions)) {
      return { ok: false, details: ['The package has no valid capability metadata.'] };
    }
    return verifyV1RuntimeGuest(source, profile.capabilities, profile.permissions);
  }, [source, profile]);

  const engineBundle = useMemo(() => {
    if (!source || !profile || !verification?.ok) return null;
    const native = createAndroidHostAdapters(tabId, frontRevision, profile);
    const subscriptions = new Set();
    const hostModules = createHostModules({
      ...native.adapters,
      openFilePreview: async (fileId, reference, name) => {
        await previewRequests.open(
          fileId,
          async () => {
            const openExternal = () => native.adapters.openFilePreview(fileId, true, true);
            if (reference && name) {
              const video = nativePreview(fileId, name, false,
                placement => native.adapters.video(fileId, placement), openExternal);
              if (video) return video;
            }
            if (reference && name && /\.pdf$/i.test(name)) {
              return {
                fileId, name, kind: 'pdf', openExternal,
                page: index => native.adapters.pdf(fileId, index),
                dispose: () => native.adapters.pdf(fileId, 'close').catch(() => {
                  console.warn('[ActriumGuestHost] Could not release the PDF preview.');
                }),
              };
            }
            const uri = await native.adapters.openFilePreview(fileId, reference);
            if (reference && uri === null) return null;
            if (reference && typeof uri === 'object') {
              return {
                fileId, ...textPreview(uri),
                openExternal,
              };
            }
            if (typeof uri !== 'string' || !uri.startsWith('data:image/')) {
              throw new Error('The attachment preview is unavailable.');
            }
            return { fileId, name: name || 'Image', uri };
          },
          value => setPreview(reference && verification.linkage.links.some(([id]) => id === 'host:file-export') ? {
            ...value, exportFile: () => hostModules['host:file-export'].save({ action: 'reference', fileId }),
          } : value),
        );
      },
      releaseCachedFile: async (fileId, reference) => {
        await native.adapters.releaseCachedFile(fileId, reference);
        previewRequests.invalidate(fileId);
        setPreview((current) => current?.fileId === fileId ? null : current);
      },
      trackServiceEventSubscription: (cleanup) => {
        subscriptions.add(cleanup);
        return () => subscriptions.delete(cleanup);
      },
    });
    const engine = new Engine({
      sandbox: 'quickjs',
      debug: __DEV__,
      ...bindV1HostModules(
        verification.linkage,
        hostModules,
        native.adapters.authorizeCapability,
      ),
      requireWhitelist: verification.manifest.imports.filter((id) => !id.startsWith('host:')),
      restrictToRegisteredComponents: true,
      textNodeRenderer: DefaultComponents.Text,
    });
    engine.register(registeredComponents(verification.manifest, tabId));
    let settleTimer = null;
    engine.on('update', () => {
      if (settleTimer !== null) clearTimeout(settleTimer);
      settleTimer = setTimeout(() => {
        settleTimer = null;
        RendererGuestModule?.requestSurfaceReconfigure?.(tabId);
      }, SETTLE_RECONFIGURE_MS);
    });
    return {
      engine,
      cleanup: () => {
        if (settleTimer !== null) clearTimeout(settleTimer);
        previewRequests.invalidate();
        setPreview(null);
        for (const cleanup of subscriptions) cleanup();
        subscriptions.clear();
        native.cleanup();
      },
    };
  }, [source, profile, tabId, frontRevision, verification, previewRequests]);

  useEffect(() => () => engineBundle?.cleanup(), [engineBundle]);

  useEffect(() => {
    if (!engineBundle || !colorScheme) return;
    engineBundle.engine.updateConfig({ colorScheme });
  }, [engineBundle, colorScheme]);

  const reportViewState = useCallback((state) => {
    if (!RendererGuestModule) return;
    void RendererGuestModule.reportViewState(tabId, frontRevision, JSON.stringify(state))
      .catch((reportError) => {
        console.warn('[ActriumGuestHost] View state report failed', reportError);
      });
  }, [tabId, frontRevision]);

  useEffect(() => {
    if (!preview) return undefined;
    const subscription = BackHandler.addEventListener('hardwareBackPress', () => {
      previewRequests.invalidate();
      setPreview(null);
      return true;
    });
    return () => subscription.remove();
  }, [preview, previewRequests]);

  useEffect(() => {
    let mounted = true;
    let attempts = 0;
    const pull = () => {
      if (!mounted || !RendererGuestModule) return;
      // One process hosts multiple tabs and concurrent revisions of the same
      // tab, so the pull is keyed by (tabId, frontRevision) — each root gets
      // its own package and profile and cannot read a newer commit's code.
      Promise.all([
        RendererGuestModule.getGuestCode(tabId, frontRevision),
        RendererGuestModule.getGuestProfile(tabId, frontRevision),
      ])
        .then(([code, profileJson]) => {
          if (!mounted) return;
          setSource(code);
          setProfile(JSON.parse(profileJson));
        })
        .catch((e) => {
          attempts += 1;
          if (attempts >= MAX_PULL_ATTEMPTS) {
            if (mounted) setError(String(e));
          } else {
            setTimeout(pull, PULL_INTERVAL_MS);
          }
        });
    };
    pull();
    return () => {
      mounted = false;
    };
  }, []);

  const verificationError = verification && !verification.ok
    ? `Capability manifest verification failed: ${verification.details.join(' ')}`
    : null;
  const displayError = error ?? verificationError;
  if (displayError) {
    return (
      <View style={styles.center}>
        <Text style={styles.errorText}>{displayError}</Text>
      </View>
    );
  }
  if (profile?.systemAppType) {
    return <SystemPageView tabId={tabId} frontRevision={frontRevision} profile={profile} />;
  }
  if (!source || !profile || !engineBundle) return <View style={styles.blank} />;
  return (
    <ScrollRecoveryProvider
      tabId={tabId}
      scrollOffsets={profile.scrollOffsets}
      scrollViewComponent={DefaultComponents.ScrollView}
      reportViewState={reportViewState}
    >
      <DocumentSelectionSurface tabId={tabId} writeText={writeSelectedText} toolbar>
        <View
          style={styles.blank}
        >
          <EngineView
            engine={engineBundle.engine}
            source={source}
            initialProps={initialGuestPropsRef.current}
            style={styles.blank}
            onLoad={() => console.log('[ActriumGuestHost] guest loaded')}
            onError={(e) => setError(String(e))}
            renderError={(e) => (
              <View style={styles.center}>
                <Text style={styles.errorText}>{String(e)}</Text>
              </View>
            )}
          />
          {preview ? <AttachmentPreview key={preview.fileId} preview={preview} Markdown={Supramark} copy={writeSelectedText} close={() => {
            previewRequests.invalidate(preview.fileId);
            setPreview(current => current === preview ? null : current);
          }} /> : null}
        </View>
      </DocumentSelectionSurface>
    </ScrollRecoveryProvider>
  );
}

const styles = StyleSheet.create({
  blank: { flex: 1, backgroundColor: '#000000' },
  center: {
    flex: 1,
    backgroundColor: '#000000',
    alignItems: 'center',
    justifyContent: 'center',
    padding: 24,
  },
  errorText: { color: '#FF453A', fontSize: 14, textAlign: 'center' },
  systemPlaceholder: { flex: 1, alignItems: 'center', justifyContent: 'center', padding: 24 },
  systemPlaceholderTitle: { fontSize: 22, fontWeight: '700', marginBottom: 8 },
  systemPlaceholderSubtitle: { fontSize: 14 },
});

AppRegistry.registerComponent('ActriumGuestHost', () => ActriumGuestHost);
