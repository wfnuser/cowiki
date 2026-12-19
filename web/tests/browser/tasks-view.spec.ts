import { expect, test, type Page } from '@playwright/test';
import { createServer, type ViteDevServer } from 'vite';
import { fileURLToPath } from 'node:url';

let server: ViteDevServer;
let origin: string;
test.beforeAll(async () => {
  server = await createServer({ root: fileURLToPath(new URL('../../', import.meta.url)), logLevel: 'silent', server: { host: '127.0.0.1', port: 0 } });
  await server.listen();
  const address = server.httpServer!.address();
  if (!address || typeof address === 'string') throw new Error('Missing test port');
  origin = 'http://127.0.0.1:' + address.port;
});
test.afterAll(async () => { await server.close(); });

// One open task today, enough finished ones to overflow the window, and one open task far down the page.
const done = Array.from({ length: 40 }, (_, index) => `- [x] Finished task ${index + 1} ✅ 2026-11-2${index % 4}`).join('\n');
const TASKS = `---\ntype: Note\ntitle: Plan\n---\n\n# Plan\n\n- [ ] Write the report 📅 2026-11-24\n- TODO [#A] Ship Logseq fix\n  DEADLINE: <2026-11-24 Tue>\n${done}\n- [ ] Deep bottom task 📅 2026-11-24\n`;

async function desktop(page: Page, files = new Map([['Plan.md', TASKS]]), github?: { viewer: string; members: string[] }) {
  const space = { name: 'My Space', slug: 'personal', id: 'personal', visibility: 'private', role: 'owner', localPath: '/Users/me/cowiki/personal' };
  await page.clock.setFixedTime(new Date(2026, 10, 24, 15, 0));
  await page.route('**/*', (route) => route.request().url().startsWith(origin) ? route.continue() : route.abort());
  await page.exposeFunction('fixtureInvoke', async (cmd: string, args?: { pageSlug?: string; content?: string; expectedContent?: string; url?: string }) => {
    switch (cmd) {
      case 'local_list_spaces': return [space];
      case 'local_list_pages': return [...files.keys()].map((path) => {
        const slug = path.replace(/\.md$/i, '');
        return { slug, path, title: slug.split('/').at(-1) ?? slug, summary: '', branch: 'main', kind: 'page', children: [] };
      });
      case 'local_get_page': {
        const path = `${args?.pageSlug ?? ''}.md`;
        const body = files.get(path);
        if (body === undefined) throw new Error('No such file or directory (os error 2)');
        return { slug: args?.pageSlug ?? '', path, title: path, summary: '', branch: 'main', kind: 'page', children: [], body };
      }
      case 'local_write_page': {
        const path = `${args?.pageSlug ?? ''}.md`;
        if (args?.expectedContent !== undefined && files.get(path) !== args.expectedContent) throw new Error('Concurrent edit');
        files.set(path, args?.content ?? '');
        return null;
      }
      case 'local_github_task_members':
        if (!github) throw new Error('origin');
        return github;
      case 'local_read_space_config': return { features: { modules: { journal: true, tasks: true, flashcards: true }, journal: { format: 'YYYY-MM-DD', folder: 'journal', template: null } } };
      case 'local_list_task_sources': return [...files.entries()].map(([path, content]) => ({ path, content }));
      case 'local_list_card_sources': case 'local_recent_pages': case 'local_list_sources': case 'local_list_backlinks': return [];
      case 'local_list_page_comments': return { comments: [], snapshots: [] };
      case 'local_working_diff': case 'local_list_agent_changes': return [];
      case 'cloud_get_status': return { state: 'unlinked', conflicts: [], message: '', pullRequest: null, committed: false, cloudSpaceId: null, cloudBaseUrl: null };
      default: return null;
    }
  });
  await page.addInitScript(() => {
    Object.assign(window, { __TAURI_INTERNALS__: { invoke: (cmd: string, args: unknown) => Reflect.get(window, 'fixtureInvoke')(cmd, args) } });
    localStorage.setItem('cowiki.personal.preferences', JSON.stringify({ autoCheckpoint: false }));
  });
}

async function openTasks(page: Page) {
  await page.goto(origin);
  await page.getByRole('button', { name: /^Tasks\s*\d*$/ }).first().click();
}

async function setHandle(page: Page, handle: string) {
  await page.getByRole('button', { name: 'Task filters' }).click();
  await page.getByRole('textbox', { name: 'My handle' }).fill(handle);
  await page.getByRole('button', { name: 'Save handle' }).click();
  await page.keyboard.press('Escape');
}

test('two people exchange an undated assignment through Markdown alone', async ({ page, browser }) => {
  const files = new Map([['Meeting.md', '# Minutes\n- [ ] Review report [#42](https://github.com/org/repo/issues/42)\n- [ ] Other work\n']]);
  await desktop(page, files, { viewer: 'alice', members: ['alice', 'bob'] });
  await openTasks(page);
  await page.getByRole('tab', { name: /^No date/ }).click();
  await page.getByRole('button', { name: 'Assign Review report' }).click();
  await page.getByRole('button', { name: 'Load from GitHub' }).click();
  await page.getByRole('button', { name: '@bob', exact: true }).click();
  await expect(page.getByRole('button', { name: 'Assign Review report' })).toHaveText('@bob');
  expect(files.get('Meeting.md')).toContain('[assignee:: @bob] [assigned-by:: @alice]');
  expect(files.get('Meeting.md')).toContain('[#42](https://github.com/org/repo/issues/42)');
  await expect(page.getByRole('link', { name: '#42' })).toHaveAttribute('href', 'https://github.com/org/repo/issues/42');
  await page.getByRole('button', { name: 'Task filters' }).click();
  await page.getByRole('button', { name: 'Assigned by me' }).click();
  await expect(page.getByText('Other work')).toHaveCount(0);

  const bob = await browser.newPage();
  try {
    await desktop(bob, files);
    await openTasks(bob);
    await setHandle(bob, '@Bob');
    await bob.getByRole('button', { name: 'Task filters' }).click();
    await bob.getByRole('button', { name: 'My tasks' }).click();
    await expect(bob.getByRole('button', { name: 'Review report', exact: true })).toBeVisible();
    await expect(bob.getByText('Other work')).toHaveCount(0);
    await bob.getByRole('button', { name: 'Board', exact: true }).click();
    // Moving between columns replaces the control after the asynchronous page write.
    await bob.getByRole('checkbox', { name: 'Complete Review report' }).click();
    await expect(bob.getByRole('list', { name: 'Done' }).getByRole('checkbox', { name: 'Reopen Review report' })).toBeChecked();
    await expect.poll(() => files.get('Meeting.md')).toContain('- [x] Review report');
    await page.getByRole('button', { name: 'Refresh', exact: true }).click();
    await page.getByRole('tab', { name: /^Done/ }).click();
    await expect(page.getByRole('checkbox', { name: 'Reopen Review report' })).toBeChecked();
  } finally {
    await bob.close();
  }
});

test('manual assignment on quick add, reassign on board, then unassign on list', async ({ page }) => {
  const files = new Map<string, string>();
  await desktop(page, files);
  await openTasks(page);
  await setHandle(page, 'amy');
  await page.getByRole('textbox', { name: 'New task' }).fill('Draft agenda');
  await page.getByRole('button', { name: 'Assign new task' }).click();
  await page.getByRole('textbox', { name: 'Assignee' }).fill('@bob');
  await page.getByRole('button', { name: 'Assign', exact: true }).click();
  await page.getByRole('button', { name: 'Add', exact: true }).click();
  const owner = page.getByRole('button', { name: 'Assign Draft agenda' });
  await expect(owner).toHaveText('@bob');
  await page.getByRole('button', { name: 'Board', exact: true }).click();
  await owner.click();
  await page.getByRole('button', { name: '@amy', exact: true }).click();
  await expect(owner).toHaveText('@amy');
  await page.getByRole('button', { name: 'List', exact: true }).click();
  await owner.click();
  await page.getByRole('button', { name: 'Unassign', exact: true }).click();
  await expect(owner).toHaveText('');
  await page.getByRole('button', { name: 'Task filters' }).click();
  await page.getByRole('button', { name: 'Unassigned', exact: true }).click();
  await expect(page.getByText('Draft agenda', { exact: true })).toBeVisible();
  expect([...files.values()].join('')).not.toContain('[assignee::');
});

test('offline fallback remembers a local handle and refuses stale assignments', async ({ page }) => {
  const files = new Map([['Plan.md', '- [ ] Review 📅 2026-11-24']]);
  await desktop(page, files);
  await openTasks(page);
  const assign = page.getByRole('button', { name: 'Assign Review' });
  await assign.click();
  await page.getByRole('button', { name: 'Load from GitHub' }).click();
  await expect(page.getByRole('alert')).toContainText('Enter a handle');
  await page.getByRole('textbox', { name: 'My handle' }).fill('@dev');
  await page.getByRole('button', { name: 'Save handle' }).click();
  await expect(page.getByRole('button', { name: '@dev', exact: true })).toBeVisible();
  await page.reload();
  await page.getByRole('button', { name: /^Tasks\s*\d*$/ }).first().click();
  await assign.click();
  const updated = '- [ ] Review 📅 2026-11-24 [assignee:: @someone]';
  files.set('Plan.md', updated);
  await page.getByRole('button', { name: '@dev', exact: true }).click();
  await expect(page.getByRole('alert')).toContainText('changed');
  expect(files.get('Plan.md')).toBe(updated);
  await page.getByRole('button', { name: 'Refresh', exact: true }).click();
  await expect(assign).toHaveText('@someone');
});

test('a list growing past the window does not narrow the column', async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 600 });
  await desktop(page);
  await page.goto(origin);
  await page.getByRole('button', { name: /^Tasks\s*\d*$/ }).first().click();
  const tabs = page.getByRole('tablist').first();
  const width = async () => (await tabs.boundingBox())!.width;

  await expect(page.getByText('Write the report')).toBeVisible();
  const today = await width();
  await page.getByRole('tab', { name: /^Done/ }).click();
  await expect(page.getByText('Finished task 40')).toBeAttached();
  expect(await width()).toBe(today);
});

test('a task checkbox sits centred on the first line of its text', async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 600 });
  await desktop(page);
  await page.goto(origin);
  await page.getByRole('button', { name: /^Tasks\s*\d*$/ }).first().click();
  const row = page.locator('li:has(input[type=checkbox])', { hasText: 'Write the report' });
  await expect(row).toBeVisible();
  const offset = await row.evaluate((li) => {
    const box = li.querySelector('input')!.getBoundingClientRect();
    const text = li.querySelector('span')!;
    const line = parseFloat(getComputedStyle(text).lineHeight);
    return (box.top + box.height / 2) - (text.getBoundingClientRect().top + line / 2);
  });
  expect(Math.abs(offset)).toBeLessThanOrEqual(0.5);
});

test('every tab switches between list and board, and remembers it', async ({ page }) => {
  await page.setViewportSize({ width: 1200, height: 700 });
  await desktop(page);
  await page.goto(origin);
  await page.getByRole('button', { name: /^Tasks\s*\d*$/ }).first().click();
  await expect(page.getByText('Write the report')).toBeVisible();

  // Today starts as a list; as a board its open task is in To do.
  await expect(page.getByRole('list', { name: 'To do' })).toHaveCount(0);
  await page.getByRole('button', { name: 'Board', exact: true }).click();
  await expect(page.getByRole('list', { name: 'To do' }).getByText('Write the report')).toBeVisible();
  await expect(page.getByRole('list', { name: 'Doing' })).toBeVisible();

  // This week starts as a board and reads as a list by status too.
  await page.getByRole('tab', { name: /^This week/ }).click();
  await expect(page.getByRole('list', { name: 'Doing' })).toBeVisible();
  await page.getByRole('button', { name: 'List', exact: true }).click();
  await expect(page.getByRole('heading', { name: /^To do/ })).toBeVisible();
  await expect(page.getByRole('list', { name: 'Doing' })).toHaveCount(0);

  // Done is only a list.
  await page.getByRole('tab', { name: /^Done/ }).click();
  await expect(page.getByRole('group', { name: 'Layout' })).toHaveCount(0);

  // The choices survive a reload.
  await page.reload();
  await page.getByRole('button', { name: /^Tasks\s*\d*$/ }).first().click();
  await expect(page.getByRole('list', { name: 'To do' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Board', exact: true })).toHaveAttribute('aria-pressed', 'true');
});

test('adding a task on Upcoming defaults to tomorrow and appears in Upcoming', async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 700 });
  await desktop(page);
  await page.goto(origin);
  await page.getByRole('button', { name: /^Tasks\s*\d*$/ }).first().click();

  await page.getByRole('tab', { name: /^Upcoming/ }).click();
  await expect(page.getByRole('button', { name: 'Due date' })).toContainText('Tomorrow');
  await page.getByRole('textbox', { name: 'New task' }).fill('Book flight');
  await page.getByRole('button', { name: 'Add', exact: true }).click();
  await expect(page.getByText('Book flight')).toBeVisible();
  // Next quick-add in Upcoming keeps defaulting to Tomorrow.
  await expect(page.getByRole('button', { name: 'Due date' })).toContainText('Tomorrow');

  // No date hides Today-journal quick add until an undated inbox destination is decided.
  await page.getByRole('tab', { name: /^No date/ }).click();
  await expect(page.getByRole('textbox', { name: 'New task' })).toHaveCount(0);
});

test('board cards can return from Doing to To do and task text jumps to its line', async ({ page }) => {
  await page.setViewportSize({ width: 1200, height: 600 });
  await desktop(page);
  await page.goto(origin);
  await page.getByRole('button', { name: /^Tasks\s*\d*$/ }).first().click();
  await page.getByRole('button', { name: 'Board', exact: true }).click();

  const todoList = page.getByRole('list', { name: 'To do' });
  const doingList = page.getByRole('list', { name: 'Doing' });
  await expect(todoList.getByText('Write the report')).toBeVisible();

  // Start moves to Doing, and the symmetric return button moves it back to To do.
  await todoList.getByRole('button', { name: 'Start Write the report' }).click();
  await expect(doingList.getByText('Write the report')).toBeVisible();
  await doingList.getByRole('button', { name: 'Move Write the report back to To do' }).click();
  await expect(todoList.getByText('Write the report')).toBeVisible();

  // Clicking a task near the bottom of a long page opens that page scrolled to that line.
  await todoList.getByRole('button', { name: 'Deep bottom task', exact: true }).click();
  await expect(page.locator('article').getByText('Deep bottom task')).toBeInViewport();
});

test('Logseq tasks stay in Done after completing on the board and show high-priority mark', async ({ page }) => {
  await page.setViewportSize({ width: 1200, height: 700 });
  await desktop(page);
  await page.goto(origin);
  await page.getByRole('button', { name: /^Tasks\s*\d*$/ }).first().click();
  await page.getByRole('button', { name: 'Board', exact: true }).click();

  const todoList = page.getByRole('list', { name: 'To do' });
  const doneList = page.getByRole('list', { name: 'Done' });
  const todayTab = page.getByRole('tab', { name: /^Today/ });
  const weekTab = page.getByRole('tab', { name: /^This week/ });
  const card = todoList.getByRole('listitem').filter({ hasText: 'Ship Logseq fix' });
  await expect(card).toBeVisible();
  // High-priority indicator matches list rows.
  await expect(card.locator('[title="high priority"]')).toHaveText('!');
  // Both Today and This week tab badges count only open tasks (not Done).
  await expect(todayTab).toContainText('3');
  await expect(weekTab).toContainText('3');

  // Completing a Logseq task keeps it in Done on Today board AND This week board,
  // and decrements both open-work tab badges consistently.
  await card.getByRole('checkbox', { name: 'Complete Ship Logseq fix' }).click();
  await expect(doneList.getByText('Ship Logseq fix')).toBeVisible();
  await expect(todayTab).toContainText('2');
  await expect(weekTab).toContainText('2');

  await weekTab.click();
  await expect(page.getByRole('list', { name: 'Done' }).getByText('Ship Logseq fix')).toBeVisible();
});
