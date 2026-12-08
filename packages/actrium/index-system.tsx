/**
 * System Apps Entry Point
 *
 * This bundle contains system apps hosted by the macOS XPC view service.
 * Used by XPC Service (RCTViewService) for rendering system tabs.
 *
 * Output: system.jsbundle
 */

// Custom bridgeless RCTHost instances do not preload React Native's JS core.
// Initialize globals and timers before React or any application module runs.
import 'react-native/Libraries/Core/InitializeCore';

// Ensure console.assert exists as early as possible
try {
  const c: any = (globalThis as any).console || ((globalThis as any).console = {} as any);
  if (typeof c.assert !== 'function') {
    c.assert = function (expression: any, ...args: any[]) {
      if (!expression) {
        try {
          if (typeof c.error === 'function') {
            c.error('Assertion failed:', ...args);
          }
        } catch {}
      }
    };
  }
} catch {}

import React, { useState, useEffect, useCallback } from 'react';
import { AppRegistry, LogBox, View, Text, NativeModules, Platform, StyleSheet, DeviceEventEmitter, LayoutChangeEvent } from 'react-native';
import { StandaloneGuestApp } from './src/runtime-host/StandaloneGuestApp';
import { ActrErrorPage } from './src/runtime-host/ActrErrorPage';
import { LibraryPage } from './src/runtime-host/LibraryPage';
import type { BookmarkData, HistoryGroupData, HistoryItemData, HistoryPageData, SystemAppType } from './src/runtime-host/types';

// System apps share one Renderer runtime and are already present in this
// bundle. Resolve them synchronously on first use: React.lazy's Promise state
// can leak across independent surfaces, while top-level imports eagerly execute
// optional native integrations that an unrelated system page does not use.

const NativeLogger = NativeModules.NativeLogger;
const nlog = (msg: string) => { try { NativeLogger?.log?.(msg); } catch {} };
const nerror = (msg: string) => { try { NativeLogger?.error?.(msg); } catch {} };

// One heartbeat loop per iOS JS runtime. NativeModules is absent or optional
// on other platforms, where this deliberately remains a no-op.
const runtimeWatchdog = NativeModules.RuntimeWatchdog as { heartbeat?: () => void } | undefined;
if (Platform.OS === 'ios' && typeof runtimeWatchdog?.heartbeat === 'function') {
  setInterval(() => {
    try { runtimeWatchdog.heartbeat?.(); } catch {}
  }, 1000);
}

nlog('📱 [System Apps] Bundle loaded');

// Disable LogBox on macOS to avoid CGColor crashes
if (Platform.OS === 'macos') {
  LogBox.ignoreAllLogs(true);
}

// Loading fallback
const LoadingFallback = () => <View style={styles.loading} />;

// Error boundary
class ErrorBoundary extends React.Component<
  { children: React.ReactNode; fallback?: React.ReactNode },
  { error: Error | null; componentStack: string | null }
> {
  state: { error: Error | null; componentStack: string | null } = { error: null, componentStack: null };

  static getDerivedStateFromError(error: Error) {
    return { error, componentStack: null };
  }

  componentDidCatch(error: Error, info: any) {
    const componentStack = typeof info?.componentStack === 'string' ? info.componentStack : null;
    this.setState({ error, componentStack });
    const stack = (error as any)?.stack ?? '';
    const msg = `💥 [ErrorBoundary] ${error.message}\n${stack}\n${componentStack ?? ''}`;
    nerror(msg);
    try { console.error(msg); } catch {}
  }

  render() {
    if (!this.state.error) return this.props.children;
    if (this.props.fallback) return this.props.fallback;
    return (
      <View style={styles.errorContainer}>
        <Text style={styles.errorTitle}>Render Error</Text>
        <Text style={styles.errorMessage}>{this.state.error.message}</Text>
        {this.state.error.stack ? (
          <Text style={styles.errorStack}>{this.state.error.stack}</Text>
        ) : null}
        {this.state.componentStack ? (
          <Text style={styles.componentStack}>{this.state.componentStack}</Text>
        ) : null}
      </View>
    );
  }
}

interface SystemAppProps {
  singleTabMode?: boolean;
  tab?: {
    id: string;
    appId?: string;
    serviceCallUrl?: string;
    legacyActrBridge?: boolean;
    title: string;
    systemAppType?: SystemAppType;
    actrOpenError?: string;
    unifiedScript?: string;  // ACTR app script
    leftPanelScript?: string;
    rightPanelScript?: string;
    guestScript?: string;
    capabilityManifestJSON?: string;
    capabilitySnapshotJSON?: string;
    permissions?: string[];
    backgroundColor: string;
    bookmarks?: BookmarkData[];
    recentHistory?: HistoryItemData[];
    historyItems?: HistoryItemData[];
    historyPage?: HistoryPageData;
    historyGroups?: HistoryGroupData[];
    reloadKey?: number;
  };
  containerWidth?: number;
  containerHeight?: number;
  isOverviewMode?: boolean;
  isLeftPanelVisible?: boolean;
  isRightPanelVisible?: boolean;
}

const SystemPlaceholder: React.FC<{ appType: string }> = ({ appType }) => (
  <View style={styles.loading}>
    <Text style={styles.loadingTitle}>{appType}</Text>
    <Text style={styles.loadingSubtitle}>System page placeholder</Text>
  </View>
);

const SystemAppContent: React.FC<{ tab: NonNullable<SystemAppProps['tab']> }> = ({ tab }) => {
  const appType: string | undefined = tab.systemAppType;
  switch (appType) {
    case 'actrDiscovery': {
      const { ActrDiscoveryPage } = require('./src/system-apps/ActrDiscoveryPage') as typeof import('./src/system-apps/ActrDiscoveryPage');
      return <ActrDiscoveryPage key={tab.id} tabId={tab.id} />;
    }
    case 'loading':
      return (
        <View style={styles.loading}>
          <Text style={styles.loadingTitle}>Renderer Ready</Text>
          <Text style={styles.loadingSubtitle}>Waiting for tab config...</Text>
        </View>
      );
    case 'history':
      return <LibraryPage kind="history" tabId={tab.id} items={tab.historyItems ?? []} page={tab.historyPage} />;
    case 'bookmarks':
      return <LibraryPage kind="bookmarks" tabId={tab.id} items={tab.bookmarks ?? []} />;
    case 'bookmarkTags':
    case 'settings':
    case 'globalSearch':
      return <SystemPlaceholder appType={appType} />;
    default:
      return (
        <View style={styles.loading}>
          <Text style={styles.loadingTitle}>Unsupported system app</Text>
          <Text style={styles.loadingSubtitle}>{appType}</Text>
        </View>
      );
  }
};

const SystemAppRouter: React.FC<SystemAppProps> = (initialProps) => {
  // 🔑 Use onLayout for live container size — most reliable on macOS
  // (appProperties, DeviceEventEmitter, useWindowDimensions all unreliable on macOS XPC)
  const [layoutSize, setLayoutSize] = useState<{ width: number; height: number } | null>(null);

  const handleLayout = useCallback((event: LayoutChangeEvent) => {
    const { width, height } = event.nativeEvent.layout;
    if (width > 0 && height > 0) {
      setLayoutSize(prev => {
        if (prev && Math.abs(prev.width - width) < 1 && Math.abs(prev.height - height) < 1) {
          return prev; // avoid re-render for sub-pixel changes
        }
        nlog(`[SystemAppRouter] onLayout: ${Math.round(width)}x${Math.round(height)}`);
        return { width, height };
      });
    }
  }, []);

  // 🔑 Dynamic props via DeviceEventEmitter (for non-size props like isOverviewMode)
  const [dynamicProps, setDynamicProps] = useState<Partial<SystemAppProps>>({});

  useEffect(() => {
    const ownTabId = initialProps?.tab?.id;
    const subscription = DeviceEventEmitter.addListener('onPropsUpdate', (newProps: any) => {
      // The event is broadcast to every root in a shared renderer; only the
      // owning tab's router may apply it.
      if (ownTabId && newProps?.tabId && newProps.tabId !== ownTabId) {
        return;
      }
      setDynamicProps(prev => {
        const next = {
          isOverviewMode: newProps?.isOverviewMode ?? prev.isOverviewMode,
          isLeftPanelVisible: newProps?.isLeftPanelVisible ?? prev.isLeftPanelVisible,
          isRightPanelVisible: newProps?.isRightPanelVisible ?? prev.isRightPanelVisible,
        };
        if (
          prev.isOverviewMode === next.isOverviewMode &&
          prev.isLeftPanelVisible === next.isLeftPanelVisible &&
          prev.isRightPanelVisible === next.isRightPanelVisible
        ) {
          return prev; // avoid a re-render when nothing this router uses changed
        }
        nlog(`[SystemAppRouter] onPropsUpdate: isOverviewMode=${next.isOverviewMode}, leftPanel=${next.isLeftPanelVisible}, rightPanel=${next.isRightPanelVisible}`);
        return { ...prev, ...next };
      });
    });
    return () => subscription.remove();
  }, []);

  // Prefer the first real layout, but fall back to the initial props when
  // they already carry a valid size. Waiting for onLayout splits the first
  // frame into an empty surface followed by a later content commit.
  const initialWidth = initialProps?.containerWidth ?? 0;
  const initialHeight = initialProps?.containerHeight ?? 0;
  const hasInitialSize = initialWidth > 0 && initialHeight > 0;
  if (!layoutSize && !hasInitialSize) {
    return <View style={styles.container} onLayout={handleLayout} />;
  }

  const containerWidth = layoutSize?.width ?? initialWidth;
  const containerHeight = layoutSize?.height ?? initialHeight;

  // Merge initial props with dynamic updates (except size which comes from onLayout)
  const props = { ...initialProps, ...dynamicProps };
  const tab = props?.tab;
  const { isOverviewMode, isLeftPanelVisible, isRightPanelVisible } = props;

  const hasActrScript = !!(tab?.unifiedScript || tab?.leftPanelScript || tab?.rightPanelScript || tab?.guestScript);
  nlog(`[SystemAppRouter] render: systemAppType=${tab?.systemAppType}, hasActrScript=${hasActrScript}, tabId=${tab?.id?.substring(0, 8)}, isOverviewMode=${isOverviewMode}, size=${containerWidth}x${containerHeight}`);

  if (tab?.actrOpenError !== undefined) {
    return (
      <View style={styles.container} onLayout={handleLayout}>
        <ActrErrorPage code={tab.actrOpenError} />
      </View>
    );
  }

  // 🔑 ACTR app: has script but no systemAppType
  if (!tab?.systemAppType && hasActrScript && tab) {
    nlog(`[SystemAppRouter] Rendering RuntimeApp for tab=${tab.id?.substring(0, 8)}`);
    return (
      <View style={styles.container} onLayout={handleLayout}>
        <ErrorBoundary key={tab.reloadKey} fallback={<ActrErrorPage code="GUEST_ROOT_CRASHED" />}>
          <React.Suspense fallback={<LoadingFallback />}>
            <StandaloneGuestApp
              key={tab.id}
              tab={tab}
              isOverviewMode={isOverviewMode}
              containerWidth={containerWidth}
              containerHeight={containerHeight}
            />
          </React.Suspense>
        </ErrorBoundary>
      </View>
    );
  }

  // No systemAppType and no script - waiting for config
  if (!tab?.systemAppType) {
    return (
      <View style={styles.loading} onLayout={handleLayout}>
        <Text style={styles.loadingText}>Waiting for tab config...</Text>
      </View>
    );
  }

  return (
    <View style={styles.container} onLayout={handleLayout}>
      <ErrorBoundary>
        <SystemAppContent tab={tab} />
      </ErrorBoundary>
    </View>
  );
};

const styles = StyleSheet.create({
  container: {
    flex: 1,
  },
  loading: {
    flex: 1,
    backgroundColor: '#1f1f1f',
    justifyContent: 'center',
    alignItems: 'center',
  },
  loadingText: {
    color: '#666',
    fontSize: 14,
  },
  loadingTitle: {
    color: '#fff',
    fontSize: 20,
    fontWeight: 'bold',
  },
  loadingSubtitle: {
    color: '#93c5fd',
    fontSize: 12,
    marginTop: 8,
  },
  errorContainer: {
    flex: 1,
    backgroundColor: '#2b0b0b',
    padding: 16,
  },
  errorTitle: {
    color: '#fff',
    fontSize: 18,
    fontWeight: '700',
    marginBottom: 8,
  },
  errorMessage: {
    color: '#fff',
    fontSize: 13,
  },
  errorStack: {
    color: '#cbd5e1',
    fontSize: 10,
    marginTop: 10,
  },
  componentStack: {
    color: '#ddd',
    fontSize: 10,
    marginTop: 12,
  },
});

// Global error handler
try {
  const ErrorUtils = (globalThis as any).ErrorUtils;
  const originalErrorHandler = ErrorUtils?.getGlobalHandler?.();
  ErrorUtils?.setGlobalHandler?.((error: any, isFatal: boolean) => {
    try {
      const msg = String(error?.message ?? error ?? 'unknown error');
      const stack = typeof error?.stack === 'string' ? error.stack : '';
      const line = `🔴 [GLOBAL ERROR] ${isFatal ? 'FATAL' : ''}: ${msg}\n${stack}`;
      nerror(line);
      try { console.error(line); } catch {}
    } catch {}
    try {
      originalErrorHandler?.(error, isFatal);
    } catch {}
  });
} catch {}

// Register the app
AppRegistry.registerComponent('RuntimeApp', () => SystemAppRouter);
nlog('✅ [System Apps] RuntimeApp registered');
