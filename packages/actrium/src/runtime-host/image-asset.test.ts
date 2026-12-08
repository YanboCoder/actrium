import { describe, expect, test } from 'bun:test';
import { createFilePreviewRequests, isAllowedImageSource, pickGuestImageProps } from './image-asset';

describe('file preview requests', () => {
  test('a slow first preview cannot replace or reopen the latest preview', async () => {
    const requests = createFilePreviewRequests();
    const older = deferredPreview();
    const newer = deferredPreview();
    const shown: string[] = [];
    const a = requests.open('a', () => older.promise, (uri) => shown.push(uri));
    const b = requests.open('b', () => newer.promise, (uri) => shown.push(uri));
    newer.resolve('newer');
    await b;
    expect(shown).toEqual(['newer']);
    requests.invalidate();
    older.resolve('older');
    await a;
    expect(shown).toEqual(['newer']);
  });

  test('closing cancels the pending display, and releasing another file leaves it pending', async () => {
    const requests = createFilePreviewRequests();
    const pending = deferredPreview();
    const shown: string[] = [];
    const first = requests.open('b', () => pending.promise, (uri) => shown.push(uri));
    requests.invalidate();
    pending.resolve('dismissed');
    await first;
    expect(shown).toEqual([]);

    const next = deferredPreview();
    const second = requests.open('b', () => next.promise, (uri) => shown.push(uri));
    requests.invalidate('a');
    next.resolve('visible');
    await second;
    expect(shown).toEqual(['visible']);
  });
});

function deferredPreview() {
  let resolve!: (uri: string) => void;
  const promise = new Promise<string>((complete) => { resolve = complete; });
  return { promise, resolve };
}

describe('isAllowedImageSource', () => {
  test('allows package asset ids', () => {
    expect(isAllowedImageSource(42)).toBe(true);
  });

  test('allows bounded inline JPEG thumbnails', () => {
    const jpeg = '/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAACP/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AP7//2Q==';
    const uri = `data:image/jpeg;base64,${jpeg}`;
    expect(isAllowedImageSource({ uri })).toBe(true);
    expect(isAllowedImageSource({ uri, headers: { Authorization: 'secret' } })).toBe(false);
    expect(isAllowedImageSource({ uri: 'data:image/svg+xml;base64,PHN2Zz4=' })).toBe(false);
    expect(isAllowedImageSource({ uri: 'data:image/jpeg;base64,YQ==' })).toBe(false);
    expect(isAllowedImageSource({ uri: 'data:image/jpeg;base64,/9j/' })).toBe(false);
    expect(isAllowedImageSource({ uri: `data:image/jpeg;base64,${jpeg.slice(0, -8)}` })).toBe(false);
    expect(isAllowedImageSource({ uri: `data:image/jpeg;base64,/9j/${'AAAA'.repeat(4096)}` })).toBe(false);
  });

  test('rejects remote and header-bearing sources', () => {
    expect(isAllowedImageSource('https://example.com/image.png')).toBe(false);
    expect(isAllowedImageSource({ uri: 'https://example.com/image.png' })).toBe(
      false
    );
    expect(
      isAllowedImageSource({
        uri: 'https://example.com/image.png',
        headers: { Authorization: 'secret' },
      })
    ).toBe(false);
    expect(isAllowedImageSource(undefined)).toBe(false);
  });

  test('forwards only display props', () => {
    expect(
      pickGuestImageProps({
        source: 42,
        style: { width: 10 },
        testID: 'guest-image',
        src: 'https://example.com/image.png',
        srcSet: 'https://example.com/image.png 2x',
        crossOrigin: 'use-credentials',
        referrerPolicy: 'no-referrer-when-downgrade',
        defaultSource: { uri: 'https://example.com/default.png' },
        loadingIndicatorSource: {
          uri: 'https://example.com/loading.png',
        },
      })
    ).toEqual({
      source: 42,
      style: { width: 10 },
      testID: 'guest-image',
    });
  });
});
