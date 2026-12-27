import { useLongPress } from '@uidotdev/usehooks';
import { ChevronDown, ChevronUp, Circle, CircleDot, Pause } from 'lucide-preact';
import { useEffect, useRef, useState } from 'preact/hooks';
import { useHaptic } from 'use-haptic';

import { Button } from '@/components/ui/button';
import { type Connection, useSelectionEvents } from '@/hooks/use-selection-events';
import { CHANNELS, type Channel, type Request, send } from '@/lib/api';
import { cn } from '@/lib/utils';

const ACTIONS = [
  { command: 'up', label: 'Move up', icon: <ChevronUp className="size-8" />, size: 'size-24' },
  { command: 'stop', label: 'Stop', icon: <Pause className="size-10" />, size: 'size-28' },
  {
    command: 'down',
    label: 'Move down',
    icon: <ChevronDown className="size-8" />,
    size: 'size-24',
  },
] as const;

const BLINDS = ['L1', 'L2', 'L3', 'L4'] as const;

const STATUS: Record<Connection, { className: string; label: string }> = {
  connecting: { className: 'bg-loading', label: 'Connecting to blinds' },
  open: { className: 'bg-green-900', label: 'Connected to blinds' },
  closed: { className: 'bg-red-900', label: 'Disconnected from blinds' },
};

function useCommands() {
  const [pending, setPending] = useState(0);
  const [failure, setFailure] = useState<string | null>(null);
  const timerRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  useEffect(() => () => clearTimeout(timerRef.current), []);

  async function submit(request: Request) {
    setFailure(null);
    setPending((count) => count + 1);
    const error = await send(request);
    setPending((count) => count - 1);
    if (error) {
      clearTimeout(timerRef.current);
      const action = [request.command, request.channel].filter(Boolean).join(' ');
      setFailure(`${error} · ${action}`);
      timerRef.current = setTimeout(() => setFailure(null), 2000);
    }
  }

  return { submit, pending, failure };
}

export function App() {
  const { selection, setSelection, connection } = useSelectionEvents();
  const { submit, pending, failure } = useCommands();
  const status =
    STATUS[connection === 'closed' || failure ? 'closed' : pending ? 'connecting' : connection];
  const announcement = failure ?? (pending ? 'Sending command' : STATUS[connection].label);

  // Movement commands explicitly target the local choice, even if SSE is delayed.
  function select(channel?: Channel) {
    const target =
      channel ?? (selection && CHANNELS[(CHANNELS.indexOf(selection) + 1) % CHANNELS.length]);
    if (target) setSelection(target);
    void submit(target ? { command: 'select', channel: target } : { command: 'select' });
  }
  const lit = (channel: Channel) => selection === channel || selection === 'ALL';

  return (
    <div className="flex min-h-dvh flex-col items-center justify-evenly gap-4 pt-4 short:flex-row short:flex-wrap short:justify-center short:gap-x-12">
      {/* Live regions announce text changes, not attribute changes. */}
      <div role="status" className={cn('absolute top-0 h-4 w-72 rounded-b-full', status.className)}>
        <span className="sr-only">{announcement}</span>
      </div>

      {ACTIONS.map(({ command, label, icon, size }) => (
        <Button
          key={command}
          variant="outline"
          className={size}
          aria-label={label}
          disabled={!selection && command !== 'stop'}
          onClick={() =>
            void submit(selection ? { command, channel: selection } : { command: 'stop' })
          }
        >
          {icon}
        </Button>
      ))}

      <div className="flex w-full max-w-84 items-center justify-between px-3 short:max-w-none short:justify-center short:gap-12">
        {BLINDS.map((channel) => (
          <Button
            key={channel}
            variant="ghost"
            className="size-12"
            aria-label={`Select ${channel}`}
            aria-pressed={lit(channel)}
            onClick={() => select(channel)}
          >
            <Circle className="size-6" fill={lit(channel) ? 'currentColor' : undefined} />
          </Button>
        ))}
      </div>

      <CycleButton select={select} />
    </div>
  );
}

/** Tap cycles the selection; a long press selects ALL. */
function CycleButton({ select }: { select: (channel?: Channel) => void }) {
  const { triggerHaptic: shortHaptic } = useHaptic(100);
  const { triggerHaptic: longHaptic } = useHaptic(200);
  // `useLongPress` never suppresses the click fired on release; without this
  // guard a long press selects ALL and the trailing click cycles off it again.
  const longPressedRef = useRef(false);
  const longPress = useLongPress(
    () => {
      longPressedRef.current = true;
      select('ALL');
    },
    {
      threshold: 500,
      onStart: () => {
        longPressedRef.current = false;
        shortHaptic();
      },
      onFinish: () => longHaptic(),
    },
  );
  const cycle = () => {
    if (longPressedRef.current) longPressedRef.current = false;
    else select();
  };

  return (
    <Button
      {...longPress}
      // The hook ignores `touchcancel`: a scroll starting here would select ALL.
      onTouchCancel={longPress.onTouchEnd}
      onClick={cycle}
      variant="outline"
      className="size-24"
      aria-label="Cycle selection (long press to select all)"
    >
      <CircleDot className="size-8" />
    </Button>
  );
}
