# Frontend

Preact + Vite + Tailwind PWA for RemoteGPIO.

See the [main README](../README.md) for project documentation.

## Commands

```bash
bun run dev      # Development server (port 5173)
bun run build    # Production build to dist/
bun run preview  # Preview production build
```

## Browser tests

Run `bunx playwright install chromium --only-shell` once, then `bun run test:e2e`.
The suite builds the PWA and runs Chromium against a local preview with simulated
selection events and command responses. It requires no Raspberry Pi.
