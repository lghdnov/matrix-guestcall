import { useEffect, useRef } from 'react';
import { ClientEvent, SyncState, createClient, type MatrixClient } from 'matrix-js-sdk';

import type { JoinErrorCode, JoinResponse } from './join';
import { JoinRequestError, joinByToken, parseTokenFromPath } from './join';
import { appStore, useAppState } from './state';

function toJoinErrorCode(error: unknown): JoinErrorCode {
  return error instanceof JoinRequestError ? error.error.type : 'internal';
}

export function App() {
  const state = useAppState();
  const clientRef = useRef<MatrixClient | null>(null);

  useEffect(() => {
    let cancelled = false;
    let client: MatrixClient | null = null;
    let handleSync: ((syncState: SyncState) => void) | null = null;

    const token = parseTokenFromPath(window.location.pathname);
    if (token === null) {
      appStore.setState({ phase: 'join-error', code: 'not-found' });
      return;
    }

    appStore.setState({ phase: 'loading' });
    const linkToken: string = token;

    async function run() {
      let join: JoinResponse;
      try {
        join = await joinByToken(linkToken);
      } catch (error) {
        if (!cancelled) {
          appStore.setState({
            phase: 'join-error',
            code: toJoinErrorCode(error),
          });
        }
        return;
      }
      if (cancelled) {
        return;
      }

      appStore.setState({ phase: 'in-call', join, sync: 'pending' });

      // TASK 13 INTEGRATION POINT
      // E2EE bootstrap (`initRustCrypto`) is intentionally not called here.
      // Guest call rooms are expected to be unencrypted-friendly until Task 13
      // verifies the crypto requirements in its smoke test.
      const matrixClient = createClient({
        baseUrl: join.homeserver,
        accessToken: join.access_token,
        userId: join.user_id,
      });
      client = matrixClient;
      clientRef.current = matrixClient;

      const markSyncedWhenRoomAvailable = (syncState: SyncState) => {
        if (syncState === SyncState.Error) {
          appStore.setState({ phase: 'join-error', code: 'client-start' });
          return;
        }
        if (syncState !== SyncState.Prepared && syncState !== SyncState.Syncing) {
          return;
        }
        if (matrixClient.getRoom(join.room_id) === null) {
          return;
        }
        appStore.setState({ phase: 'in-call', join, sync: 'synced' });
      };
      handleSync = markSyncedWhenRoomAvailable;
      matrixClient.on(ClientEvent.Sync, markSyncedWhenRoomAvailable);

      try {
        // matrix-js-sdk 45 exposes `startClient()`; there is no `start()` alias.
        await matrixClient.startClient();
      } catch {
        if (!cancelled) {
          appStore.setState({ phase: 'join-error', code: 'client-start' });
        }
        return;
      }
      if (!cancelled && matrixClient.getRoom(join.room_id) !== null) {
        appStore.setState({ phase: 'in-call', join, sync: 'synced' });
      }
    }

    void run();

    return () => {
      cancelled = true;
      if (client !== null) {
        if (handleSync !== null) {
          client.off(ClientEvent.Sync, handleSync);
        }
        client.stopClient();
        clientRef.current = null;
      }
    };
  }, []);

  if (state.phase === 'loading') {
    return (
      <main>
        <p role="status">Joining call…</p>
      </main>
    );
  }

  if (state.phase === 'join-error') {
    return (
      <main>
        <section role="alert">
          <h1>Could not join the call</h1>
          <p data-testid="join-error-code">{state.code}</p>
        </section>
      </main>
    );
  }

  return (
    <main>
      {state.sync === 'synced' ? (
        <section data-testid="call-panel">
          <h1>You are in the call</h1>
          <dl>
            <dt>User</dt>
            <dd>{state.join.user_id}</dd>
            <dt>Room</dt>
            <dd>{state.join.room_id}</dd>
          </dl>
          {/* TASK 13 INTEGRATION POINT: replace this placeholder panel with the
              Element Call component, wrapped in a MatrixClientContext provider
              backed by clientRef.current. The client is synced for this room. */}
        </section>
      ) : (
        <p role="status">Connecting to the call…</p>
      )}
    </main>
  );
}
