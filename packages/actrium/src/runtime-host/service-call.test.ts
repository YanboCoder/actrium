import { afterEach, describe, expect, spyOn, test } from 'bun:test';

import { callHttpService, callNativeService } from './service-call';

const request = {
  requestId: 'request-1',
  route: 'echo.EchoService.Echo',
  payloadBase64: 'AAEC',
  timeoutMs: 30_000,
};

const url = 'http://localhost/v1/call';
let restoreFetch: (() => void) | undefined;

function mockResponse(body: string, contentType: string, status = 502) {
  const fetch = spyOn(globalThis, 'fetch').mockResolvedValue(
    new Response(body, { status, headers: { 'Content-Type': contentType } })
  );
  restoreFetch = () => fetch.mockRestore();
}

afterEach(() => {
  restoreFetch?.();
  restoreFetch = undefined;
});

describe('HTTP Service calls', () => {
  test('returns the payload from a successful response', async () => {
    mockResponse('{"success":true,"payloadBase64":"AAEC"}', 'application/json', 200);
    expect(await callHttpService(url, request)).toEqual({ success: true, payloadBase64: 'AAEC' });
  });

  test('keeps the entire structured failure, including fields outside error', async () => {
    const body = '{"success":false,"error":{"message":"unavailable","code":"E_ROUTE","details":{"retryAfterMs":25}},"requestId":"upstream-1"}';
    mockResponse(body, 'application/json', 200);
    expect(await callHttpService(url, request)).toEqual({ success: false, message: body });
  });

  test('keeps a multiline failure body verbatim', async () => {
    const body = 'actr offline\nsecond line\n';
    mockResponse(body, 'text/plain');
    expect(await callHttpService(url, request)).toEqual({ success: false, message: body });
  });

  test('keeps a gateway response body even if it is mislabeled as JSON', async () => {
    const body = '<html>gateway unavailable</html>';
    mockResponse(body, 'application/json');
    expect(await callHttpService(url, request)).toEqual({ success: false, message: body });
  });

  test('includes the HTTP status when the error response has no body', async () => {
    mockResponse('', 'application/json');
    expect(await callHttpService(url, request)).toEqual({ success: false, message: 'HTTP 502' });
  });

  test('keeps the code and nested cause on a transport rejection', async () => {
    const error = Object.assign(new Error('fetch failed', { cause: new Error('offline') }), {
      code: 'E_TRANSPORT',
    });
    const fetch = spyOn(globalThis, 'fetch').mockRejectedValue(error);
    restoreFetch = () => fetch.mockRestore();

    const result = await callHttpService(url, request);
    expect(result.success).toBe(false);
    expect(JSON.parse(result.message!)).toMatchObject({
      message: 'fetch failed',
      code: 'E_TRANSPORT',
      cause: { message: 'offline' },
    });
  });
});

test('keeps the native rejection code and upstream details', async () => {
  const userInfo = { code: 'delivery_uncertain', details: { operationId: 'op-1', cause: 'offline' } };
  const error = Object.assign(new Error('delivery uncertain'), {
    code: 'realm_service_call_failed',
    userInfo,
  });
  const result = await callNativeService({ call: async () => { throw error; } }, 'tab-1', request, 0);

  expect(result.success).toBe(false);
  expect(JSON.parse(result.message!)).toMatchObject({
    message: 'delivery uncertain',
    code: 'realm_service_call_failed',
    userInfo,
  });
});

test('opens an upload on the native bridge and returns its Host ID', async () => {
  const uploadId = '12345678-1234-1234-1234-123456789abc';
  const result = await callNativeService({
    call: async () => { throw new Error('The unpinned call must not run.'); },
    upload: async (tabId, input) => {
      expect(tabId).toBe('tab-1');
      expect(input).toEqual({
        action: 'open', route: request.route, payloadBase64: request.payloadBase64, timeoutMs: request.timeoutMs, reloadKey: 7,
      });
      return { uploadId, payloadBase64: 'AQID' };
    },
  }, 'tab-1', { ...request, upload: { action: 'open' } }, 7);
  expect(result).toEqual({ success: true, uploadId, payloadBase64: 'AQID' });
});

test('rejects a pinned upload call on the HTTP gateway', async () => {
  const fetch = spyOn(globalThis, 'fetch');
  restoreFetch = () => fetch.mockRestore();
  const result = await callHttpService(url, { ...request, upload: { action: 'open' } });
  expect(result.success).toBe(false);
  expect(fetch).not.toHaveBeenCalled();
});
