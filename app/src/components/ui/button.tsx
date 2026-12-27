import type { ComponentProps } from 'preact';

import { cn } from '@/lib/utils';

const VARIANTS = {
  outline:
    'border bg-background shadow-xs hover:bg-accent hover:text-accent-foreground dark:border-input dark:bg-input/30 dark:hover:bg-input/50',
  ghost: 'hover:bg-accent hover:text-accent-foreground dark:hover:bg-accent/50',
} as const;

type Props = ComponentProps<'button'> & { variant: keyof typeof VARIANTS };

export function Button({ variant, className, ...props }: Props) {
  return (
    <button
      type="button"
      className={cn(
        'inline-flex shrink-0 touch-manipulation items-center justify-center rounded-full outline-none select-none transition-all focus-visible:ring-[3px] focus-visible:ring-ring active:scale-95 disabled:pointer-events-none disabled:opacity-50 [&_svg]:pointer-events-none [&_svg]:shrink-0',
        VARIANTS[variant],
        className,
      )}
      {...props}
    />
  );
}
