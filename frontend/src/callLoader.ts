export type OnceLoader<T> = () => Promise<T>;

/**
 * Wraps a dynamic import so every caller receives the same in-flight promise.
 * A failed load clears the cache so a later render can retry.
 */
export function createOnceLoader<T>(load: () => Promise<T>): OnceLoader<T> {
  let pending: Promise<T> | null = null;
  return () => {
    if (pending === null) {
      pending = load().catch((error: unknown) => {
        pending = null;
        throw error;
      });
    }
    return pending;
  };
}
