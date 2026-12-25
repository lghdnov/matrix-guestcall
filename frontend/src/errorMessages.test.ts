import { describe, expect, it } from 'vitest';

import { appErrorMessage, EVICTION_MESSAGE } from './errorMessages';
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

describe('EVICTION_MESSAGE', () => {
  it('should_explain_that_the_guest_session_ended_without_naming_a_cause', () => {
    expect(EVICTION_MESSAGE).toBe(
      'Your guest session has ended (the call ended, you were removed, or the link expired). Ask the host for a new link to rejoin.',
    );
  });
});
