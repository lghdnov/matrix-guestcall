import { describe, expect, it } from 'vitest';

import { appErrorMessage } from './errorMessages';
import type { AppErrorCode } from './state';

describe('appErrorMessage', () => {
  it.each([
    ['not-found', 'This link is invalid or expired'],
    ['limit', 'This call is full'],
    ['call-not-active', "The call hasn't started yet"],
    ['rate-limited', 'Too many attempts, try again later'],
    ['internal', 'Something went wrong'],
    ['network', 'Connection failed'],
    ['client-start', 'Could not connect to the server'],
    ['sync-timeout', 'Something went wrong'],
    [
      'room-not-configured',
      "This room isn't set up for guest calls yet — ask the host to run the create command again.",
    ],
  ] satisfies ReadonlyArray<[AppErrorCode, string]>)(
    'should_map_%s_to_user_facing_message',
    (code, expected) => {
      expect(appErrorMessage(code)).toBe(expected);
    },
  );
});
