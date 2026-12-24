import type { ConfigOptions } from '@element-hq/element-call-component/api';

import type { JoinResponse } from './join';

/**
 * Minimal Element Call configuration: the guest's homeserver from the join
 * response. Element Call discovers its MatrixRTC transport from the homeserver
 * itself and uses the host's Matrix client for authentication.
 */
export function elementCallConfig(join: JoinResponse): ConfigOptions {
  return {
    default_server_config: {
      'm.homeserver': {
        base_url: join.homeserver,
        server_name: serverNameFromUserId(join.user_id) ?? hostnameOf(join.homeserver),
      },
    },
  };
}

function serverNameFromUserId(userId: string): string | undefined {
  const separator = userId.indexOf(':');
  if (!userId.startsWith('@') || separator <= 1 || separator === userId.length - 1) {
    return undefined;
  }
  return userId.slice(separator + 1);
}

function hostnameOf(url: string): string {
  try {
    return new URL(url).hostname;
  } catch {
    return url;
  }
}
