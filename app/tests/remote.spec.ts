import { expect, test, type Page } from '@playwright/test';

async function select(page: Page, channel: string) {
  await page.evaluate((data) => {
    window.dispatchEvent(new MessageEvent('test-selection', { data }));
  }, channel);
}

test.beforeEach(async ({ page }) => {
  await page.addInitScript(() => {
    class Events extends EventTarget {
      static CLOSED = 2;
      readyState = 0;
      constructor() {
        super();
        for (const name of ['selection', 'open', 'error']) {
          window.addEventListener(`test-${name}`, (event) =>
            this.dispatchEvent(new MessageEvent(name, { data: (event as MessageEvent).data })),
          );
        }
        window.addEventListener('test-closed', () => {
          this.readyState = Events.CLOSED;
          this.dispatchEvent(new Event('error'));
        });
        queueMicrotask(() => this.dispatchEvent(new Event('open')));
      }
      close() {}
    }
    Object.defineProperty(window, 'EventSource', { value: Events });
  });
  await page.route('**/command', (route) => route.fulfill({ status: 200 }));
  await page.goto('/');
  await expect(page.getByText('Connected to blinds')).toBeAttached();
});

test('movement uses the displayed channel and Stop stays available while sending', async ({
  page,
}) => {
  const up = page.getByRole('button', { name: 'Move up' });
  await expect(up).toBeDisabled();
  await select(page, 'L2');
  const commands: unknown[] = [];
  let resolve: () => void = () => {};
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  await page.route('**/command', async (route) => {
    const body = route.request().postDataJSON();
    commands.push(body);
    if (body.command === 'up') await promise;
    await route.fulfill({ status: 200 });
  });
  await up.click();
  await expect(page.getByRole('status')).toHaveClass(/bg-loading/);
  await select(page, 'ALL');
  await page.getByRole('button', { name: 'Stop' }).click();
  await expect
    .poll(() => commands)
    .toEqual([
      { command: 'up', channel: 'L2' },
      { command: 'stop', channel: 'ALL' },
    ]);
  resolve();
  await expect(page.getByRole('status')).toHaveClass(/bg-green-900/);
});

test('reports server and network failures separately', async ({ page }) => {
  await page.clock.install();
  await select(page, 'L1');
  await page.route('**/command', (route) =>
    route.fulfill({ status: 500, contentType: 'text/plain' }),
  );
  await page.getByRole('button', { name: 'Move down' }).click();
  await expect(page.getByRole('status')).toContainText('Command failed · down L1');
  await expect(page.getByRole('status')).toHaveClass(/bg-red-900/);
  await expect(page.getByRole('status').locator('span')).toHaveClass('sr-only');
  await expect(page.getByRole('alert')).toHaveCount(0);
  await page.clock.fastForward(2100);
  await expect(page.getByRole('status')).toHaveClass(/bg-green-900/);
  await page.route('**/command', (route) => route.abort());
  await page.getByRole('button', { name: 'Select L3' }).click();
  await expect(page.getByRole('status')).toContainText('No confirmation · select L3');
});

test('reconnects and displays the new selection', async ({ page }) => {
  await select(page, 'L2');
  await page.clock.install();
  await page.evaluate(() => window.dispatchEvent(new Event('test-error')));
  await expect(page.getByRole('status')).toHaveClass(/bg-loading/);
  await page.clock.fastForward(60_000);
  await expect(page.getByRole('status')).toHaveCSS('animation-iteration-count', 'infinite');
  await page.evaluate(() => window.dispatchEvent(new Event('test-open')));
  await select(page, 'L4');
  await expect(page.getByRole('button', { name: 'Select L4' })).toHaveAttribute(
    'aria-pressed',
    'true',
  );
  await expect(page.getByRole('status')).toHaveClass(/bg-green-900/);
});

test('long press selects all without a trailing cycle', async ({ page }) => {
  const commands: unknown[] = [];
  await page.route('**/command', (route) => {
    commands.push(route.request().postDataJSON());
    return route.fulfill({ status: 200 });
  });
  const cycle = page.getByRole('button', { name: /Cycle selection/ });
  await cycle.click({ delay: 650 });
  await cycle.click();
  await expect
    .poll(() => commands)
    .toEqual([{ command: 'select', channel: 'ALL' }, { command: 'select' }]);
});

test('an expired session reloads once and explains a repeated challenge', async ({ page }) => {
  await page.route('**/command', (route) => route.fulfill({ status: 403 }));
  const button = page.getByRole('button', { name: 'Select L1' });
  await Promise.all([
    page.waitForEvent('framenavigated', (frame) => frame === page.mainFrame()),
    button.click(),
  ]);
  await button.click();
  await expect(page.getByRole('status')).toContainText('Session expired');
});

test('a closed stream stays red even after a successful command', async ({ page }) => {
  await page.clock.install();
  await page.route('**/channel', (route) =>
    route.fulfill({ contentType: 'text/plain', body: 'L1' }),
  );
  await page.evaluate(() => window.dispatchEvent(new Event('test-closed')));
  await expect(page.getByRole('status')).toHaveClass(/bg-red-900/);
  await page.getByRole('button', { name: 'Select L2' }).click();
  await page.clock.fastForward(60_000);
  await expect(page.getByRole('status')).toHaveClass(/bg-red-900/);
});
