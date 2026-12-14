import { useEffect, useState } from 'preact/hooks';

import { type Channel, isChannel, isAccessChallenge, recoverAccessSession } from '@/lib/api';

export type Connection = 'connecting' | 'open' | 'closed';

// EventSource hides the HTTP status. Only reload for a confirmed Access challenge.
async function checkSession() {
  const response = await fetch('/channel', {
    redirect: 'manual',
    cache: 'no-store',
    signal: AbortSignal.timeout(5000),
  }).catch(() => null);
  if (response && isAccessChallenge(response)) await recoverAccessSession();
}

/** Live selection from `GET /events`; the server sends the current value on connect. */
export function useSelectionEvents() {
  const [selection, setSelection] = useState<Channel | null>(null);
  const [connection, setConnection] = useState<Connection>('connecting');

  useEffect(() => {
    let events: EventSource;
    let retry: ReturnType<typeof setTimeout> | undefined;
    function connect() {
      setConnection('connecting');
      events = new EventSource('/events');
      events.addEventListener('open', () => setConnection('open'));
      events.addEventListener('selection', (event: MessageEvent<string>) => {
        const channel = event.data.trim();
        if (isChannel(channel)) setSelection(channel);
      });
      events.addEventListener('error', () => {
        const closed = events.readyState === EventSource.CLOSED;
        setConnection(closed ? 'closed' : 'connecting');
        if (closed) {
          events.close();
          void checkSession();
          retry = setTimeout(connect, 10_000);
        }
      });
    }
    connect();
    return () => {
      clearTimeout(retry);
      events.close();
    };
  }, []);

  return { selection, setSelection, connection };
}
