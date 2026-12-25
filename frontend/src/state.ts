import { useSyncExternalStore } from 'react';

import type { JoinErrorCode, JoinResponse } from './join';

export type AppErrorCode = JoinErrorCode | 'client-start' | 'sync-timeout';

export type SyncStatus = 'pending' | 'synced';

export type AppState =
  | { readonly phase: 'loading' }
  | { readonly phase: 'join-error'; readonly code: AppErrorCode }
  | { readonly phase: 'in-call'; readonly join: JoinResponse; readonly sync: SyncStatus }
  | { readonly phase: 'evicted' };

type Listener = () => void;

export interface AppStore {
  getState(): AppState;
  setState(next: AppState): void;
  subscribe(listener: Listener): () => void;
}

export function createAppStore(initial: AppState = { phase: 'loading' }): AppStore {
  let state = initial;
  const listeners = new Set<Listener>();

  return {
    getState: () => state,
    setState(next) {
      if (Object.is(state, next)) {
        return;
      }
      state = next;
      for (const listener of listeners) {
        listener();
      }
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}

export const appStore = createAppStore();

export function useAppState(): AppState {
  return useSyncExternalStore(appStore.subscribe, appStore.getState);
}
