import type { ReactElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const { loggerError } = vi.hoisted(() => ({ loggerError: vi.fn() }));

vi.mock('matrix-js-sdk/lib/logger', () => ({
  logger: { error: loggerError },
}));

import { CallErrorBoundary } from './CallErrorBoundary';

beforeEach(() => {
  loggerError.mockClear();
});

describe('CallErrorBoundary', () => {
  it('should_render_children_before_an_error', () => {
    const boundary = new CallErrorBoundary({ children: 'call content' });

    expect(boundary.render()).toBe('call content');
  });

  it('should_derive_error_state_from_a_render_error', () => {
    expect(CallErrorBoundary.getDerivedStateFromError()).toEqual({ hasError: true });
  });

  it('should_render_reload_fallback_after_an_error', () => {
    const boundary = new CallErrorBoundary({ children: 'call content' });
    boundary.state = CallErrorBoundary.getDerivedStateFromError();

    const html = renderToStaticMarkup(boundary.render() as ReactElement);

    expect(html).toContain('The call component failed to load. Please reload the page.');
  });

  it('should_log_caught_error_with_marker_and_no_secrets', () => {
    const boundary = new CallErrorBoundary({ children: 'call content' });

    boundary.componentDidCatch(new Error('render failed'), {
      componentStack: '\n at ElementCall',
    });

    expect(loggerError).toHaveBeenCalledWith(
      'element_call_render_failed',
      'Error: render failed',
      '\n at ElementCall',
    );
  });
});
