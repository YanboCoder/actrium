import React from 'react';
import type {
  ScrollView as KeelScrollView,
  ScrollEvent,
  ScrollViewProps,
} from 'keel/host/preset';
import type { TabConfig } from './types';

type ScrollOffset = { x: number; y: number };
type ScrollOffsets = NonNullable<TabConfig['scrollOffsets']>;
type ReportOffset = (containerId: string, offset: ScrollOffset) => void;

type ScrollViewComponent = typeof KeelScrollView;

type ScrollRecoveryContextValue = {
  scrollOffsets: ScrollOffsets;
  report?: ReportOffset;
  scrollViewComponent: ScrollViewComponent;
};

export const ScrollRecoveryContext = React.createContext<ScrollRecoveryContextValue | null>(null);

export type TabViewState = {
  tabId: string;
  scrollOffsets: Record<string, ScrollOffset>;
};
type ReportViewState = (state: TabViewState) => void;

export const ScrollRecoveryProvider: React.FC<{
  tabId: string;
  scrollOffsets?: ScrollOffsets;
  scrollViewComponent: ScrollViewComponent;
  reportViewState?: ReportViewState;
  children: React.ReactNode;
}> = ({ tabId, scrollOffsets, scrollViewComponent, reportViewState, children }) => {
  const value = React.useMemo<ScrollRecoveryContextValue>(() => {
    const report = reportViewState
      ? (containerId: string, offset: ScrollOffset) => {
          try {
            reportViewState({
              tabId,
              scrollOffsets: { [containerId]: offset },
            });
          } catch {
            // Recovery reporting is fire-and-forget and must not break guests.
          }
        }
      : undefined;
    return { scrollOffsets: scrollOffsets ?? {}, report, scrollViewComponent };
    // A snapshot is an initial-mount input. Native reports must not feed it
    // back through appProperties and restart the guest scroll position.
  }, [reportViewState, scrollViewComponent, tabId]);

  return <ScrollRecoveryContext.Provider value={value}>{children}</ScrollRecoveryContext.Provider>;
};

type RecoverableScrollViewProps = ScrollViewProps & {
  /** Stable identity used to persist this container across React remounts. */
  recoveryKey?: string;
};

export const RecoverableScrollView = React.forwardRef<
  React.ComponentRef<ScrollViewComponent>,
  RecoverableScrollViewProps
>(({ onScroll, contentOffset, recoveryKey, testID, ...props }, ref) => {
  const recovery = React.useContext(ScrollRecoveryContext);
  const containerId = recoveryKey;
  const [initialOffset] = React.useState<ScrollOffset | undefined>(
    () => containerId ? recovery?.scrollOffsets[containerId] : undefined
  );
  const latestOffset = React.useRef<ScrollOffset>(initialOffset ?? { x: 0, y: 0 });
  const dirty = React.useRef(false);
  const report = recovery?.report;

  const flush = React.useCallback(() => {
    if (!dirty.current || !report || !containerId) return;
    report(containerId, latestOffset.current);
    dirty.current = false;
  }, [containerId, report]);

  React.useEffect(() => {
    if (!report || !containerId) return undefined;
    const timer = setInterval(flush, 2000);
    return () => {
      clearInterval(timer);
      flush();
    };
  }, [containerId, flush, report]);

  const handleScroll = React.useCallback((event: ScrollEvent) => {
    const offset = event.nativeEvent.contentOffset;
    if (Number.isFinite(offset.x) && Number.isFinite(offset.y)) {
      latestOffset.current = { x: offset.x, y: offset.y };
      dirty.current = true;
    }
    onScroll?.(event);
  }, [onScroll]);

  const HostScrollView = recovery?.scrollViewComponent;
  if (!HostScrollView) return null;

  return (
    <HostScrollView
      {...props}
      ref={ref}
      testID={testID}
      contentOffset={initialOffset ?? contentOffset}
      onScroll={handleScroll}
    />
  );
});
