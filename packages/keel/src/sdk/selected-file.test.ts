import { expect, test } from 'bun:test';
import { createContext, runInContext } from 'node:vm';
import { GUEST_BUNDLE_CODE } from '../guest/build/bundle';
import { encodeBase64 } from '../guest/runtime/reconciler/sandbox-compat';
import { File, createFilePicker } from './selected-file';

test('the SDK exposes the complete-read limit while streaming remains pull-based', async () => {
  const offsets: number[] = [];
  const file = new File({ fileId: 'file', name: 'large.txt', size: 33 * 1024 * 1024, type: 'text/plain' }, {
    read: async ({ offset }) => { offsets.push(offset); return 'QQ=='; },
    release: async () => {},
  });
  expect(File.maxBufferBytes).toBe(32 * 1024 * 1024);
  await expect(file.arrayBuffer()).rejects.toThrow(RangeError);
  await expect(file.text()).rejects.toThrow(RangeError);
  expect(offsets).toEqual([]);
  const reader = file.stream();
  expect((await reader.next()).value).toEqual(Uint8Array.of(65));
  expect(offsets).toEqual([0]);
  expect((await reader.next()).value).toEqual(Uint8Array.of(65));
  expect(offsets).toEqual([0, 1]);
  await reader.return();
});

test('selected files are lazy and combine consecutive chunks for complete reads', async () => {
  const metadata = { fileId: 'file', name: 'example.txt', size: 4, type: 'text/plain' };
  const bytes = new Uint8Array([0xe4, 0xb8, 0xad, 0x21]);
  const offsets: number[] = [];
  const pick = createFilePicker(async (input) => {
    expect(input).toEqual({ multiple: true, reference: true });
    return { files: [metadata] };
  }, {
    read: async ({ fileId, offset }) => {
      expect(fileId).toBe(metadata.fileId);
      offsets.push(offset);
      return encodeBase64(bytes.subarray(offset, offset + 2));
    },
    release: async (input) => { expect(input).toEqual({ fileId: metadata.fileId, reference: true }); },
  });
  const { files: [file] } = await pick({ multiple: true });
  expect(offsets).toEqual([]);
  for await (const block of file.stream()) {
    expect(block).toEqual(bytes.subarray(0, 2));
    break;
  }
  expect(offsets).toEqual([0]);
  expect(await file.text()).toBe('\u4e2d!');
  expect(new Uint8Array(await file.arrayBuffer())).toEqual(bytes);
  expect(offsets).toEqual([0, 0, 2, 0, 2]);
  await file.release();
});

test('the injected Guest runtime includes the file picker and supports streamed File reads', async () => {
  const context = createContext({ setTimeout, clearTimeout });
  runInContext(GUEST_BUNDLE_CODE, context);
  const result = runInContext(`
    (async function () {
      const pick = KeelGuest.createFilePicker(async function () {
        return { files: [{ fileId: 'file', name: 'case.txt', size: 2, type: 'text/plain' }] };
      }, {
        read: async function (input) { return input.offset === 0 ? 'QQ==' : 'Qg=='; },
        release: async function () {},
      });
      const { files } = await pick();
      return files[0].text();
    })()
  `, context);
  expect(await result).toBe('AB');
});
