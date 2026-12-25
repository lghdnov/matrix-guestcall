import { describe, expect, it, vi } from 'vitest';

import {
  fetchCurrentDisplayName,
  submitEntry,
  validateName,
  type DisplayNameClient,
  type ProfileClient,
} from './EntryForm';

describe('fetchCurrentDisplayName', () => {
  it('should_prefill_current_displayname', async () => {
    const getProfileInfo = vi.fn<ProfileClient['getProfileInfo']>().mockResolvedValue({
      displayname: 'Alice',
    });
    const client: ProfileClient = { getProfileInfo };

    await expect(fetchCurrentDisplayName(client, '@guest:example.com')).resolves.toBe('Alice');
    expect(getProfileInfo).toHaveBeenCalledWith('@guest:example.com');
  });

  it('should_return_empty_string_when_displayname_is_missing', async () => {
    const client: ProfileClient = {
      getProfileInfo: vi.fn<ProfileClient['getProfileInfo']>().mockResolvedValue({}),
    };

    await expect(fetchCurrentDisplayName(client, '@guest:example.com')).resolves.toBe('');
  });

  it('should_return_empty_string_when_profile_fetch_fails', async () => {
    const client: ProfileClient = {
      getProfileInfo: vi.fn<ProfileClient['getProfileInfo']>().mockRejectedValue(new Error('offline')),
    };

    await expect(fetchCurrentDisplayName(client, '@guest:example.com')).resolves.toBe('');
  });
});

describe('validateName', () => {
  it('should_disable_join_when_empty_or_whitespace', () => {
    expect(validateName('')).toBeNull();
    expect(validateName('   ')).toBeNull();
    expect(validateName('\t\n')).toBeNull();
  });

  it('should_trim_before_submit', () => {
    expect(validateName('  Alice  ')).toBe('Alice');
    expect(validateName('Bob')).toBe('Bob');
  });
});

describe('submitEntry', () => {
  it('should_trim_before_submit', async () => {
    const setDisplayName = vi.fn<DisplayNameClient['setDisplayName']>().mockResolvedValue({});
    const client: DisplayNameClient = { setDisplayName };
    const onJoin = vi.fn();

    await expect(submitEntry(client, '  Alice  ', onJoin)).resolves.toBe('joined');

    expect(setDisplayName).toHaveBeenCalledWith('Alice');
    expect(onJoin).toHaveBeenCalledTimes(1);
  });

  it('should_call_set_displayname_then_join_on_submit', async () => {
    const calls: string[] = [];
    const setDisplayName = vi
      .fn<DisplayNameClient['setDisplayName']>()
      .mockImplementation(async (name: string) => {
        calls.push(`setDisplayName:${name}`);
        return {};
      });
    const client: DisplayNameClient = { setDisplayName };
    const onJoin = vi.fn(() => {
      calls.push('join');
    });

    await expect(submitEntry(client, 'Alice', onJoin)).resolves.toBe('joined');

    expect(calls).toEqual(['setDisplayName:Alice', 'join']);
  });

  it('should_not_join_when_name_is_empty_or_whitespace', async () => {
    const setDisplayName = vi.fn<DisplayNameClient['setDisplayName']>().mockResolvedValue({});
    const client: DisplayNameClient = { setDisplayName };
    const onJoin = vi.fn();

    await expect(submitEntry(client, '   ', onJoin)).resolves.toBe('invalid');

    expect(setDisplayName).not.toHaveBeenCalled();
    expect(onJoin).not.toHaveBeenCalled();
  });

  it('should_not_join_when_set_displayname_fails', async () => {
    const setDisplayName = vi
      .fn<DisplayNameClient['setDisplayName']>()
      .mockRejectedValue(new Error('M_FORBIDDEN'));
    const client: DisplayNameClient = { setDisplayName };
    const onJoin = vi.fn();

    await expect(submitEntry(client, 'Alice', onJoin)).resolves.toBe('error');

    expect(onJoin).not.toHaveBeenCalled();
  });
});
