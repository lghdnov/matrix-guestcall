import type { AppErrorCode } from './state';

const ERROR_MESSAGES: Record<AppErrorCode, string> = {
  'not-found': 'This link is invalid or expired',
  limit: 'This call is full',
  'call-not-active': "The call hasn't started yet",
  'room-not-configured':
    "This room isn't set up for guest calls yet — ask the host to run the create command again.",
  'rate-limited': 'Too many attempts, try again later',
  internal: 'Something went wrong',
  network: 'Connection failed',
  'client-start': 'Could not connect to the server',
  'sync-timeout': 'Something went wrong',
};

export const EVICTION_MESSAGE =
  'Your guest session has ended (the call ended, you were removed, or the link expired). Ask the host for a new link to rejoin.';

export function appErrorMessage(code: AppErrorCode): string {
  return ERROR_MESSAGES[code];
}
