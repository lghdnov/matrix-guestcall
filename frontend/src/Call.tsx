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
  type DeviceMuteState,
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

// Waiting for the host's "Join call" button instead of showing Element Call's
// own lobby keeps the guest UI in control of when media capture starts.
// Preloading would call getUserMedia at mount without a user gesture; Chrome
// and Safari reject that with NotFoundError, blocking the guest from joining.
// Media capture must happen on the Join click instead, and preload would also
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

export interface CallProps {
  client: MatrixClient;
  join: JoinResponse;
}

export default function Call({ client, join }: CallProps) {
  const room = client.getRoom(join.room_id);
  const config = useMemo(() => elementCallConfig(join), [join]);
  const [ready, setReady] = useState(false);
  const [initFailed, setInitFailed] = useState(false);
  const [joined, setJoined] = useState(false);
  const [audioMuted, setAudioMuted] = useState(true);
  const [left, setLeft] = useState(false);
  const [pendingAction, setPendingAction] = useState<'join' | 'hang-up' | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const handleRef = useRef<ElementCallHandle>(null);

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
      notifyJoined: async () => {
        setJoined(true);
      },
      notifyHungUp: async () => {
        setJoined(false);
      },
      notifyDeviceMute: async (state: DeviceMuteState) => {
        setAudioMuted(!state.audio_enabled);
      },
      close: async () => {
        setLeft(true);
      },
    }),
    [],
  );

  async function handleJoin(): Promise<void> {
    const handle = handleRef.current;
    if (handle === null || pendingAction !== null) {
      return;
    }
    setPendingAction('join');
    setActionError(null);
    try {
      await handle.join({ audioInput: null, videoInput: null });
      setJoined(true);
    } catch {
      setActionError('Could not join the call.');
    } finally {
      setPendingAction(null);
    }
  }

  async function handleHangUp(): Promise<void> {
    const handle = handleRef.current;
    if (handle === null || pendingAction !== null) {
      return;
    }
    setPendingAction('hang-up');
    setActionError(null);
    try {
      await handle.hangUp();
    } catch {
      setActionError('Could not leave the call.');
    } finally {
      setPendingAction(null);
    }
  }

  async function handleToggleMute(): Promise<void> {
    const handle = handleRef.current;
    if (handle === null) {
      return;
    }
    setActionError(null);
    try {
      const state = await handle.setDeviceMute({ audio_enabled: audioMuted });
      setAudioMuted(!state.audio_enabled);
    } catch {
      setActionError('Could not change the microphone.');
    }
  }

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
      <div className="call-controls">
        <button
          type="button"
          onClick={() => void handleJoin()}
          disabled={joined || pendingAction !== null}
          data-testid="join-call-button"
        >
          Join call
        </button>
        <button
          type="button"
          onClick={() => void handleHangUp()}
          disabled={!joined || pendingAction !== null}
          data-testid="leave-call-button"
        >
          Leave call
        </button>
        <button
          type="button"
          onClick={() => void handleToggleMute()}
          disabled={!joined}
          data-testid="mute-call-button"
        >
          {audioMuted ? 'Unmute' : 'Mute'}
        </button>
      </div>
      {actionError === null ? null : <p role="alert">{actionError}</p>}
      <div className="call-stage">
        <CallErrorBoundary>
          <ElementCall
            ref={handleRef}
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
