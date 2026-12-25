/**
 * Guest join API client.
 *
 * The browser holds the HttpOnly `gc_session` cookie; `fetch` sends it
 * automatically for same-origin requests, so no cookie is touched here.
 */

export type JoinResponse = {
  user_id: string;
  room_id: string;
  access_token: string;
  device_id: string;
  homeserver: string;
};

export type JoinError =
  | { readonly type: 'not-found'; readonly status: 404 }
  | { readonly type: 'limit'; readonly status: 409 }
  | { readonly type: 'call-not-active'; readonly status: 409 }
  | { readonly type: 'room-not-configured'; readonly status: 409 }
  | { readonly type: 'rate-limited'; readonly status: 429 }
  | { readonly type: 'internal'; readonly status: number | null }
  | { readonly type: 'network'; readonly status: null };

export type JoinErrorCode = JoinError['type'];

export class JoinRequestError extends Error {
  readonly error: JoinError;

  constructor(error: JoinError) {
    super(`join failed: ${error.type}`);
    this.name = 'JoinRequestError';
    this.error = error;
  }
}

const GUEST_PATH_PATTERN = /^\/g\/([A-Za-z0-9_-]{22})\/?$/;
const SESSION_ROUTE = '/api/session';
const JOIN_ROUTE = '/api/join';

export function parseTokenFromPath(path: string): string | null {
  const match = GUEST_PATH_PATTERN.exec(path);
  return match?.[1] ?? null;
}

export async function joinByToken(token: string): Promise<JoinResponse> {
  const sessionResponse = await sendRequest(
    `${SESSION_ROUTE}?link_token=${encodeURIComponent(token)}`,
    { method: 'GET', credentials: 'same-origin' },
  );

  if (sessionResponse.status === 200) {
    return parseJoinResponse(sessionResponse);
  }
  if (sessionResponse.status !== 401) {
    throw new JoinRequestError(await mapErrorResponse(sessionResponse));
  }

  const joinResponse = await sendRequest(JOIN_ROUTE, {
    method: 'POST',
    credentials: 'same-origin',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ link_token: token }),
  });

  if (joinResponse.status === 200) {
    return parseJoinResponse(joinResponse);
  }
  throw new JoinRequestError(await mapErrorResponse(joinResponse));
}

async function sendRequest(url: string, init: RequestInit): Promise<Response> {
  try {
    return await fetch(url, init);
  } catch {
    throw new JoinRequestError({ type: 'network', status: null });
  }
}

async function parseJoinResponse(response: Response): Promise<JoinResponse> {
  const body = await readJson(response);
  if (!isJoinResponse(body)) {
    throw new JoinRequestError({ type: 'internal', status: response.status });
  }
  return body;
}

async function mapErrorResponse(response: Response): Promise<JoinError> {
  const body = await readJson(response);
  const message = isRecord(body) && typeof body.error === 'string' ? body.error : null;

  switch (response.status) {
    case 404:
      return { type: 'not-found', status: 404 };
    case 409:
      if (message === 'guest limit reached') {
        return { type: 'limit', status: 409 };
      }
      if (message === 'call not active') {
        return { type: 'call-not-active', status: 409 };
      }
      if (message === 'room not configured for guest calls') {
        return { type: 'room-not-configured', status: 409 };
      }
      return { type: 'internal', status: 409 };
    case 429:
      return { type: 'rate-limited', status: 429 };
    default:
      return { type: 'internal', status: response.status };
  }
}

async function readJson(response: Response): Promise<unknown> {
  try {
    return await response.json();
  } catch {
    return null;
  }
}

function isJoinResponse(value: unknown): value is JoinResponse {
  if (!isRecord(value)) {
    return false;
  }
  return (
    typeof value.user_id === 'string' &&
    typeof value.room_id === 'string' &&
    typeof value.access_token === 'string' &&
    typeof value.device_id === 'string' &&
    typeof value.homeserver === 'string'
  );
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}
