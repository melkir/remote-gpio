import { useEffect, useState } from 'preact/hooks';

import { type Channel, isChannel, recoverAccessSession } from '@/lib/api';

export type Connection = 'connecting' | 'open' | 'closed';

/** Treat the stream as down once it has been reconnecting this long. */
const DOWN_AFTER_MS = 30_000;

/** Live selection from `GET /events`; the server sends the current value on connect. */
export function useSelectionEvents() {
  const [selection, setSelection] = useState<Channel | null>(null);
  const [connection, setConnection] = useState<Connection>('connecting');

  useEffect(() => {
    const events = new EventSource('/events');
    let downTimer: ReturnType<typeof setTimeout> | undefined;
    const down = () => {
      setConnection('closed');
      void recoverAccessSession();
    };

    events.addEventListener('open', () => {
      clearTimeout(downTimer);
      downTimer = undefined;
      setConnection('open');
    });
    events.addEventListener('selection', (event: MessageEvent<string>) => {
      const channel = event.data.trim();
      if (isChannel(channel)) setSelection(channel);
    });
    events.addEventListener('error', () => {
      if (events.readyState === EventSource.CLOSED) return down();
      setConnection('connecting');
      downTimer ??= setTimeout(down, DOWN_AFTER_MS);
    });

    return () => {
      clearTimeout(downTimer);
      events.close();
    };
  }, []);

  return { selection, connection };
}
