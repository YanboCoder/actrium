import { afterAll, expect, mock, test } from 'bun:test';
import React from 'react';
import { Text } from 'react-native';
import { act, create } from 'react-test-renderer';
import type { ScrollRequest } from '../../../shared/style-types';

const nativeComponents = { ...await import('react-native') };
const nativeListTag = 'FlatList' as unknown as typeof nativeComponents.FlatList;
let mountedIndexes: number[] = [];
mock.module('react-native', () => ({
  ...nativeComponents,
  FlatList: React.forwardRef<unknown, React.ComponentProps<typeof nativeComponents.FlatList>>((props, ref) => {
    const { CellRendererComponent: Cell, data, renderItem } = props;
    const children = Cell && data && mountedIndexes.map((index) => (
      <Cell key={index} cellKey={String(index)} item={data[index]} index={index} style={undefined}>
        {renderItem?.({ item: data[index], index, separators: { highlight() {}, unhighlight() {}, updateProps() {} } })}
      </Cell>
    ));
    return React.createElement('FlatList', { ...props, ref }, children);
  }),
}));
const { FlatList } = await import('./flat-list');

afterAll(() => {
  mock.module('react-native', () => nativeComponents);
});

function animationFrames() {
  const { requestAnimationFrame, cancelAnimationFrame } = globalThis;
  const callbacks = new Map<number, FrameRequestCallback>();
  let nextId = 0;
  globalThis.requestAnimationFrame = (callback) => {
    callbacks.set(++nextId, callback);
    return nextId;
  };
  globalThis.cancelAnimationFrame = (id) => { callbacks.delete(id); };
  return {
    flush() {
      const pending = [...callbacks.values()];
      callbacks.clear();
      for (const callback of pending) callback(0);
    },
    restore() {
      Object.assign(globalThis, { requestAnimationFrame, cancelAnimationFrame });
    },
  };
}

test('renders Guest children by row ID and requests only mounted native cells', async () => {
  const requested: string[][] = [];
  let list: ReturnType<typeof create> | undefined;
  let cell: ReturnType<typeof create> | undefined;
  const tree = (renderedRowIds: string[], children: React.ReactNode) => (
    <FlatList rowIds={['older', 'middle', 'latest']} renderedRowIds={renderedRowIds}
      onRenderRows={(ids) => requested.push(ids)}>
      {children}
    </FlatList>
  );
  try {
    await act(async () => { list = create(tree(['latest'], <Text>Latest</Text>)); });
    const native = () => list!.root.findByType(nativeListTag);
    const renderRow = (id: string, index: number) => native().props.renderItem({ item: id, index });
    expect(native().props.data).toEqual(['older', 'middle', 'latest']);
    await act(async () => { cell = create(renderRow('middle', 1)); });
    expect(requested).toEqual([['middle']]);
    expect(cell!.root.findAllByType(Text)).toHaveLength(0);

    await act(async () => {
      list!.update(tree(['latest', 'middle'], [<Text key="latest">Latest</Text>, <Text key="middle">Middle</Text>]));
    });
    await act(async () => { cell!.update(renderRow('middle', 1)); });
    expect(cell!.root.findByType(Text).props.children).toBe('Middle');

    await act(async () => { cell!.update(renderRow('older', 0)); });
    expect(requested.at(-1)).toEqual(['older']);
    expect(cell!.root.findAllByType(Text)).toHaveLength(0);
  } finally {
    await act(async () => { cell?.unmount(); list?.unmount(); });
  }
});

test('does not associate a child with the wrong row while a Guest snapshot is incomplete', async () => {
  let list: ReturnType<typeof create> | undefined;
  let cell: ReturnType<typeof create> | undefined;
  const tree = (renderedRowIds: string[]) => (
    <FlatList rowIds={['older', 'latest']} renderedRowIds={renderedRowIds} onRenderRows={() => {}}>
      <Text>Latest</Text>
    </FlatList>
  );
  try {
    await act(async () => { list = create(tree(['older', 'latest'])); });
    const renderRow = (item: string, index: number) =>
      list!.root.findByType(nativeListTag).props.renderItem({ item, index });
    await act(async () => { cell = create(renderRow('older', 0)); });
    expect(cell!.root.findAllByType(Text)).toHaveLength(0);
    await act(async () => { list!.update(tree(['latest'])); });
    await act(async () => { cell!.update(renderRow('latest', 1)); });
    expect(cell!.root.findByType(Text).props.children).toBe('Latest');
  } finally {
    await act(async () => { cell?.unmount(); list?.unmount(); });
  }
});

test('opens a long list at its measured end and follows subsequent layout only while enabled', async () => {
  const frames = animationFrames();
  const rowIds = Array.from({ length: 80 }, (_, index) => String(index));
  const offsets: number[] = [];
  const initialized: number[] = [];
  let list: ReturnType<typeof create> | undefined;
  const native = () => list!.root.findByType(nativeListTag);
  const tree = (ready: boolean, following = true) => (
    <FlatList rowIds={rowIds} renderedRowIds={ready ? ['79'] : []} onRenderRows={() => {}}
      initialScrollPosition="end" initialNumToRender={12} scrollToEndOnLayout={following}
      onInitialScrollComplete={({ y }) => initialized.push(y)}>
      {ready && <Text>Latest</Text>}
    </FlatList>
  );
  try {
    await act(async () => { list = create(tree(false), { createNodeMock: () => ({
      scrollToOffset: ({ offset }: { offset: number }) => offsets.push(offset),
    }) }); });
    expect(native().props.initialScrollIndex).toBe(68);
    await act(async () => {
      native().props.onLayout({ nativeEvent: { layout: { width: 600, height: 300 } } });
      native().props.onContentSizeChange(600, 1000);
      frames.flush();
    });
    expect(native().props.pointerEvents).toBe('none');
    expect(offsets).toEqual([]);
    await act(async () => { list!.update(tree(true)); });
    await act(async () => {
      native().props.onContentSizeChange(600, 1100);
      frames.flush();
    });
    expect(native().props.pointerEvents).toBeUndefined();
    expect(initialized).toEqual([800]);
    await act(async () => {
      native().props.onContentSizeChange(600, 1250);
      frames.flush();
    });
    await act(async () => { list!.update(tree(true, false)); });
    await act(async () => {
      native().props.onContentSizeChange(600, 1300);
      frames.flush();
    });
    expect(offsets).toEqual([800, 950]);
  } finally {
    await act(async () => { list?.unmount(); });
    frames.restore();
  }
});

test('user scrolling up wins over a queued layout scroll before Guest props catch up', async () => {
  const frames = animationFrames();
  const offsets: number[] = [];
  let list: ReturnType<typeof create> | undefined;
  const native = () => list!.root.findByType(nativeListTag);
  const scroll = (y: number, height: number) => native().props.onScroll({ nativeEvent: {
    contentOffset: { x: 0, y }, contentSize: { width: 600, height },
    layoutMeasurement: { width: 600, height: 300 },
  } });
  try {
    await act(async () => {
      list = create(<FlatList rowIds={['latest']} renderedRowIds={['latest']} onRenderRows={() => {}}
        scrollToEndOnLayout><Text>Latest</Text></FlatList>, {
        createNodeMock: () => ({ scrollToOffset: ({ offset }: { offset: number }) => offsets.push(offset) }),
      });
    });
    await act(async () => {
      native().props.onLayout({ nativeEvent: { layout: { width: 600, height: 300 } } });
      native().props.onContentSizeChange(600, 1000);
      frames.flush();
      scroll(700, 1000);
    });
    await act(async () => {
      native().props.onContentSizeChange(600, 1100);
      scroll(620, 1100);
      frames.flush();
    });
    expect(offsets).toEqual([700]);
    await act(async () => {
      scroll(775, 1100);
      native().props.onContentSizeChange(600, 1200);
      frames.flush();
    });
    expect(offsets).toEqual([700, 900]);
  } finally {
    await act(async () => { list?.unmount(); });
    frames.restore();
  }
});

test('an explicit end request reopens the tail when the reader is far from an unmounted last row', async () => {
  const frames = animationFrames();
  const rowIds = Array.from({ length: 80 }, (_, index) => String(index));
  const offsets: number[] = [];
  const observed: number[] = [];
  let list: ReturnType<typeof create> | undefined;
  const native = () => list!.root.findByType(nativeListTag);
  const tree = (scrollRequest?: ScrollRequest) => (
    <FlatList rowIds={rowIds} renderedRowIds={['79']} onRenderRows={() => {}}
      scrollRequest={scrollRequest} onScroll={({ nativeEvent }) => observed.push(nativeEvent.contentOffset.y)}>
      <Text>Latest</Text>
    </FlatList>
  );
  const layout = (height: number) => {
    native().props.onLayout({ nativeEvent: { layout: { width: 600, height: 300 } } });
    native().props.onContentSizeChange(600, height);
    frames.flush();
  };
  const scroll = (y: number) => native().props.onScroll({ nativeEvent: {
    contentOffset: { x: 0, y }, contentSize: { width: 600, height: 1600 },
    layoutMeasurement: { width: 600, height: 300 },
  } });
  try {
    await act(async () => {
      list = create(tree(), {
        createNodeMock: () => ({ scrollToOffset: ({ offset }: { offset: number }) => offsets.push(offset) }),
      });
    });
    await act(async () => { layout(1600); scroll(100); });
    await act(async () => { list!.update(tree({ id: 1, target: 'end' })); });
    expect(native().props.initialScrollIndex).toBe(68);
    expect(native().props.pointerEvents).toBe('none');
    await act(async () => { scroll(1000); layout(1900); });
    expect(observed).toEqual([100]);
    expect(offsets).toEqual([1600]);
    expect(native().props.pointerEvents).toBeUndefined();
  } finally {
    await act(async () => { list?.unmount(); });
    frames.restore();
  }
});

test('follows growing tail cells before the list content size callback arrives', async () => {
  const frames = animationFrames();
  const nativeEnds: number[] = [];
  let nativeEnd = 700;
  let list: ReturnType<typeof create> | undefined;
  const native = () => list!.root.findByType(nativeListTag);
  const tree = (following: boolean) => (
    <FlatList rowIds={['older', 'latest']} renderedRowIds={['older', 'latest']}
      onRenderRows={() => {}} scrollToEndOnLayout={following}>
      <Text>Older</Text><Text>Latest</Text>
    </FlatList>
  );
  try {
    mountedIndexes = [1];
    await act(async () => {
      list = create(tree(true), { createNodeMock: () => ({
        getScrollResponder: () => ({ scrollToEnd: () => nativeEnds.push(nativeEnd) }),
        scrollToOffset: () => {},
      }) });
    });
    const tail = () => list!.root.findAll((view) => view.props.collapsable === false && view.props.onLayout)[0]!;
    await act(async () => {
      native().props.onLayout({ nativeEvent: { layout: { width: 600, height: 300 } } });
      native().props.onContentSizeChange(600, 1000);
      frames.flush();
      nativeEnd = 780;
      tail().props.onLayout({ nativeEvent: { layout: { x: 0, y: 720, width: 600, height: 360 } } });
      frames.flush();
      nativeEnd = 860;
      tail().props.onLayout({ nativeEvent: { layout: { x: 0, y: 720, width: 600, height: 440 } } });
      frames.flush();
    });
    await act(async () => { list!.update(tree(false)); });
    await act(async () => {
      nativeEnd = 940;
      tail().props.onLayout({ nativeEvent: { layout: { x: 0, y: 720, width: 600, height: 520 } } });
      frames.flush();
    });
    expect(nativeEnds).toEqual([700, 780, 860]);
  } finally {
    await act(async () => { list?.unmount(); });
    mountedIndexes = [];
    frames.restore();
  }
});

test('passes follow state to the native view without queuing repeated JS scrolls', async () => {
  const frames = animationFrames();
  const offsets: number[] = [];
  let list: ReturnType<typeof create> | undefined;
  const native = () => list!.root.findByType(nativeListTag);
  const tree = (following: boolean) => (
    <FlatList rowIds={['latest']} renderedRowIds={['latest']} onRenderRows={() => {}}
      nativeEndFollowing scrollToEndOnLayout={following}><Text>Latest</Text></FlatList>
  );
  try {
    await act(async () => {
      list = create(tree(true), { createNodeMock: () => ({
        scrollToOffset: ({ offset }: { offset: number }) => offsets.push(offset),
      }) });
    });
    expect(native().props.actriumScrollToEndOnLayout).toBe(true);
    await act(async () => {
      native().props.onLayout({ nativeEvent: { layout: { width: 600, height: 300 } } });
      native().props.onContentSizeChange(600, 1100);
      frames.flush();
    });
    expect(offsets).toEqual([]);
    await act(async () => { list!.update(tree(false)); });
    expect(native().props.actriumScrollToEndOnLayout).toBe(false);
  } finally {
    await act(async () => { list?.unmount(); });
    frames.restore();
  }
});

test('an explicit end request targets the vertical axis even when content is wider than the viewport', async () => {
  const frames = animationFrames();
  const offsets: number[] = [];
  const nativeScrollToEnd = mock(() => {});
  let list: ReturnType<typeof create> | undefined;
  const tree = (scrollRequest?: ScrollRequest) => (
    <FlatList rowIds={['latest']} renderedRowIds={['latest']} onRenderRows={() => {}}
      nativeEndFollowing scrollRequest={scrollRequest}><Text>Latest</Text></FlatList>
  );
  try {
    await act(async () => {
      list = create(tree(), { createNodeMock: () => ({
        getScrollResponder: () => ({ scrollToEnd: nativeScrollToEnd }),
        scrollToOffset: ({ offset }: { offset: number }) => offsets.push(offset),
      }) });
    });
    await act(async () => {
      const native = list!.root.findByType(nativeListTag);
      native.props.onLayout({ nativeEvent: { layout: { width: 600, height: 300 } } });
      native.props.onContentSizeChange(1100, 1000);
      native.props.onScroll({ nativeEvent: {
        contentOffset: { x: 0, y: 680 }, contentSize: { width: 1100, height: 1000 },
        layoutMeasurement: { width: 600, height: 300 },
      } });
      frames.flush();
    });
    await act(async () => { list!.update(tree({ id: 1, target: 'end' })); });
    expect(offsets).toEqual([700]);
    expect(nativeScrollToEnd).not.toHaveBeenCalled();
  } finally {
    await act(async () => { list?.unmount(); });
    frames.restore();
  }
});
