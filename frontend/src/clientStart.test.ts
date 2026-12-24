import { describe, expect, it, vi } from 'vitest';

import { bootstrapGuestClient } from './clientStart';

function fakeClient(calls: string[], failures: { crypto?: Error; start?: Error } = {}) {
  return {
    initRustCrypto: vi.fn(async () => {
      calls.push('initRustCrypto');
      if (failures.crypto !== undefined) {
        throw failures.crypto;
      }
    }),
    startClient: vi.fn(async () => {
      calls.push('startClient');
      if (failures.start !== undefined) {
        throw failures.start;
      }
    }),
  };
}

describe('bootstrapGuestClient', () => {
  it('should_initialize_rust_crypto_before_starting_client', async () => {
    const calls: string[] = [];
    const client = fakeClient(calls);

    await bootstrapGuestClient(client);

    expect(calls).toEqual(['initRustCrypto', 'startClient']);
    expect(client.initRustCrypto).toHaveBeenCalledWith({ useIndexedDB: false });
  });

  it('should_not_start_client_when_rust_crypto_initialization_fails', async () => {
    const calls: string[] = [];
    const failure = new Error('crypto unavailable');
    const client = fakeClient(calls, { crypto: failure });

    await expect(bootstrapGuestClient(client)).rejects.toBe(failure);
    expect(calls).toEqual(['initRustCrypto']);
    expect(client.startClient).not.toHaveBeenCalled();
  });

  it('should_propagate_start_client_failure', async () => {
    const calls: string[] = [];
    const failure = new Error('sync failed');
    const client = fakeClient(calls, { start: failure });

    await expect(bootstrapGuestClient(client)).rejects.toBe(failure);
    expect(calls).toEqual(['initRustCrypto', 'startClient']);
  });
});
