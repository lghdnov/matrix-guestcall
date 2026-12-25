import {
  ClientEvent,
  SyncState,
  createClient,
  type MatrixClient,
  type SyncStateData,
} from 'matrix-js-sdk';
import { logger } from 'matrix-js-sdk/lib/logger';
import { Suspense, lazy, useEffect, useState } from 'react';

import { createOnceLoader } from './callLoader';
import { bootstrapGuestClient } from './clientStart';
import { EntryForm } from './EntryForm';
import { appErrorMessage, EVICTION_MESSAGE } from './errorMessages';
import { attachEvictionTriggers, shouldEvictOnSyncError } from './eviction';
import type { JoinErrorCode, JoinResponse } from './join';
import { JoinRequestError, joinByToken, parseTokenFromPath } from './join';
import { appStore, useAppState } from './state';

export const SYNC_TIMEOUT_MS = 30_000;

// The entry form warms this promise before the guest clicks Join, so the
// post-click Suspense resolves without a cold fetch of the call chunk.
const loadCall = createOnceLoader(() => import('./Call'));
const Call = lazy(loadCall);

function prefetchCall(join: JoinResponse): void {
  void loadCall()
    .then((module) => module.warmElementCall(join))
    .catch((error: unknown) => {
      logger.warn(
        'Could not prefetch the call',
        error instanceof Error ? `${error.name}: ${error.message}` : 'unknown error',
      );
    });
}

function toJoinErrorCode(error: unknown): JoinErrorCode {
  return error instanceof JoinRequestError ? error.error.type : 'internal';
}

export function App() {
  const state = useAppState();
  const [client, setClient] = useState<MatrixClient | null>(null);
  const [enteredClient, setEnteredClient] = useState<MatrixClient | null>(null);

  useEffect(() => {
    let cancelled = false;
    let syncTimeout: number | null = null;
    let client: MatrixClient | null = null;
    let handleSync:
      | ((syncState: SyncState, prevState: SyncState | null, data?: SyncStateData) => void)
      | null = null;
    let detachEvictionTriggers: (() => void) | null = null;
    let synced = false;
    let failed = false;
    let evicted = false;
    let stopped = false;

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

      const stopClient = (): void => {
        if (stopped) {
          return;
        }
        stopped = true;
        matrixClient.stopClient();
      };

      const evict = (): void => {
        if (cancelled || evicted) {
          return;
        }
        evicted = true;
        clearSyncTimeout();
        stopClient();
        // Clear the client reference and move to the terminal phase together
        // so the lazy call component unmounts before its host can reconnect.
        setClient(null);
        appStore.setState({ phase: 'evicted' });
      };

      const markSyncedWhenRoomAvailable = (
        syncState: SyncState,
        _prevState: SyncState | null,
        data?: SyncStateData,
      ) => {
        if (cancelled || evicted) {
          return;
        }
        if (shouldEvictOnSyncError(syncState, data)) {
          evict();
          return;
        }
        if (syncState === SyncState.Error) {
          if (!synced) {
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
      // Attach before startClient so no dead-token or membership event is
      // missed between the initial sync and the UI hand-off.
      detachEvictionTriggers = attachEvictionTriggers(matrixClient, evict);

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
        if (!cancelled && !evicted && !synced) {
          clearSyncTimeout();
          appStore.setState({ phase: 'join-error', code: 'client-start' });
        }
        return;
      }
      if (!cancelled && !evicted && !synced && matrixClient.getRoom(join.room_id) !== null) {
        synced = true;
        clearSyncTimeout();
        appStore.setState({ phase: 'in-call', join, sync: 'synced' });
      }
      // Arm the sync deadline only once crypto bootstrap has finished so wasm
      // initialization does not consume the guest's sync window.
      if (!cancelled && !evicted && !synced && !failed) {
        syncTimeout = window.setTimeout(() => {
          syncTimeout = null;
          if (!cancelled && !evicted && !synced && !failed) {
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
        detachEvictionTriggers?.();
        if (!stopped) {
          stopped = true;
          client.stopClient();
        }
      }
    };
  }, []);

  const entryJoin =
    state.phase === 'in-call' &&
    state.sync === 'synced' &&
    client !== null &&
    enteredClient !== client
      ? state.join
      : null;

  useEffect(() => {
    if (entryJoin !== null) {
      prefetchCall(entryJoin);
    }
  }, [entryJoin]);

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

  if (state.phase === 'evicted') {
    return (
      <main>
        <section role="alert" data-testid="evicted">
          <p data-testid="evicted-message">{EVICTION_MESSAGE}</p>
        </section>
      </main>
    );
  }

  return (
    <main>
      {state.sync === 'synced' && client !== null ? (
        enteredClient === client ? (
          <Suspense fallback={<p role="status">Loading the call…</p>}>
            <Call client={client} join={state.join} />
          </Suspense>
        ) : (
          <EntryForm
            client={client}
            join={state.join}
            onJoin={() => setEnteredClient(client)}
          />
        )
      ) : (
        <p role="status">Connecting to the call…</p>
      )}
    </main>
  );
}
