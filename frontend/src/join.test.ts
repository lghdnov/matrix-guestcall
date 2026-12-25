import { afterEach, describe, expect, it, vi } from 'vitest';

import type { JoinErrorCode, JoinResponse } from './join';
import { JoinRequestError, joinByToken, parseTokenFromPath } from './join';

const TOKEN = 'A1b2C3d4E5f6G7h8I9j0K1';
const JOIN_RESPONSE: JoinResponse = {
  user_id: '@guest_0123456789abcdef:example.com',
  room_id: '!room:example.com',
  access_token: 'syt_guest_access_token',
  device_id: 'GUESTDEVICE',
  homeserver: 'https://matrix.example.com',
};

afterEach(() => {
  vi.unstubAllGlobals();
});

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

function mockFetch(responses: Response[]) {
  const fetchMock = vi.fn();
  for (const response of responses) {
    fetchMock.mockResolvedValueOnce(response);
  }
  vi.stubGlobal('fetch', fetchMock);
  return fetchMock;
}

async function joinFailure(token: string): Promise<JoinRequestError> {
  try {
    await joinByToken(token);
  } catch (error) {
    if (error instanceof JoinRequestError) {
      return error;
    }
    throw error;
  }
  throw new Error('expected joinByToken to reject');
}

describe('parseTokenFromPath', () => {
  it('should_extract_token_from_guest_path', () => {
    expect(parseTokenFromPath(`/g/${TOKEN}`)).toBe(TOKEN);
    expect(parseTokenFromPath(`/g/${TOKEN}/`)).toBe(TOKEN);
  });

  it('should_reject_garbage_token', () => {
    expect(parseTokenFromPath('/g/too-short')).toBeNull();
    expect(parseTokenFromPath(`/g/${TOKEN}A`)).toBeNull();
    expect(parseTokenFromPath('/g/AAAAAAAAAAAAAAAAAAAAA!')).toBeNull();
    expect(parseTokenFromPath(`/g/${TOKEN}/extra`)).toBeNull();
    expect(parseTokenFromPath(`/join/${TOKEN}`)).toBeNull();
    expect(parseTokenFromPath('/')).toBeNull();
    expect(parseTokenFromPath('')).toBeNull();
  });
});

describe('joinByToken', () => {
  it('should_call_join_when_no_session', async () => {
    const fetchMock = mockFetch([
      jsonResponse({ error: 'no session' }, 401),
      jsonResponse(JOIN_RESPONSE, 200),
    ]);

    const result = await joinByToken(TOKEN);

    expect(result).toEqual(JOIN_RESPONSE);
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(fetchMock).toHaveBeenNthCalledWith(1, `/api/session?link_token=${TOKEN}`, {
      method: 'GET',
      credentials: 'same-origin',
    });
    expect(fetchMock).toHaveBeenNthCalledWith(2, '/api/join', {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ link_token: TOKEN }),
    });
  });

  it('should_reuse_existing_session_without_joining', async () => {
    const fetchMock = mockFetch([jsonResponse(JOIN_RESPONSE, 200)]);

    const result = await joinByToken(TOKEN);

    expect(result).toEqual(JOIN_RESPONSE);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  const ERROR_CASES: Array<{ status: number; body: string; code: JoinErrorCode }> = [
    { status: 404, body: 'not found', code: 'not-found' },
    { status: 409, body: 'guest limit reached', code: 'limit' },
    { status: 409, body: 'call not active', code: 'call-not-active' },
    { status: 409, body: 'room not configured for guest calls', code: 'room-not-configured' },
    { status: 429, body: 'rate limit exceeded', code: 'rate-limited' },
    { status: 500, body: 'internal error', code: 'internal' },
  ];

  it.each(ERROR_CASES)(
    'should map session $status $body to $code without joining',
    async ({ status, body, code }) => {
      const fetchMock = mockFetch([jsonResponse({ error: body }, status)]);

      const failure = await joinFailure(TOKEN);

      expect(failure.error.type).toBe(code);
      expect(fetchMock).toHaveBeenCalledTimes(1);
    },
  );

  it.each(ERROR_CASES)(
    'should map join $status $body to $code after missing session',
    async ({ status, body, code }) => {
      const fetchMock = mockFetch([
        jsonResponse({ error: 'no session' }, 401),
        jsonResponse({ error: body }, status),
      ]);

      const failure = await joinFailure(TOKEN);

      expect(failure.error.type).toBe(code);
      expect(fetchMock).toHaveBeenCalledTimes(2);
    },
  );

  it('should report fetch failure as network error', async () => {
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new TypeError('fetch failed')));

    const failure = await joinFailure(TOKEN);

    expect(failure.error.type).toBe('network');
  });

  it('should report malformed success body as internal error', async () => {
    mockFetch([jsonResponse({ error: 'no session' }, 401), jsonResponse({ user_id: 'only' }, 200)]);

    const failure = await joinFailure(TOKEN);

    expect(failure.error.type).toBe('internal');
  });

  it('should reject join response without device_id', async () => {
    const { device_id: _omit, ...withoutDevice } = JOIN_RESPONSE;
    mockFetch([
      jsonResponse({ error: 'no session' }, 401),
      jsonResponse(withoutDevice, 200),
    ]);

    const failure = await joinFailure(TOKEN);

    expect(failure.error.type).toBe('internal');
  });
});
