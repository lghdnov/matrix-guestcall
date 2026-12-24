export interface GuestClient {
  initRustCrypto(options?: { useIndexedDB?: boolean }): Promise<void>;
  startClient(): Promise<void>;
}

/**
 * Initializes end-to-end encryption before syncing starts: Element Call needs
 * the host client's rust crypto to join encrypted calls. The guest session is
 * ephemeral, so the crypto store stays in memory instead of IndexedDB.
 */
export async function bootstrapGuestClient(client: GuestClient): Promise<void> {
  await client.initRustCrypto({ useIndexedDB: false });
  await client.startClient();
}
