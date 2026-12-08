import { useLongPress } from '@uidotdev/usehooks';
import { ChevronDown, ChevronUp, Circle, CircleDot, Pause } from 'lucide-preact';
import { useRef } from 'preact/hooks';
import { useHaptic } from 'use-haptic';

import { Button } from '@/components/ui/button';
import { type Connection, useSelectionEvents } from '@/hooks/use-selection-events';
import { type Channel, send } from '@/lib/api';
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

export function App() {
  const { selection, connection } = useSelectionEvents();
  const status = STATUS[connection];
  const lit = (channel: Channel) => selection === channel || selection === 'ALL';

  return (
    <div className="flex min-h-screen flex-col items-center justify-evenly gap-4 pt-4">
      {/* Live regions announce text changes, not attribute changes. */}
      <div role="status" className={cn('absolute top-0 h-4 w-72 rounded-b-full', status.className)}>
        <span className="sr-only">{status.label}</span>
      </div>

      {ACTIONS.map(({ command, label, icon, size }) => (
        <Button
          key={command}
          variant="outline"
          className={size}
          aria-label={label}
          onClick={() => void send({ command })}
        >
          {icon}
        </Button>
      ))}

      <div className="flex flex-row items-center justify-center gap-12">
        {BLINDS.map((channel) => (
          <Button
            key={channel}
            variant="ghost"
            className="size-12"
            aria-label={`Select ${channel}`}
            aria-pressed={lit(channel)}
            onClick={() => void send({ command: 'select', channel })}
          >
            <Circle className="size-6" fill={lit(channel) ? 'currentColor' : undefined} />
          </Button>
        ))}
      </div>

      <CycleButton />
    </div>
  );
}

/** Tap cycles the selection; a long press selects ALL. */
function CycleButton() {
  const { triggerHaptic: shortHaptic } = useHaptic(100);
  const { triggerHaptic: longHaptic } = useHaptic(200);
  // `useLongPress` never suppresses the click fired on release; without this
  // guard a long press selects ALL and the trailing click cycles off it again.
  const longPressedRef = useRef(false);
  const longPress = useLongPress(
    () => {
      longPressedRef.current = true;
      void send({ command: 'select', channel: 'ALL' });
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
    else void send({ command: 'select' });
  };

  return (
    <Button
      {...longPress}
      onClick={cycle}
      variant="outline"
      className="size-24"
      aria-label="Cycle selection (long press to select all)"
    >
      <CircleDot className="size-8" />
    </Button>
  );
}
