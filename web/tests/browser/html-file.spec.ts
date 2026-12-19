import { test, expect } from '@playwright/test';
import { createServer, type ViteDevServer } from 'vite';
import { fileURLToPath } from 'node:url';
let server: ViteDevServer;
let origin: string;
test.beforeAll(async () => {
  server = await createServer({ root: fileURLToPath(new URL('../../', import.meta.url)), logLevel: 'silent', server: { host: '127.0.0.1', port: 0 } });
  await server.listen();
  const address = server.httpServer!.address();
  if (!address || typeof address === 'string') throw Error('Missing port');
  origin = `http://127.0.0.1:${address.port}`;
});
test.afterAll(async () => { await server.close(); });

test('fullscreen preserves the running document, sandbox and keyboard navigation', async ({ page }) => {
  await page.goto(origin + '/tests/fixtures/html-file.html');
  const frame = page.locator('iframe');
  const content = page.frameLocator('iframe').frameLocator('iframe');
  await content.getByText('Run demo').click();
  const enter = page.getByRole('button', { name: 'Enter fullscreen' });
  await expect(enter).toBeVisible({ timeout: 2000 });
  await enter.click();
  const exit = page.getByRole('button', { name: 'Exit fullscreen' });
  await expect(exit).toBeVisible();
  await expect.poll(() => frame.boundingBox()).toEqual({ x: 0, y: 0, ...page.viewportSize() });
  await expect(frame).toHaveAttribute('sandbox', 'allow-scripts');
  await expect(content.locator('output')).toHaveText('Working');
  await expect.poll(() => content.locator('body').evaluate(el => el.ownerDocument.hasFocus())).toBe(true);
  await exit.click();
  await expect(enter).toBeFocused();
  await expect(content.locator('output')).toHaveText('Working');
  await page.getByRole('button', { name: 'Source', exact: true }).click();
  await expect(enter).toHaveCount(0);
});

test('Escape inside embedded HTML restores the inline preview if system fullscreen is unavailable', async ({ page }) => {
  await page.addInitScript(() => { Object.defineProperty(Element.prototype, 'requestFullscreen', { value: undefined }); });
  await page.goto(origin + '/tests/fixtures/html-file.html?inline');
  const frame = page.locator('iframe');
  const inner = page.frameLocator('iframe').frameLocator('iframe');
  const enter = page.getByRole('button', { name: 'Enter fullscreen' });
  await expect(enter).toBeVisible({ timeout: 2000 });
  await enter.click();
  await expect.poll(() => frame.boundingBox()).toEqual({ x: 0, y: 0, ...page.viewportSize() });
  await inner.getByText('Run demo').click();
  await page.keyboard.press('Escape');
  await expect(enter).toBeFocused();
  await expect(frame).toHaveCSS('height', '440px');
  await expect(inner.getByText('Done')).toBeVisible();
});

for (const alreadyFullscreen of [false, true]) {
  test(`desktop presentation restores the original window (fullscreen=${alreadyFullscreen})`, async ({ page }) => {
    const changes: boolean[] = [];
    await page.exposeFunction('recordWindowChange', (value: boolean) => { changes.push(value); });
    await page.addInitScript((initial) => {
      Object.assign(window, { __TAURI_INTERNALS__: {
        metadata: { currentWindow: { label: 'main' } },
        invoke: async (command: string, args: { value: boolean }) => {
          if (command === 'plugin:window|is_fullscreen') return initial;
          if (command === 'plugin:window|set_fullscreen') return Reflect.get(window, 'recordWindowChange')(args.value);
          throw Error(command);
        },
      } });
    }, alreadyFullscreen);
    await page.goto(origin + '/tests/fixtures/html-file.html');
    const enter = page.getByRole('button', { name: 'Enter fullscreen' });
    await enter.click();
    await expect.poll(() => page.locator('iframe').boundingBox()).toEqual({ x: 0, y: 0, ...page.viewportSize() });
    if (!alreadyFullscreen) await expect.poll(() => changes, { timeout: 1500 }).toEqual([true]);
    await page.getByRole('button', { name: 'Exit fullscreen' }).click();
    await expect(enter).toBeVisible();
    await expect.poll(() => changes).toEqual(alreadyFullscreen ? [] : [true, false]);
  });
}

test('HTML file loads local CSS and deferred scripts without leaking pre-sandbox requests', async ({ page }) => {
  const requests: string[] = [];
  page.on('request', request => { if (request.url().includes('/tracking')) requests.push(request.url()); });
  await page.goto(origin + '/tests/fixtures/html-file.html');
  const inner = page.frameLocator('iframe[title="Local HTML document"]').frameLocator('iframe');
  await expect(inner.getByRole('heading', { name: 'Real HTML file' })).toHaveCSS('color', 'rgb(220, 10, 20)');
  await inner.getByRole('button', { name: 'Run demo' }).click();
  await expect(inner.locator('output')).toHaveText('Working');
  expect(requests).toEqual([]);
  await expect(inner.locator('body')).toHaveClass('presentation');
  await expect(inner.getByText('Jump target', { exact: true })).not.toBeInViewport();
  await inner.getByRole('link', { name: 'Jump', exact: true }).click();
  await expect(inner.getByText('Jump target', { exact: true })).toBeInViewport();
  await page.getByRole('button', { name: 'Source', exact: true }).click();
  await expect(page.locator('pre')).toContainText('src="app.js"');
  await expect(page.locator('iframe')).toHaveCount(0);
  await page.getByRole('button', { name: 'Preview', exact: true }).click();
  await expect(inner.getByRole('heading')).toBeVisible();
});
