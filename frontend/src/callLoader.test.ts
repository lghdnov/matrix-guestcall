import { describe, expect, it, vi } from 'vitest';

import { createOnceLoader } from './callLoader';

describe('createOnceLoader', () => {
  it('should_load_once_and_reuse_the_same_promise', async () => {
    const load = vi.fn<() => Promise<string>>().mockResolvedValue('call module');
    const loader = createOnceLoader(load);

    const first = loader();
    const second = loader();

    expect(first).toBe(second);
    expect(load).toHaveBeenCalledTimes(1);
    await expect(first).resolves.toBe('call module');
  });

  it('should_retry_after_a_failed_load', async () => {
    const load = vi
      .fn<() => Promise<string>>()
      .mockRejectedValueOnce(new Error('chunk failed'))
      .mockResolvedValueOnce('call module');
    const loader = createOnceLoader(load);

    await expect(loader()).rejects.toThrow('chunk failed');
    await expect(loader()).resolves.toBe('call module');
    expect(load).toHaveBeenCalledTimes(2);
  });
});
