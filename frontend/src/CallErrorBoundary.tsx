import { logger } from 'matrix-js-sdk/lib/logger';
import { Component, type ErrorInfo, type ReactNode } from 'react';

interface CallErrorBoundaryProps {
  children: ReactNode;
}

interface CallErrorBoundaryState {
  readonly hasError: boolean;
}

/**
 * Keeps a render-time failure inside the experimental Element Call component
 * from unmounting the guest app: the join flow, controls and error UI stay
 * usable around the fallback.
 */
export class CallErrorBoundary extends Component<
  CallErrorBoundaryProps,
  CallErrorBoundaryState
> {
  override state: CallErrorBoundaryState = { hasError: false };

  static getDerivedStateFromError(): CallErrorBoundaryState {
    return { hasError: true };
  }

  override componentDidCatch(error: Error, info: ErrorInfo): void {
    logger.error(
      'element_call_render_failed',
      error instanceof Error ? `${error.name}: ${error.message}` : 'unknown error',
      info.componentStack ?? '',
    );
  }

  override render(): ReactNode {
    if (this.state.hasError) {
      return (
        <section role="alert" data-testid="call-error">
          <p>The call component failed to load. Please reload the page.</p>
        </section>
      );
    }
    return this.props.children;
  }
}
