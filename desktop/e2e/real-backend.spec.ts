import { execFileSync } from 'node:child_process';
import { constants, existsSync } from 'node:fs';
import { access } from 'node:fs/promises';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { _electron, expect, test as base, type ElectronApplication, type Page } from '@playwright/test';
import { modelName, turns } from './mock-openai.mjs';
import { createRealFixture, memoryTitle, releaseBinary, releaseMissing, running, taskId, taskPrompt } from './real-fixture.mjs';

type Fixture = Awaited<ReturnType<typeof createRealFixture>>;
type Theme = 'light' | 'dark';
const desktop = fileURLToPath(new URL('../', import.meta.url));
const bundle = join(desktop, 'release', process.arch === 'x64' ? 'mac' : `mac-${process.arch}`, 'Cortana.app');
const packagedBackend = join(bundle, 'Contents/Resources/bin/cortana');
const plaintextReply = turns.firstDelta + turns.lastDelta;
const nav = (page: Page, name: string) => page.getByRole('navigation', { name: '主导航' }).getByRole('button', { name, exact: true });
const composer = (page: Page) => page.getByRole('textbox', { name: '消息', exact: true });
const tray = (page: Page) => page.getByRole('complementary', { name: '待确认托盘' });
const inline = (page: Page) => page.locator('.chat-scroll');

function processTree(pid: number) {
  const tree = [pid];
  try {
    const rows = execFileSync('/bin/ps', ['-ax', '-o', 'pid=', '-o', 'ppid='], { encoding: 'utf8', timeout: 2000 })
      .trim().split('\n').map((row) => row.trim().split(/\s+/).map(Number));
    for (const parent of tree) {
      for (const [child, ppid] of rows) if (ppid === parent && child !== parent) tree.push(child);
    }
  } catch (error) {
    // Some runners allow checking known PIDs but prevent listing all processes.
    if (!['EACCES', 'EPERM'].includes((error as NodeJS.ErrnoException).code ?? '')) throw error;
  }
  return tree;
}

type Session = { app: ElectronApplication; page: Page; fixture: Fixture; pids: Set<number> };
const test = base.extend<{ launch: (packaged?: boolean) => Promise<Session> }>({
  launch: async ({}, use, info) => {
    let fixture: Fixture | undefined;
    let app: ElectronApplication | undefined;
    let page: Page | undefined;
    const pids = new Set<number>();
    const errors: string[] = [];
    try {
      await use(async (packaged = false) => {
        fixture = await createRealFixture();
        app = await _electron.launch({
          executablePath: packaged ? join(bundle, 'Contents/MacOS/Cortana') : undefined,
          args: packaged ? [] : [desktop],
          cwd: desktop,
          chromiumSandbox: true,
          timeout: 15_000,
          env: {
            ...fixture.env,
            CORTANA_DESKTOP_E2E: '1',
            CORTANA_DESKTOP_USER_DATA: join(fixture.root, 'electron'),
            ...(packaged ? {} : { CORTANA_BIN: releaseBinary }),
          },
        });
        app.context().on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
        app.context().on('weberror', (error) => errors.push(error.error().message));
        page = await app.firstWindow();
        expect(await app.evaluate(({ BrowserWindow }) => {
          const window = BrowserWindow.getAllWindows()[0];
          return { visible: window.isVisible(), focused: window.isFocused() };
        })).toEqual({ visible: false, focused: false });
        await expect(composer(page)).toBeEnabled();
        // Exercise a full renderer startup with the listeners already installed.
        await page.reload();
        await expect(composer(page)).toBeEnabled();
        return { app, page, fixture, pids };
      });
      if (page && fixture && info.status === info.expectedStatus) {
        await expect(page.getByRole('alert')).toHaveCount(0);
        expect(errors).toEqual([]);
        expect(fixture.mock.requests).not.toContain('invalid');
      }
    } finally {
      try {
        if (app) {
          try {
            const reported = await page?.evaluate(async () => (await window.cortana.snapshot()).backend.pid).catch(() => null);
            if (reported) pids.add(reported);
            for (const owned of processTree(app.process().pid!)) pids.add(owned);
          } finally {
            await app.close();
          }
          await expect.poll(() => [...pids].filter(running), { message: 'test processes still alive after Electron quit' }).toEqual([]);
        }
      } finally {
        if (fixture) {
          await fixture.close();
          await expect(access(fixture.root)).rejects.toMatchObject({ code: 'ENOENT' });
        }
      }
    }
  },
});

async function readyInSettings(page: Page, fixture: Fixture) {
  await nav(page, '设置').click();
  await expect(page.getByText('已连接', { exact: true })).toBeVisible();
  await expect(page.getByText(modelName, { exact: true })).toBeVisible();
  await expect(page.getByText(fixture.config, { exact: true })).toBeVisible();
  await expect(page.getByText(fixture.data, { exact: true })).toBeVisible();
  const pid = page.getByText(/^PID \d+$/);
  await expect(pid).toBeVisible();
  return Number((await pid.textContent())!.slice(4));
}

async function send(page: Page, text: string) {
  await composer(page).fill(text);
  await composer(page).press('Enter');
}

async function appearance(page: Page, theme: Theme) {
  await nav(page, '设置').click();
  await page.getByRole('combobox', { name: '外观' }).selectOption(theme);
  await expect(page.locator('html')).toHaveAttribute('data-theme', theme);
}

async function screenshot(page: Page, theme: Theme, view: string) {
  await expect(page.locator('html')).toHaveAttribute('data-theme', theme);
  await page.evaluate(async () => {
    await document.fonts.ready;
    if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
  });
  await page.screenshot({ path: join(desktop, 'test-results/real', theme, `${view}.png`), animations: 'disabled' });
}

async function readTranscript(page: Page) {
  const sources = page.getByRole('complementary', { name: '记录来源' });
  await expect(sources.getByRole('button', { name: /^桌面/ })).toBeVisible();
  await page.getByRole('textbox', { name: '搜索记录' }).fill(turns.keyword);
  await page.getByRole('button', { name: '搜索', exact: true }).click();
  const results = page.getByRole('region', { name: '搜索结果' });
  await expect(results.locator('mark').first()).toHaveText(turns.keyword);
  await results.getByRole('button').filter({ hasText: plaintextReply }).click();
  await expect(page.getByRole('region', { name: '记录内容' }).locator('.highlight-entry')).toContainText(plaintextReply);
}

test('uses the real release backend from conversation through restart', async ({ launch }) => {
  if (!existsSync(releaseBinary)) {
    console.log(releaseMissing);
    test.skip(true, releaseMissing);
  }
  test.setTimeout(90_000);
  const { page, fixture, pids } = await launch();
  const firstPid = await readyInSettings(page, fixture);
  pids.add(firstPid);
  expect(running(firstPid)).toBe(true);
  await appearance(page, 'light');
  await nav(page, '对话').click();
  const stop = page.getByRole('button', { name: '停止', exact: true });

  await send(page, turns.plain);
  await expect(inline(page).getByText(turns.firstDelta, { exact: true })).toBeVisible();
  await expect(stop).toBeVisible();
  fixture.mock.releasePlain();
  await expect(inline(page).getByText(plaintextReply, { exact: true })).toBeVisible();
  await expect(stop).toHaveCount(0);
  await page.getByText('思考过程', { exact: true }).click();
  await expect(page.getByText(turns.reasoning, { exact: true })).toBeVisible();

  await send(page, turns.allow);
  await expect(tray(page).getByText('Shell 命令请求', { exact: true })).toBeVisible();
  await expect(tray(page).getByText(turns.command, { exact: true })).toBeVisible();
  await expect(inline(page).getByText('等待确认 · 见下方', { exact: true })).toBeVisible();
  await expect(inline(page).getByText('Shell 命令请求', { exact: true })).toHaveCount(0);
  await expect(page.getByRole('button', { name: '允许', exact: true })).toHaveCount(1);
  await expect(nav(page, '对话').locator('.nav-badge')).toHaveText('1');
  await screenshot(page, 'light', 'chat-prompt');
  await tray(page).getByRole('button', { name: '允许', exact: true }).click();
  await expect(tray(page)).toHaveCount(0);
  await expect(inline(page).getByText('已处理', { exact: true })).toBeVisible();
  await expect(inline(page).getByText('已允许', { exact: true })).toBeVisible();
  await expect(inline(page).getByText(`命令输出：${turns.commandOutput}`, { exact: true })).toBeVisible();
  await expect(stop).toHaveCount(0);

  await appearance(page, 'dark');
  await nav(page, '对话').click();
  await send(page, turns.deny);
  await expect(tray(page).getByText('Shell 命令请求', { exact: true })).toBeVisible();
  await page.reload();
  await expect(tray(page).getByRole('button', { name: '拒绝', exact: true })).toBeVisible();
  await expect(inline(page).getByText('等待确认 · 见下方', { exact: true })).toBeVisible();
  const answer = tray(page).getByRole('textbox');
  await expect(answer).toHaveCount(1);
  await screenshot(page, 'dark', 'chat-prompt');
  await answer.fill(turns.denial);
  await answer.dispatchEvent('compositionstart');
  await answer.press('Enter');
  await expect(answer).toHaveValue(turns.denial);
  await answer.dispatchEvent('compositionend');
  await answer.press('Enter');
  await expect(tray(page)).toHaveCount(0);
  await expect(inline(page).getByText(`已拒绝：${turns.denial}`, { exact: true })).toBeVisible();
  await expect(inline(page).getByText(`命令未执行：${turns.denial}`, { exact: true })).toBeVisible();
  await expect(stop).toHaveCount(0);

  await send(page, turns.slow);
  await expect(inline(page).getByText(turns.slowDelta, { exact: true })).toBeVisible();
  await send(page, turns.queued);
  await expect(page.getByText('1 条排队中', { exact: true })).toBeVisible();
  await stop.click();
  await expect(inline(page).getByText('已停止', { exact: true })).toBeVisible();
  await expect(inline(page).getByText(turns.queuedReply, { exact: true })).toBeVisible();
  await expect(stop).toHaveCount(0);

  const views = [
    ['chat', '对话', turns.queuedReply],
    ['tasks', '任务', taskPrompt],
    ['claude', 'Claude Code', 'Claude Code 尚未启用'],
    ['memory', '记忆', memoryTitle],
    ['records', '记录', plaintextReply],
    ['mcp', 'MCP', 'MCP 尚未启用'],
    ['settings', '设置', modelName],
  ] as const;
  for (const theme of ['light', 'dark'] as const) {
    await appearance(page, theme);
    for (const [id, label, sample] of views) {
      await nav(page, label).click();
      await expect(page.getByRole('heading', { name: label, exact: true })).toBeVisible();
      if (id === 'records') await readTranscript(page);
      // A task card repeats its prompt inside the collapsed details, so check the first, visible copy.
      else await expect(page.getByText(sample, { exact: id !== 'claude' && id !== 'mcp' }).first()).toBeVisible();
      if (id === 'tasks') {
        const card = page.getByRole('article').filter({ has: page.getByRole('heading', { name: `任务 #${taskId}`, exact: true }) });
        await expect(card.getByText('终端', { exact: true })).toBeVisible();
        await expect(card.getByText('每天', { exact: true })).toBeVisible();
        await expect(card.getByRole('button', { name: '取消任务', exact: true })).toHaveCount(0);
      }
      await screenshot(page, theme, id);
    }
  }

  await page.getByRole('button', { name: '重启后端', exact: true }).click();
  await expect(page.getByText(`PID ${firstPid}`, { exact: true })).toHaveCount(0);
  const secondPid = await readyInSettings(page, fixture);
  pids.add(secondPid);
  expect(secondPid).not.toBe(firstPid);
  expect(running(secondPid)).toBe(true);
  await expect.poll(() => running(firstPid)).toBe(false);
  await nav(page, '对话').click();
  await expect(inline(page).getByText(turns.queuedReply, { exact: true })).toBeVisible();
});

test('starts the packaged app with its bundled backend @package', async ({ launch }) => {
  test.skip(process.platform !== 'darwin', 'The packaged app is built for macOS');
  await expect(access(packagedBackend, constants.X_OK), 'Run npm run package first').resolves.toBeUndefined();
  const { app, page, fixture, pids } = await launch(true);
  expect(await app.evaluate(({ app: electronApp }) => ({
    packaged: electronApp.isPackaged, override: process.env.CORTANA_BIN ?? null,
  }))).toEqual({ packaged: true, override: null });
  const pid = await readyInSettings(page, fixture);
  pids.add(pid);
  expect(running(pid)).toBe(true);
});
