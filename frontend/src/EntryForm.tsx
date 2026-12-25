import type { MatrixClient } from 'matrix-js-sdk';
import { useEffect, useRef, useState, type FormEvent } from 'react';

import type { JoinResponse } from './join';

export const MAX_DISPLAY_NAME_LENGTH = 32;

export type ProfileClient = Pick<MatrixClient, 'getProfileInfo'>;
export type DisplayNameClient = Pick<MatrixClient, 'setDisplayName'>;
export type EntrySubmitResult = 'joined' | 'invalid' | 'error';

/**
 * Returns the trimmed display name, or null when nothing usable is left.
 */
export function validateName(value: string): string | null {
  const trimmed = value.trim();
  return trimmed.length === 0 ? null : trimmed;
}

/**
 * Reads the guest's current display name for prefilling the entry form.
 * A missing profile field or a failed lookup falls back to an empty input.
 */
export async function fetchCurrentDisplayName(
  client: ProfileClient,
  userId: string,
): Promise<string> {
  try {
    const profile = await client.getProfileInfo(userId);
    return profile.displayname ?? '';
  } catch {
    return '';
  }
}

/**
 * Persists the guest's chosen display name before handing off to the call.
 * The profile write must land first so other participants see the name
 * as soon as the guest joins.
 */
export async function submitEntry(
  client: DisplayNameClient,
  rawName: string,
  onJoin: () => void,
): Promise<EntrySubmitResult> {
  const name = validateName(rawName);
  if (name === null) {
    return 'invalid';
  }
  try {
    await client.setDisplayName(name);
  } catch {
    return 'error';
  }
  onJoin();
  return 'joined';
}

export interface EntryFormProps {
  client: MatrixClient;
  join: JoinResponse;
  onJoin: () => void;
}

export function EntryForm({ client, join, onJoin }: EntryFormProps) {
  const [name, setName] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [submitError, setSubmitError] = useState(false);
  const editedRef = useRef(false);

  useEffect(() => {
    let cancelled = false;
    void fetchCurrentDisplayName(client, join.user_id).then((current) => {
      if (!cancelled && !editedRef.current) {
        setName(current);
      }
    });
    return () => {
      cancelled = true;
    };
  }, [client, join.user_id]);

  const trimmedName = validateName(name);

  async function handleSubmit(event: FormEvent<HTMLFormElement>): Promise<void> {
    event.preventDefault();
    if (submitting) {
      return;
    }
    setSubmitting(true);
    setSubmitError(false);
    const result = await submitEntry(client, name, onJoin);
    if (result === 'error') {
      setSubmitError(true);
    }
    if (result !== 'joined') {
      setSubmitting(false);
    }
  }

  return (
    <section className="entry-form" data-testid="entry-form">
      <form onSubmit={(event) => void handleSubmit(event)}>
        <label htmlFor="guest-display-name">Your name</label>
        <input
          id="guest-display-name"
          name="displayName"
          type="text"
          value={name}
          maxLength={MAX_DISPLAY_NAME_LENGTH}
          onChange={(event) => {
            editedRef.current = true;
            setName(event.target.value);
          }}
          autoComplete="name"
          autoFocus
        />
        <button type="submit" disabled={trimmedName === null || submitting}>
          {submitting ? 'Joining…' : 'Join'}
        </button>
        {submitError ? <p role="alert">Could not set your display name.</p> : null}
      </form>
    </section>
  );
}
