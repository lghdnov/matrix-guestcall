import type { AppErrorCode } from './state';

const ERROR_MESSAGES: Record<AppErrorCode, string> = {
  'not-found': 'This link is invalid or expired',
  limit: 'This call is full',
  'call-not-active': "The call hasn't started yet",
  'rate-limited': 'Too many attempts, try again later',
  internal: 'Something went wrong',
  network: 'Connection failed',
  'client-start': 'Could not connect to the server',
  'sync-timeout': 'Something went wrong',
};

export function appErrorMessage(code: AppErrorCode): string {
  return ERROR_MESSAGES[code];
}
