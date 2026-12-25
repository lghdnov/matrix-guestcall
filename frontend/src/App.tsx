import { ClientEvent, SyncState, createClient, type MatrixClient } from 'matrix-js-sdk';
import { logger } from 'matrix-js-sdk/lib/logger';
import { Suspense, lazy, useEffect, useState } from 'react';

import { bootstrapGuestClient } from './clientStart';
import { appErrorMessage } from './errorMessages';
import type { JoinErrorCode, JoinResponse } from './join';
import { JoinRequestError, joinByToken, parseTokenFromPath } from './join';
import { appStore, useAppState } from './state';

export const SYNC_TIMEOUT_MS = 30_000;

const Call = lazy(() => import('./Call'));

function toJoinErrorCode(error: unknown): JoinErrorCode {
  return error instanceof JoinRequestError ? error.error.type : 'internal';
}

export function App() {
  const state = useAppState();
  const [client, setClient] = useState<MatrixClient | null>(null);

  useEffect(() => {
    let cancelled = false;
    let syncTimeout: number | null = null;
    let client: MatrixClient | null = null;
    let handleSync: ((syncState: SyncState) => void) | null = null;
    let synced = false;
    let failed = false;

    const clearSyncTimeout = (): void => {
      if (syncTimeout !== null) {
        window.clearTimeout(syncTimeout);
        syncTimeout = null;
      }
    };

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

      const matrixClient = createClient({
        baseUrl: join.homeserver,
        accessToken: join.access_token,
        userId: join.user_id,
        deviceId: join.device_id,
      });
      client = matrixClient;
      setClient(matrixClient);

      const markSyncedWhenRoomAvailable = (syncState: SyncState) => {
        if (syncState === SyncState.Error) {
          if (!synced && !cancelled) {
            failed = true;
            clearSyncTimeout();
            appStore.setState({ phase: 'join-error', code: 'client-start' });
          }
          return;
        }
        if (synced || (syncState !== SyncState.Prepared && syncState !== SyncState.Syncing)) {
          return;
        }
        if (matrixClient.getRoom(join.room_id) === null) {
          return;
        }
        synced = true;
        clearSyncTimeout();
        appStore.setState({ phase: 'in-call', join, sync: 'synced' });
      };
      handleSync = markSyncedWhenRoomAvailable;
      matrixClient.on(ClientEvent.Sync, markSyncedWhenRoomAvailable);

      try {
        // Rust crypto must be initialized before startClient() so the guest
        // device has keys ready for encrypted rooms (Element Call uses the
        // host client's crypto).
        await bootstrapGuestClient(matrixClient);
      } catch (error) {
        logger.error(
          'Could not start guest matrix client',
          error instanceof Error ? `${error.name}: ${error.message}` : 'unknown error',
        );
        if (!cancelled && !synced) {
          clearSyncTimeout();
          appStore.setState({ phase: 'join-error', code: 'client-start' });
        }
        return;
      }
      if (!cancelled && !synced && matrixClient.getRoom(join.room_id) !== null) {
        synced = true;
        clearSyncTimeout();
        appStore.setState({ phase: 'in-call', join, sync: 'synced' });
      }
      // Arm the sync deadline only once crypto bootstrap has finished so wasm
      // initialization does not consume the guest's sync window.
      if (!cancelled && !synced && !failed) {
        syncTimeout = window.setTimeout(() => {
          syncTimeout = null;
          if (!cancelled && !synced && !failed) {
            appStore.setState({ phase: 'join-error', code: 'sync-timeout' });
          }
        }, SYNC_TIMEOUT_MS);
      }
    }

    void run();

    return () => {
      cancelled = true;
      clearSyncTimeout();
      if (client !== null) {
        if (handleSync !== null) {
          client.off(ClientEvent.Sync, handleSync);
        }
        client.stopClient();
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
        <section role="alert" data-testid="join-error">
          <h1>Could not join the call</h1>
          <p data-testid="join-error-message" data-error-code={state.code}>
            {appErrorMessage(state.code)}
          </p>
        </section>
      </main>
    );
  }

  return (
    <main>
      {state.sync === 'synced' && client !== null ? (
        <Suspense fallback={<p role="status">Loading the call…</p>}>
          <Call client={client} join={state.join} />
        </Suspense>
      ) : (
        <p role="status">Connecting to the call…</p>
      )}
    </main>
  );
}
