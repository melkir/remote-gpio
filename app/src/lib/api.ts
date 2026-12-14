export const CHANNELS = ['L1', 'L2', 'L3', 'L4', 'ALL'] as const;
export type Channel = (typeof CHANNELS)[number];

/** Mirrors the Rust `Request` enum: `POST /command` bodies, tagged by `command`. */
export type Request =
  | { command: 'up' | 'down' | 'stop' | 'select'; channel?: Channel }
  | { command: 'prog' | 'prog_long'; channel: Channel }
  | { command: 'target'; value: number; channel?: Channel };

export function isChannel(value: string): value is Channel {
  return (CHANNELS as readonly string[]).includes(value);
}

/** Cloudflare Access answers an expired session with a redirect or an HTML login page. */
export function isAccessChallenge(response: Response): boolean {
  return (
    response.status === 401 ||
    response.status === 403 ||
    response.type === 'opaqueredirect' ||
    response.redirected ||
    (response.headers.get('content-type') ?? '').includes('text/html')
  );
}

const RECOVERY_KEY = 'somfy.access.recovery.startedAt';

/** Drop the service worker and reload so Access can re-authenticate (at most once a minute). */
export async function recoverAccessSession(): Promise<void> {
  const now = Date.now();
  if (now - Number(sessionStorage.getItem(RECOVERY_KEY) ?? 0) < 60_000) return;
  sessionStorage.setItem(RECOVERY_KEY, String(now));
  const registrations = await navigator.serviceWorker?.getRegistrations().catch(() => []);
  await Promise.all((registrations ?? []).map((registration) => registration.unregister()));
  location.reload();
}

export async function send(request: Request): Promise<string | null> {
  try {
    const response = await fetch('/command', {
      method: 'POST',
      redirect: 'manual',
      signal: AbortSignal.timeout(15_000),
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(request),
    });
    if (isAccessChallenge(response)) {
      void recoverAccessSession();
      return 'Session expired. Sign in again.';
    }
    return response.ok ? null : 'Command failed';
  } catch {
    return 'No confirmation';
  }
}
