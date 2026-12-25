import { describe, expect, it } from 'vitest';

import { elementCallConfig } from './callConfig';
import type { JoinResponse } from './join';

const JOIN_RESPONSE: JoinResponse = {
  user_id: '@guest_0123456789abcdef:example.com',
  room_id: '!room:example.com',
  access_token: 'syt_guest_access_token',
  device_id: 'GUESTDEVICE',
  homeserver: 'https://matrix.example.com',
};

describe('elementCallConfig', () => {
  it('should_use_homeserver_from_join_response', () => {
    const config = elementCallConfig(JOIN_RESPONSE);

    expect(config).toEqual({
      default_server_config: {
        'm.homeserver': {
          base_url: 'https://matrix.example.com',
          server_name: 'example.com',
        },
      },
    });
  });

  it('should_preserve_homeserver_subpath_and_derive_server_name_from_user_id', () => {
    const config = elementCallConfig({
      ...JOIN_RESPONSE,
      user_id: '@guest_0123456789abcdef:aaal.ooo',
      homeserver: 'https://matrix.aaal.ooo/matrix',
    });

    expect(config.default_server_config?.['m.homeserver']).toEqual({
      base_url: 'https://matrix.aaal.ooo/matrix',
      server_name: 'aaal.ooo',
    });
  });

  it('should_fall_back_to_homeserver_hostname_when_user_id_has_no_server_name', () => {
    const config = elementCallConfig({
      ...JOIN_RESPONSE,
      user_id: '@guest_0123456789abcdef',
      homeserver: 'https://matrix.example.com:8448',
    });

    expect(config.default_server_config?.['m.homeserver'].server_name).toBe(
      'matrix.example.com',
    );
  });
});
