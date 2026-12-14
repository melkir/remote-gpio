import { defineConfig } from '@playwright/test';

const baseURL = 'http://127.0.0.1:5198';
export default defineConfig({
  testDir: './tests',
  use: { baseURL, viewport: { width: 375, height: 667 }, serviceWorkers: 'block' },
  webServer: { command: 'bun run preview --host 127.0.0.1 --port 5198 --strictPort', url: baseURL },
});
