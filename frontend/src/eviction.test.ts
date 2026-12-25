import { HttpApiEvent, RoomEvent, SyncState, type Room } from 'matrix-js-sdk';
import { describe, expect, it, vi } from 'vitest';

import {
  attachEvictionTriggers,
  shouldEvictOnMembership,
  shouldEvictOnSessionEvent,
  shouldEvictOnSyncError,
} from './eviction';

describe('shouldEvictOnSessionEvent', () => {
  it('should_evict_on_session_logged_out', () => {
    expect(shouldEvictOnSessionEvent(HttpApiEvent.SessionLoggedOut)).toBe(true);
  });

  it('should_not_evict_on_other_client_events', () => {
    expect(shouldEvictOnSessionEvent('sync')).toBe(false);
    expect(shouldEvictOnSessionEvent('Room.myMembership')).toBe(false);
    expect(shouldEvictOnSessionEvent('no_consent')).toBe(false);
  });
});

describe('shouldEvictOnMembership', () => {
  it('should_evict_on_membership_leave', () => {
    expect(shouldEvictOnMembership('leave')).toBe(true);
  });

  it('should_evict_on_membership_ban', () => {
    expect(shouldEvictOnMembership('ban')).toBe(true);
  });

  it('should_not_evict_on_membership_join', () => {
    expect(shouldEvictOnMembership('join')).toBe(false);
  });

  it('should_not_evict_on_membership_invite', () => {
    expect(shouldEvictOnMembership('invite')).toBe(false);
  });

  it('should_not_evict_on_knock_or_other_membership', () => {
    expect(shouldEvictOnMembership('knock')).toBe(false);
    expect(shouldEvictOnMembership('')).toBe(false);
  });

  // A guest is minted for exactly one room. Losing own membership in ANY room
  // the client knows about ends the session; the helper is deliberately
  // room-agnostic so the client-level RoomEvent.MyMembership listener evicts
  // on a leave or ban in an "other" room too.
  it('should_evict_on_own_membership_loss_in_any_room', () => {
    const callRoomMembership = shouldEvictOnMembership('leave');
    const otherRoomMembership = shouldEvictOnMembership('ban');
    expect(callRoomMembership).toBe(true);
    expect(otherRoomMembership).toBe(true);
  });
});

describe('attachEvictionTriggers', () => {
  class FakeEmitter {
    private readonly listeners = new Map<string, Set<(...args: never[]) => void>>();

    on(event: string, listener: (...args: never[]) => void): void {
      const set = this.listeners.get(event) ?? new Set();
      set.add(listener);
      this.listeners.set(event, set);
    }

    off(event: string, listener: (...args: never[]) => void): void {
      this.listeners.get(event)?.delete(listener);
    }

    emit(event: string, ...args: unknown[]): void {
      for (const listener of [...(this.listeners.get(event) ?? [])]) {
        (listener as (...a: unknown[]) => void)(...args);
      }
    }
  }

  const ROOM = { roomId: '!call:example.com' } as Room;

  function attach(): { emitter: FakeEmitter; onEvict: ReturnType<typeof vi.fn>; detach: () => void } {
    const emitter = new FakeEmitter();
    const onEvict = vi.fn();
    const detach = attachEvictionTriggers(emitter, onEvict);
    return { emitter, onEvict, detach };
  }

  it('should_evict_when_session_logged_out_fires', () => {
    const { emitter, onEvict } = attach();
    emitter.emit(HttpApiEvent.SessionLoggedOut, { errcode: 'M_UNKNOWN_TOKEN' });
    expect(onEvict).toHaveBeenCalledTimes(1);
  });

  it('should_evict_when_own_membership_is_leave_or_ban', () => {
    const { emitter, onEvict } = attach();
    emitter.emit(RoomEvent.MyMembership, ROOM, 'leave', 'join');
    emitter.emit(RoomEvent.MyMembership, ROOM, 'ban', 'join');
    expect(onEvict).toHaveBeenCalledTimes(2);
  });

  it('should_not_evict_when_own_membership_is_join_or_invite', () => {
    const { emitter, onEvict } = attach();
    emitter.emit(RoomEvent.MyMembership, ROOM, 'join', 'invite');
    emitter.emit(RoomEvent.MyMembership, ROOM, 'invite', 'leave');
    expect(onEvict).not.toHaveBeenCalled();
  });

  it('should_evict_on_leave_in_another_room_too', () => {
    // Room identity is ignored: a guest has no other room to stay in.
    const { emitter, onEvict } = attach();
    emitter.emit(RoomEvent.MyMembership, { roomId: '!other:example.com' }, 'leave', 'join');
    expect(onEvict).toHaveBeenCalledTimes(1);
  });

  it('should_remove_both_listeners_when_detached', () => {
    const { emitter, onEvict, detach } = attach();
    detach();
    emitter.emit(HttpApiEvent.SessionLoggedOut, { errcode: 'M_UNKNOWN_TOKEN' });
    emitter.emit(RoomEvent.MyMembership, ROOM, 'ban', 'join');
    expect(onEvict).not.toHaveBeenCalled();
  });
});

describe('shouldEvictOnSyncError', () => {
  it('should_evict_when_sync_fails_with_unknown_token', () => {
    expect(
      shouldEvictOnSyncError(SyncState.Error, { error: { errcode: 'M_UNKNOWN_TOKEN' } }),
    ).toBe(true);
  });

  it('should_not_evict_on_other_sync_errors', () => {
    expect(shouldEvictOnSyncError(SyncState.Error, { error: { errcode: 'M_LIMIT_EXCEEDED' } })).toBe(
      false,
    );
    expect(shouldEvictOnSyncError(SyncState.Error, { error: new Error('network down') })).toBe(
      false,
    );
    expect(shouldEvictOnSyncError(SyncState.Error, {})).toBe(false);
    expect(shouldEvictOnSyncError(SyncState.Error, undefined)).toBe(false);
  });

  it('should_not_evict_on_non_error_sync_states', () => {
    expect(
      shouldEvictOnSyncError(SyncState.Syncing, { error: { errcode: 'M_UNKNOWN_TOKEN' } }),
    ).toBe(false);
    expect(shouldEvictOnSyncError(SyncState.Reconnecting, undefined)).toBe(false);
  });
});
