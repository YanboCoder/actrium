import React from 'react';
import { DeviceEventEmitter, StyleSheet, Text, View, type LayoutChangeEvent } from 'react-native';
import { LibraryPage, type LibraryPageActions } from '../../packages/actrium/src/runtime-host/LibraryPage';
import type { BookmarkData, HistoryItemData, HistoryPageData } from '../../packages/actrium/src/runtime-host/types';

type LibrarySnapshot = { revision: number; query: string } & (
  | { kind: 'history'; items: HistoryItemData[]; page: HistoryPageData }
  | { kind: 'bookmarks'; items: BookmarkData[] }
);

export type LibraryTabConfig = { snapshot: LibrarySnapshot; canRemove: boolean };

type LibraryTabProps = {
  view: string;
  library: LibraryTabConfig;
  request: (message: string) => Promise<string>;
};

export function LibraryTab({ view, library, request }: LibraryTabProps) {
  const [snapshot, setSnapshot] = React.useState(library.snapshot);
  const [error, setError] = React.useState<string>();
  const reportedFirstFrame = React.useRef(false);
  const applySnapshot = React.useCallback((value: LibrarySnapshot) => {
    setSnapshot(current => value.revision > current.revision ? value : current);
  }, []);

  React.useLayoutEffect(() => {
    const listener = DeviceEventEmitter.addListener('actriumWindowsEvent', (raw: string) => {
      const event = JSON.parse(raw);
      if (event.view === view && event.kind === 'librarySnapshot') applySnapshot(event.value);
    });
    return () => listener.remove();
  }, [applySnapshot, view]);

  const invoke = async (method: string, payload: object) => {
    try {
      const response = JSON.parse(await request(JSON.stringify({ view, method, payload })));
      if (response) applySnapshot(response);
      setError(undefined);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : 'Could not complete the library action.');
    }
  };

  const onLayout = ({ nativeEvent: { layout } }: LayoutChangeEvent) => {
    if (reportedFirstFrame.current || layout.width <= 0 || layout.height <= 0) return;
    reportedFirstFrame.current = true;
    void invoke('loaded', {});
  };

  const search = {
    query: snapshot.query,
    submit: (query: string) => { void invoke('library.search', { query }); },
  };
  const actions: LibraryPageActions = {
    open: id => { void invoke('library.open', { id }); },
    remove: library.canRemove ? id => { void invoke('library.remove', { id }); } : undefined,
    setPage: index => { void invoke('library.page', { index }); },
  };
  return (
    <View style={styles.container} onLayout={onLayout}>
      {error && <Text accessibilityRole="alert" style={styles.error}>{error}</Text>}
      {snapshot.kind === 'history'
        ? <LibraryPage kind="history" items={snapshot.items} page={snapshot.page} actions={actions} search={search} />
        : <LibraryPage kind="bookmarks" items={snapshot.items} actions={actions} search={search} />}
    </View>
  );
}

const styles = StyleSheet.create({
  container: { flex: 1 },
  error: { padding: 8, backgroundColor: '#fce8e8', color: '#841c1c' },
});
