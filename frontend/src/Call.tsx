import '@fontsource/inter/400.css';
import '@fontsource/inter/500.css';
import '@fontsource/inter/600.css';
import '@fontsource/inter/700.css';
import '@fontsource/inconsolata/400.css';
import '@fontsource/inconsolata/700.css';
import '@vector-im/compound-design-tokens/assets/web/css/compound-design-tokens.css';
import '@vector-im/compound-web/dist/style.css';
import '@element-hq/element-call-component/style.css';

import {
  ElementCall,
  initializeElementCall,
} from '@element-hq/element-call-component';
import {
  configurationForIntent,
  UserIntent,
  type ConfigOptions,
  type ElementCallConfiguration,
  type ElementCallHandle,
  type ElementCallHostBridge,
} from '@element-hq/element-call-component/api';
import type { MatrixClient } from 'matrix-js-sdk';
import { useEffect, useMemo, useRef, useState } from 'react';

import { elementCallConfig } from './callConfig';
import { CallErrorBoundary } from './CallErrorBoundary';
import type { JoinResponse } from './join';

const CALL_INTENT = UserIntent.JoinExistingCall;

// Media capture is triggered by the entry form's Join click, which mounts this
// component and immediately joins the call. Preloading would call
// getUserMedia at mount without a user gesture; Chrome and Safari reject that
// with NotFoundError, blocking the guest from joining, and preload would also
// prevent mic-less guests from joining just to listen.
const CALL_CONFIG: ElementCallConfiguration = {
  ...configurationForIntent(CALL_INTENT),
  preload: false,
  skipLobby: true,
};

let initialization: Promise<void> | null = null;

function ensureInitialized(config: ConfigOptions): Promise<void> {
  if (initialization === null) {
    initialization = initializeElementCall(config).catch((error: unknown) => {
      initialization = null;
      throw error;
    });
  }
  return initialization;
}

/**
 * Warms the shared Element Call initialization while the entry form is shown.
 * `initializeElementCall` only loads polyfills, sets SDK config, and boots
 * i18next; it never requests media, so the guest's Join click stays the
 * gesture that starts capture.
 */
export function warmElementCall(join: JoinResponse): Promise<void> {
  return ensureInitialized(elementCallConfig(join));
}

export interface CallProps {
  client: MatrixClient;
  join: JoinResponse;
}

export default function Call({ client, join }: CallProps) {
  const room = client.getRoom(join.room_id);
  const config = useMemo(() => elementCallConfig(join), [join]);
  const [ready, setReady] = useState(false);
  const [initFailed, setInitFailed] = useState(false);
  const [left, setLeft] = useState(false);
  const [joinFailed, setJoinFailed] = useState(false);
  const [handle, setHandle] = useState<ElementCallHandle | null>(null);
  const joinStartedRef = useRef(false);

  useEffect(() => {
    let cancelled = false;
    ensureInitialized(config).then(
      () => {
        if (!cancelled) {
          setReady(true);
        }
      },
      () => {
        if (!cancelled) {
          setInitFailed(true);
        }
      },
    );
    return () => {
      cancelled = true;
    };
  }, [config]);

  const hostBridge = useMemo<ElementCallHostBridge>(
    () => ({
      close: async () => {
        setLeft(true);
      },
    }),
    [],
  );

  useEffect(() => {
    if (!ready || room === null || handle === null || joinStartedRef.current) {
      return;
    }
    joinStartedRef.current = true;
    void handle.join({ audioInput: null, videoInput: null }).catch(() => {
      setJoinFailed(true);
    });
  }, [ready, room, handle]);

  if (initFailed) {
    return (
      <section role="alert">
        <p>Something went wrong</p>
      </section>
    );
  }

  if (!ready) {
    return <p role="status">Preparing the call…</p>;
  }

  if (room === null) {
    return <p role="status">Connecting to the call…</p>;
  }

  if (left) {
    return (
      <section data-testid="call-ended">
        <p role="status">You left the call.</p>
      </section>
    );
  }

  return (
    <section className="call" data-testid="call-panel">
      {joinFailed ? <p role="alert">Could not join the call.</p> : null}
      <div className="call-stage">
        <CallErrorBoundary>
          <ElementCall
            ref={setHandle}
            client={client}
            room={room}
            intent={CALL_INTENT}
            config={CALL_CONFIG}
            hostBridge={hostBridge}
          />
        </CallErrorBoundary>
      </div>
    </section>
  );
}
