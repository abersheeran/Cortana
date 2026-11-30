import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { constants, existsSync } from 'node:fs';
import { access, readFile, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { _electron, expect, test as base, type ElectronApplication, type Page } from '@playwright/test';
import { modelName, turns } from './mock-openai.mjs';
import { botUsername, ownerId } from './mock-telegram.mjs';
import { createRealFixture, memoryTitle, releaseBinary, releaseMissing, running, taskId, taskPrompt } from './real-fixture.mjs';

type Fixture = Awaited<ReturnType<typeof createRealFixture>>;
type Theme = 'light' | 'dark';
const desktop = fileURLToPath(new URL('../', import.meta.url));
const bundle = process.env.CORTANA_PACKAGE_APP ? resolve(process.env.CORTANA_PACKAGE_APP)
  : join(desktop, 'release', process.arch === 'x64' ? 'mac' : `mac-${process.arch}`, 'Cortana.app');
const packagedBackend = join(bundle, 'Contents/Resources/bin/cortana');
const plaintextReply = turns.firstDelta + turns.lastDelta;
const menuTrigger = (page: Page) => page.getByRole('button', { name: '功能菜单', exact: true });
const nav = (page: Page, name: string) => page.getByRole('navigation', { name: '功能导航' }).getByRole('button', { name, exact: true });
const composer = (page: Page) => page.getByRole('textbox', { name: '消息', exact: true });
const approvals = (page: Page) => page.getByRole('complementary', { name: '右侧活动栏' })
  .getByRole('region', { name: '待确认', exact: true });
const inline = (page: Page) => page.locator('.chat-scroll');
const replyProgress = (page: Page, text: string) => inline(page).getByRole('article', { name: 'Cortana 回复' })
  .filter({ has: page.getByText(text, { exact: true }) }).locator('.progress');

async function openView(page: Page, label: string) {
  await menuTrigger(page).click();
  await nav(page, label).click();
}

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
const test = base.extend<{ launch: (options?: { packaged?: boolean; telegram?: boolean }) => Promise<Session> }>({
  launch: async ({}, use, info) => {
    let fixture: Fixture | undefined;
    let app: ElectronApplication | undefined;
    let page: Page | undefined;
    const pids = new Set<number>();
    const errors: string[] = [];
    try {
      await use(async ({ packaged = false, telegram = false } = {}) => {
        fixture = await createRealFixture({ telegram });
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
        expect(fixture.bot?.invalid ?? []).toEqual([]);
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
  await openView(page, '设置');
  await expect(page.getByText('已连接', { exact: true })).toBeVisible();
  await expect(page.getByText(modelName, { exact: true })).toBeVisible();
  await expect(page.getByText(fixture.config, { exact: true })).toBeVisible();
  await expect(page.getByText(fixture.data, { exact: true })).toBeVisible();
  const pid = page.getByText(/^PID \d+$/);
  await expect(pid).toBeVisible();
  return Number((await pid.textContent())!.slice(4));
}

test('renders and sends attachments through the Electron composer', async ({ launch }, info) => {
  test.skip(!existsSync(releaseBinary), releaseMissing);
  const { app, page, fixture } = await launch();
  const png = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGM4IScHAAK2AQU0pnWqAAAAAElFTkSuQmCC';
  const path = join(fixture.root, 'picked.png');
  await writeFile(path, Buffer.from(png, 'base64'));
  expect(await page.evaluate((path) => window.cortana.attachmentPreview(path), path)).toBeNull();
  await expect(page.evaluate((path) => window.cortana.revealAttachment(path), path)).rejects.toThrow();
  await app.evaluate(({ dialog }, path) => {
    dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [path], bookmarks: [] });
  }, path);
  await page.getByRole('button', { name: '添加附件' }).click();
  const strip = page.getByRole('list', { name: '待发送的附件' });
  await expect(strip.locator('img')).toHaveAttribute('src', /^data:image\/png;base64,/);
  await expect(strip.getByText('picked.png')).toBeVisible();

  await page.evaluate((png) => {
    const bytes = Uint8Array.from(atob(png), (ch) => ch.charCodeAt(0));
    const transfer = new DataTransfer();
    transfer.items.add(new File([bytes], 'pasted.png', { type: 'image/png' }));
    const textarea = document.querySelector('textarea[aria-label="消息"]')!;
    textarea.dispatchEvent(new ClipboardEvent('paste', { bubbles: true, cancelable: true, clipboardData: transfer }));
  }, png);
  await expect(strip.locator('img[src^="blob:"]')).toHaveCount(1);
  for (const width of [1120, 760]) {
    await app.evaluate(({ BrowserWindow }, width) => BrowserWindow.getAllWindows()[0].setSize(width, 700), width);
    await page.evaluate(async () => { await document.fonts.ready; });
    const controls = await page.locator('.composer-actions .icon-button, .send-button').evaluateAll((elements) =>
      elements.map((element) => {
        const { y, height } = element.getBoundingClientRect();
        return y + height / 2;
      }));
    expect(Math.max(...controls) - Math.min(...controls)).toBeLessThanOrEqual(0.5);
  }
  await page.screenshot({ path: info.outputPath('attachments.png') });

  await composer(page).fill('/stop');
  await composer(page).press('Enter');
  await expect(page.getByText(turns.mediaReply, { exact: true })).toBeVisible();
  await expect(strip).toHaveCount(0);
  const live = page.locator('.message.owner').filter({ hasText: '/stop' });
  await expect(live.getByRole('button', { name: '在访达中显示 picked.png' })).toBeVisible();
  await expect(live.getByRole('button', { name: '在访达中显示 pasted.png' })).toBeVisible();
  await page.reload();
  const restored = page.locator('.message.owner[id^="history:"]').filter({ hasText: '/stop' });
  await expect(restored.getByRole('button', { name: '在访达中显示 pasted.png' })).toBeVisible();
  await expect(restored.locator('img')).toHaveCount(2);
});

async function send(page: Page, text: string) {
  await composer(page).fill(text);
  await composer(page).press('Enter');
}

async function appearance(page: Page, theme: Theme) {
  await openView(page, '设置');
  await page.getByRole('combobox', { name: '外观' }).selectOption(theme);
  await expect(page.locator('html')).toHaveAttribute('data-theme', theme);
}

async function screenshot(page: Page, fixture: Fixture, theme: Theme, view: string) {
  await expect(page.locator('html')).toHaveAttribute('data-theme', theme);
  await page.evaluate(async () => {
    await document.fonts.ready;
    if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
  });
  await page.screenshot({ path: join(fixture.root, 'screenshots', theme, `${view}.png`), animations: 'disabled' });
}

async function readTranscript(page: Page) {
  const sources = page.getByRole('complementary', { name: '记录来源' });
  await expect(sources.getByRole('button', { name: /^桌面 \d+$/ })).toBeVisible();
  await page.getByRole('textbox', { name: '搜索记录' }).fill(turns.keyword);
  await page.getByRole('button', { name: '搜索', exact: true }).click();
  const results = page.getByRole('region', { name: '搜索结果' });
  await expect(results.locator('mark').first()).toHaveText(turns.keyword);
  await results.getByRole('button').filter({ hasText: plaintextReply }).click();
  const record = page.getByRole('region', { name: '记录内容' }).locator('.highlight-entry');
  await expect(record).toContainText(plaintextReply);
  await expect(record.locator('mark')).toHaveText(turns.keyword);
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
  await openView(page, '对话');
  const stop = page.getByRole('button', { name: '停止', exact: true });
  expect(await page.evaluate(async () => (await window.cortana.snapshot()).backend.status?.protocol)).toBe(4);

  const captured = await page.evaluateHandle(() => {
    const steps: [string, number][] = [];
    const unsubscribe = window.cortana.subscribe((update) => {
      if (update.type === 'event' && (update.event.event === 'step_started' || update.event.event === 'step_finished')) {
        steps.push([update.event.event, update.event.step]);
      }
    });
    return { steps, unsubscribe };
  });
  await send(page, turns.plain);
  await expect(inline(page).getByText(turns.firstDelta, { exact: true })).toBeVisible();
  await expect(stop).toBeVisible();
  fixture.mock.releasePlain();
  await expect(inline(page).getByText(plaintextReply, { exact: true })).toBeVisible();
  await expect(stop).toHaveCount(0);
  expect(await captured.evaluate(({ steps, unsubscribe }) => { unsubscribe(); return steps; }))
    .toEqual([['step_started', 1], ['step_finished', 1]]);
  await captured.dispose();
  const first = replyProgress(page, plaintextReply);
  await expect(first.locator('.progress-toggle')).toHaveAttribute('aria-expanded', 'false');
  await expect(first.getByText(turns.reasoning, { exact: true })).toHaveCount(0);
  await first.locator('.progress-toggle').click();
  await expect(first.locator('.step-toggle')).toHaveAttribute('aria-expanded', 'true');
  await expect(first.getByText(turns.reasoning, { exact: true })).toBeVisible();

  await send(page, turns.allow);
  await expect(approvals(page).getByText('Shell 命令请求', { exact: true })).toBeVisible();
  await expect(approvals(page).getByText(turns.command, { exact: true })).toBeVisible();
  await expect(inline(page).getByText('等待确认 · 见右侧', { exact: true })).toBeVisible();
  await expect(inline(page).getByText('Shell 命令请求', { exact: true })).toHaveCount(0);
  await expect(page.getByRole('button', { name: '允许', exact: true })).toHaveCount(1);
  await menuTrigger(page).click();
  await expect(nav(page, '对话').locator('.nav-badge.warning')).toHaveText('1');
  await page.keyboard.press('Escape');
  await screenshot(page, fixture, 'light', 'chat-prompt');
  await approvals(page).getByRole('button', { name: '允许', exact: true }).click();
  await expect(approvals(page)).toHaveCount(0);
  await expect(inline(page).getByText('已处理', { exact: true })).toBeVisible();
  await inline(page).getByText('已处理', { exact: true }).click();
  await expect(inline(page).getByText('已允许', { exact: true })).toBeVisible();
  await expect(inline(page).getByText(`命令输出：${turns.commandOutput}`, { exact: true })).toBeVisible();
  await expect(stop).toHaveCount(0);

  await appearance(page, 'dark');
  await openView(page, '对话');
  await send(page, turns.deny);
  await expect(approvals(page).getByText('Shell 命令请求', { exact: true })).toBeVisible();
  await page.reload();
  await expect(approvals(page).getByRole('button', { name: '拒绝', exact: true })).toBeVisible();
  await expect(inline(page).getByText('等待确认 · 见右侧', { exact: true })).toBeVisible();
  const answer = approvals(page).getByRole('textbox');
  await expect(answer).toHaveCount(1);
  await screenshot(page, fixture, 'dark', 'chat-prompt');
  await answer.fill(turns.denial);
  await answer.dispatchEvent('compositionstart');
  await answer.press('Enter');
  await expect(answer).toHaveValue(turns.denial);
  await answer.dispatchEvent('compositionend');
  await answer.press('Enter');
  await expect(approvals(page)).toHaveCount(0);
  await inline(page).getByText('已处理', { exact: true }).click();
  await expect(inline(page).getByText(`已拒绝：${turns.denial}`, { exact: true })).toBeVisible();
  await expect(inline(page).getByText(`命令未执行：${turns.denial}`, { exact: true })).toBeVisible();
  await expect(stop).toHaveCount(0);

  for (const [input, delta] of [
    [turns.slow, turns.slowDelta],
    [turns.parallel, turns.parallelDelta],
    [turns.third, turns.thirdDelta],
    [turns.fourth, turns.fourthDelta],
  ]) {
    await send(page, input);
    await expect(inline(page).getByText(delta, { exact: true })).toBeVisible();
  }
  const activity = await page.evaluate(() => window.cortana.request('state'));
  expect(activity.ok && activity.result).toMatchObject({
    turns: [expect.any(String), expect.any(String), expect.any(String), expect.any(String)], queued: 0,
  });
  await send(page, '/mcp');
  await expect(inline(page).locator('.owner').filter({ hasText: '/mcp' })).toContainText('排队中');
  await page.keyboard.press('Meta+.');
  await expect(inline(page).getByText('已停止', { exact: true })).toHaveCount(5);
  await expect(stop).toHaveCount(0);
  await expect(inline(page)).not.toContainText(/话题|〔/);
  await send(page, turns.queued);
  await expect(inline(page).getByText(turns.queuedReply, { exact: true })).toBeVisible();
  await expect(stop).toHaveCount(0);

  // Verify reply-tool progress messages never show a progress bar live or after restart,
  // while the final reply carries the full multi-step trace and closes step 1 right after its tools.
  const replyEvents = await page.evaluateHandle(() => {
    const events: string[] = [];
    const unsubscribe = window.cortana.subscribe((update) => {
      if (update.type !== 'event') return;
      if (update.event.event === 'step_started') {
        events.push(`step_started:${update.event.step}:${update.event.compacted ? 'compact' : 'plain'}`);
      } else if (update.event.event === 'step_finished') {
        events.push(`step_finished:${update.event.step}:${update.event.status}`);
      } else if (update.event.event === 'tool_finished') {
        events.push(`tool_finished:${update.event.name}`);
      }
    });
    return { events, unsubscribe };
  });
  await send(page, turns.replyProgress);
  await expect(inline(page).getByText(turns.replyEarly, { exact: true })).toBeVisible();
  await expect(inline(page).getByText(turns.replyFinal, { exact: true })).toBeVisible();
  await expect(stop).toHaveCount(0);
  const replyOrder = await replyEvents.evaluate(({ events, unsubscribe }) => { unsubscribe(); return events; });
  await replyEvents.dispose();
  expect(replyOrder).toEqual([
    'step_started:1:plain',
    'tool_finished:reply',
    'tool_finished:memory_search',
    'step_finished:1:done',
    'step_started:2:compact',
    'step_finished:2:done',
  ]);
  await expect(replyProgress(page, turns.replyEarly)).toHaveCount(0);
  const liveReplyFinal = replyProgress(page, turns.replyFinal);
  await expect(liveReplyFinal.locator('.progress-toggle')).toContainText('2 步 · 2 次工具调用');

  const views = [
    ['chat', '对话', turns.queuedReply],
    ['tasks', '任务', taskPrompt],
    ['claude', 'Claude Code', 'Claude Code 尚未启用'],
    ['memory', '记忆', memoryTitle],
    ['records', '记录', plaintextReply],
    ['mcp', 'MCP', 'MCP 尚未启用'],
    ['channels', '通道', '始终开启'],
    ['settings', '设置', modelName],
  ] as const;
  for (const theme of ['light', 'dark'] as const) {
    await appearance(page, theme);
    for (const [id, label, sample] of views) {
      await openView(page, label);
      if (id === 'chat') await expect(composer(page)).toBeEnabled();
      else await expect(page.getByRole('heading', { name: label, exact: true })).toBeVisible();
      if (id === 'records') await readTranscript(page);
      // A task card repeats its prompt inside the collapsed details, so check the first, visible copy.
      else await expect(page.getByText(sample, { exact: id !== 'claude' && id !== 'mcp' }).first()).toBeVisible();
      if (id === 'tasks') {
        const card = page.getByRole('article').filter({ has: page.getByRole('heading', { name: `任务 #${taskId}`, exact: true }) });
        await expect(card.getByText('终端 · 定时 · 每天', { exact: true })).toBeVisible();
        await expect(card.getByRole('button', { name: '取消任务', exact: true })).toHaveCount(0);
      }
      await screenshot(page, fixture, theme, id);
    }
  }

  await page.getByRole('button', { name: '重启后端', exact: true }).click();
  await expect(page.getByText(`PID ${firstPid}`, { exact: true })).toHaveCount(0);
  const secondPid = await readyInSettings(page, fixture);
  pids.add(secondPid);
  expect(secondPid).not.toBe(firstPid);
  expect(running(secondPid)).toBe(true);
  await expect.poll(() => running(firstPid)).toBe(false);
  await openView(page, '对话');
  await expect(inline(page).getByText(turns.queuedReply, { exact: true })).toBeVisible();
  const saved = await page.evaluate(() => window.cortana.request('history'));
  if (!saved.ok) throw new Error(saved.error);
  const entry = saved.result.items.find(({ text }) => text === plaintextReply);
  expect(entry?.trace?.steps[0].reasoning).toBe(turns.reasoning);
  const restored = replyProgress(page, plaintextReply);
  await expect(restored.locator('.progress-toggle')).toHaveAttribute('aria-expanded', 'false');
  await restored.locator('.progress-toggle').click();
  await expect(restored.getByText(turns.reasoning, { exact: true })).toBeVisible();
  const restoredShell = replyProgress(page, `命令输出：${turns.commandOutput}`);
  await restoredShell.locator('.progress-toggle').click();
  await restoredShell.getByRole('button', { name: '展开全部' }).click();
  await expect(restoredShell.getByText(turns.shellNote, { exact: true })).toBeVisible();
  await expect(restoredShell.locator('.progress-toolbar')).toContainText('输入 120 · 输出 24');

  const savedEarly = saved.result.items.find(({ text }) => text === turns.replyEarly);
  expect(savedEarly?.source).toBe('reply');
  expect(savedEarly?.tools).toBeUndefined();
  expect(savedEarly?.trace).toBeUndefined();
  await expect(inline(page).getByText(turns.replyEarly, { exact: true })).toBeVisible();
  await expect(replyProgress(page, turns.replyEarly)).toHaveCount(0);
  await expect(inline(page)).not.toContainText('历史记录仅保存了调用状态');
  const restoredReplyFinal = replyProgress(page, turns.replyFinal);
  await expect(restoredReplyFinal.locator('.progress-toggle')).toHaveAttribute('aria-expanded', 'false');
  await expect(restoredReplyFinal.locator('.progress-toggle')).toContainText('2 步 · 2 次工具调用');
  await restoredReplyFinal.locator('.progress-toggle').click();
  await restoredReplyFinal.getByRole('button', { name: '展开全部' }).click();
  await expect(restoredReplyFinal.getByText('先同步进展再检索记忆。', { exact: true })).toBeVisible();
  await expect(restoredReplyFinal.locator('.step-tool code').filter({ hasText: 'memory_search' })).toBeVisible();
});

test('manages Telegram polling, source-specific approvals, lease handoff and Bot API conflicts', async ({ launch }) => {
  test.skip(!existsSync(releaseBinary), releaseMissing);
  test.setTimeout(90_000);
  const { page, fixture, pids } = await launch({ telegram: true });
  const bot = fixture.bot!;
  const card = page.getByRole('article', { name: 'Telegram' });
  const enabled = card.getByRole('switch', { name: '启用 Telegram' });
  const polling = () => bot.count('getUpdates');
  const telegramRunning = card.getByText(`运行中 · @${botUsername}`, { exact: true });
  const sent = (text: string) => bot.calls.find((call) => call.method === 'sendMessage' &&
    call.body.chat_id === ownerId && typeof call.body.text === 'string' && call.body.text.includes(text));

  await openView(page, '通道');
  await expect(card.getByText('已停用', { exact: true })).toBeVisible();
  expect(polling()).toBe(0);
  await enabled.click();
  await expect(telegramRunning).toBeVisible();
  await expect.poll(polling).toBeGreaterThan(0);
  bot.injectMessage(turns.queued);
  await expect.poll(() => !!sent(turns.queuedReply)).toBe(true);

  await openView(page, '对话');
  bot.injectMessage(turns.telegramAllow);
  await expect.poll(() => !!sent(turns.telegramCommand)).toBe(true);
  const telegramPrompt = sent(turns.telegramCommand)!;
  expect(telegramPrompt.body.text).toContain('Shell 命令请求');
  expect(telegramPrompt.body.text).not.toMatch(/话题|〔/);
  const keyboard: { text: string; callback_data: string }[][] = telegramPrompt.body.reply_markup.inline_keyboard;
  const allow = keyboard.flat().find(({ text }) => text === '允许');
  expect(allow?.callback_data).toEqual(expect.any(String));
  await expect(approvals(page)).toHaveCount(0);
  await expect(inline(page).getByText(turns.telegramCommand, { exact: true })).toHaveCount(0);

  const beforeDesktop = bot.calls.length;
  await send(page, turns.allow);
  await expect(approvals(page).getByText(turns.command, { exact: true })).toBeVisible();
  await expect(approvals(page).getByText(turns.telegramCommand, { exact: true })).toHaveCount(0);
  expect(bot.calls.slice(beforeDesktop).filter(({ method, body }) =>
    method === 'sendMessage' && body.text?.includes('Shell 命令请求'))).toEqual([]);
  await approvals(page).getByRole('button', { name: '允许', exact: true }).click();
  await expect(inline(page).getByText(`命令输出：${turns.commandOutput}`, { exact: true })).toBeVisible();
  const ownApprovalCount = () => bot.calls.filter(({ method, body }) =>
    method === 'sendMessage' && body.text?.includes('Shell 命令请求')).length;
  expect(ownApprovalCount()).toBe(1);
  bot.injectCallback(telegramPrompt.messageId!, allow!.callback_data);
  await expect.poll(() => bot.count('answerCallbackQuery')).toBeGreaterThan(0);
  await expect.poll(() => !!sent(`命令输出：${turns.telegramCommandOutput}`)).toBe(true);
  await expect(approvals(page)).toHaveCount(0);

  await openView(page, '通道');
  await enabled.click();
  await page.getByRole('dialog', { name: '停用 Telegram' }).getByRole('button', { name: '停用' }).click();
  await expect(card.getByText('已停用', { exact: true })).toBeVisible();
  await expect.poll(bot.pendingPolls).toBe(0);
  const stoppedPollCount = polling();
  await delay(750);
  expect(polling()).toBe(stoppedPollCount);
  expect(bot.pendingPolls()).toBe(0);

  // A new poller with the same data directory proves the file lease is released.
  const cli = spawn(releaseBinary, ['--config', fixture.cliConfig, 'telegram'], {
    cwd: fixture.root, env: { ...fixture.env, CORTANA_CONFIG: fixture.cliConfig }, stdio: 'ignore',
  });
  const closed = new Promise<void>((resolve) => { cli.once('close', () => resolve()); });
  const stopCli = async () => {
    if (cli.pid && cli.exitCode === null && cli.signalCode === null) cli.kill('SIGTERM');
    const timer = new AbortController();
    try {
      await Promise.race([closed, delay(5000, undefined, { signal: timer.signal }).then(() => {
        if (cli.pid && cli.exitCode === null && cli.signalCode === null) cli.kill('SIGKILL');
        return closed;
      })]);
    } finally {
      timer.abort();
    }
  };
  try {
    await once(cli, 'spawn');
    pids.add(cli.pid!);
    await expect.poll(polling).toBeGreaterThan(stoppedPollCount);
    await expect.poll(async () => JSON.parse(await readFile(join(fixture.data, 'telegram.lock'), 'utf8')))
      .toMatchObject({ pid: cli.pid, host: 'cli' });
    await enabled.click();
    await expect(card.getByText(`由命令行运行 · PID ${cli.pid}`, { exact: true })).toBeVisible();
    await expect(telegramRunning).toHaveCount(0);
    expect(bot.count('getMe')).toBe(2);
  } finally {
    await stopCli();
  }

  expect(running(cli.pid!)).toBe(false);
  const beforeTakeover = polling();
  await expect(telegramRunning).toBeVisible();
  await expect.poll(polling).toBeGreaterThan(beforeTakeover);
  const backendPid = await page.evaluate(async () => (await window.cortana.snapshot()).backend.pid);
  expect(JSON.parse(await readFile(join(fixture.data, 'telegram.lock'), 'utf8')))
    .toMatchObject({ pid: backendPid, host: 'desktop' });
  bot.fail('getUpdates', 409);
  await expect(card.getByText('冲突', { exact: true })).toBeVisible();
  await expect(menuTrigger(page).locator('.menu-alert')).toBeVisible();
  await expect(menuTrigger(page)).toHaveAccessibleDescription('1 个通道异常');
  await menuTrigger(page).click();
  await expect(nav(page, '通道').locator('.nav-badge.danger')).toHaveText('1');
  await page.keyboard.press('Escape');
});

test('starts the packaged app with its bundled backend @package', async ({ launch }) => {
  test.skip(process.platform !== 'darwin', 'The packaged app is built for macOS');
  await expect(access(packagedBackend, constants.X_OK), 'Run npm run package first').resolves.toBeUndefined();
  const { app, page, fixture, pids } = await launch({ packaged: true });
  expect(await app.evaluate(({ app: electronApp }) => ({
    packaged: electronApp.isPackaged, override: process.env.CORTANA_BIN ?? null,
  }))).toEqual({ packaged: true, override: null });
  const pid = await readyInSettings(page, fixture);
  pids.add(pid);
  expect(running(pid)).toBe(true);
});
