import { HttpApiEvent, RoomEvent, SyncState, type Membership, type Room } from 'matrix-js-sdk';

/**
 * Pure eviction-trigger decisions for the guest SPA.
 *
 * A guest is minted for exactly one room. The client-level
 * `RoomEvent.MyMembership` listener therefore treats losing own membership
 * (`leave` or `ban`) in any room it knows about as the end of the session,
 * not only the call room: the guest has no other room to stay in.
 */

export function shouldEvictOnSessionEvent(event: string): boolean {
  // matrix-js-sdk emits the dead-token event under HttpApiEvent (the HTTP
  // layer emits onto the client), not under ClientEvent.
  return event === HttpApiEvent.SessionLoggedOut;
}

export function shouldEvictOnMembership(membership: string): boolean {
  return membership === 'leave' || membership === 'ban';
}

interface ErrcodeError {
  readonly errcode?: unknown;
}

function matrixErrorCode(error: unknown): string | undefined {
  if (typeof error !== 'object' || error === null || !('errcode' in error)) {
    return undefined;
  }
  const errcode = (error as ErrcodeError).errcode;
  return typeof errcode === 'string' ? errcode : undefined;
}

export function shouldEvictOnSyncError(
  state: SyncState,
  data?: { readonly error?: unknown },
): boolean {
  return state === SyncState.Error && matrixErrorCode(data?.error) === 'M_UNKNOWN_TOKEN';
}

type SessionLoggedOutListener = () => void;
type MyMembershipListener = (
  room: Room,
  membership: Membership,
  prevMembership?: Membership,
) => void;

export interface EvictionEmitter {
  on(event: typeof HttpApiEvent.SessionLoggedOut, listener: SessionLoggedOutListener): void;
  off(event: typeof HttpApiEvent.SessionLoggedOut, listener: SessionLoggedOutListener): void;
  on(event: typeof RoomEvent.MyMembership, listener: MyMembershipListener): void;
  off(event: typeof RoomEvent.MyMembership, listener: MyMembershipListener): void;
}

export function attachEvictionTriggers(
  client: EvictionEmitter,
  onEvict: () => void,
): () => void {
  const onSessionLoggedOut: SessionLoggedOutListener = () => {
    // Bound to the single event above; the helper keeps the event-name
    // decision in one tested place.
    if (shouldEvictOnSessionEvent(HttpApiEvent.SessionLoggedOut)) {
      onEvict();
    }
  };
  const onMyMembership: MyMembershipListener = (_room, membership) => {
    if (shouldEvictOnMembership(membership)) {
      onEvict();
    }
  };
  client.on(HttpApiEvent.SessionLoggedOut, onSessionLoggedOut);
  client.on(RoomEvent.MyMembership, onMyMembership);
  return () => {
    client.off(HttpApiEvent.SessionLoggedOut, onSessionLoggedOut);
    client.off(RoomEvent.MyMembership, onMyMembership);
  };
}
