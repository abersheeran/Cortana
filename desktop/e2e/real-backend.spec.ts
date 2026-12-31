import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { constants, existsSync } from 'node:fs';
import { access, mkdir, readFile, rename, writeFile } from 'node:fs/promises';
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
  : process.platform === 'win32' ? join(desktop, 'release/win-unpacked') : join(desktop, 'release', process.arch === 'x64' ? 'mac' : `mac-${process.arch}`, 'Cortana.app');
const packagedBackend = join(bundle, process.platform === 'win32' ? 'resources/bin/cortana.exe' : 'Contents/Resources/bin/cortana');
const revealLabel = process.platform === 'win32' ? '在文件夹中显示' : '在访达中显示';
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
const test = base.extend<{ launch: (options?: { packaged?: boolean; telegram?: boolean; firstUse?: boolean }) => Promise<Session> }>({
  launch: async ({}, use, info) => {
    let fixture: Fixture | undefined;
    let app: ElectronApplication | undefined;
    let page: Page | undefined;
    const pids = new Set<number>();
    const errors: string[] = [];
    try {
      await use(async ({ packaged = false, telegram = false, firstUse = false } = {}) => {
        fixture = await createRealFixture({ telegram });
        if (firstUse) await rename(fixture.config, fixture.config + '.unused');
        const windowsFlags = process.platform === 'win32'
          ? ['--force-device-scale-factor=1', '--disable-backgrounding-occluded-windows',
              '--disable-renderer-backgrounding', '--disable-features=CalculateNativeWinOcclusion']
          : [];
        app = await _electron.launch({
          executablePath: packaged ? join(bundle, process.platform === 'win32' ? 'Cortana.exe' : 'Contents/MacOS/Cortana') : undefined,
          args: packaged ? windowsFlags : [...windowsFlags, resolve(desktop)],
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
        if (process.platform === 'win32') {
          await app.evaluate(({ BrowserWindow }) => BrowserWindow.getAllWindows()[0].setContentSize(1120, 760));
          await expect.poll(() => page!.evaluate(() => [innerWidth, innerHeight])).toEqual([1120, 760]);
        }
        if (!firstUse) {
          await expect(composer(page)).toBeEnabled();
          // Exercise a full renderer startup with the listeners already installed.
          await page.reload();
          await expect(composer(page)).toBeEnabled();
        }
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
            const ownedPids = process.platform === 'win32'
              ? await app.evaluate(({ app }) => app.getAppMetrics().map(({ pid }) => pid))
              : processTree(app.process().pid!);
            for (const owned of ownedPids) pids.add(owned);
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
  await expect(live.getByRole('button', { name: revealLabel + ' picked.png' })).toBeVisible();
  await expect(live.getByRole('button', { name: revealLabel + ' pasted.png' })).toBeVisible();
  await page.reload();
  const restored = page.locator('.message.owner[id^="history:"]').filter({ hasText: '/stop' });
  await expect(restored.getByRole('button', { name: revealLabel + ' pasted.png' })).toBeVisible();
  await expect(restored.locator('img')).toHaveCount(2);
});

async function send(page: Page, text: string) {
  await composer(page).fill(text);
  await composer(page).press('Enter');
}

test('passes the exact desktop reply to the model and keeps file-only replies after reload', async ({ launch }, info) => {
  test.skip(!existsSync(releaseBinary), releaseMissing);
  const { app, page, fixture } = await launch();
  fixture.mock.releasePlain();
  await send(page, turns.plain);
  const source = page.locator('.message.assistant').filter({ has: page.getByText(plaintextReply, { exact: true }) });
  const replyButton = (row: ReturnType<Page['locator']>) => row.getByRole('button', { name: '回复此消息' });
  await replyButton(source).click();
  const id = Number(await source.getAttribute('data-history-id'));
  expect(id).toBeGreaterThan(0);
  const quote = page.getByRole('group', { name: '正在回复' });
  await expect(quote).toContainText(plaintextReply);
  await send(page, '把这个词放在标题里');
  await expect.poll(() => fixture.mock.replyInputs.length).toBe(1);
  const request = fixture.mock.replyInputs[0];
  expect(request.findLast(({ role }) => role === 'user')?.text).toContain(`Reply to Cortana's message [desktop_msg_id: ${id}]`);
  expect(request.findLast(({ role }) => role === 'user')?.text).toContain('> ' + plaintextReply);
  expect(request.findLast(({ role }) => role === 'user')?.text).toMatch(/\n\n把这个词放在标题里$/);
  expect(request.some(({ role, text }) => role === 'assistant' && text === `[desktop_msg_id: ${id}]\n${plaintextReply}`)).toBe(true);
  await expect(page.getByText('Cortana 已收到消息。', { exact: true })).toBeVisible();
  await page.reload();
  const follow = page.locator('.message.owner').filter({ hasText: '把这个词放在标题里' });
  await expect(follow.locator('.owner-text')).toHaveText('把这个词放在标题里');
  await expect(follow.locator('.reply-quote')).toContainText(plaintextReply);
  await expect(page.locator('.chat-scroll')).not.toContainText('desktop_msg_id');
  await follow.locator('.reply-quote').click();
  await expect(source).toHaveClass(/notification-target/);
  await replyButton(follow).click();
  const ownerId = Number(await follow.getAttribute('data-history-id'));
  await app.evaluate(({ BrowserWindow }) => BrowserWindow.getAllWindows()[0].setSize(480, 540));
  await composer(page).evaluate((node) => {
    const transfer = new DataTransfer();
    transfer.items.add(new File(['# title'], '标题草稿.md', { type: 'text/markdown' }));
    node.dispatchEvent(new ClipboardEvent('paste', { clipboardData: transfer, bubbles: true, cancelable: true }));
  });
  await expect(page.locator('.attachment-draft')).toBeVisible();
  await page.screenshot({ path: info.outputPath('reply-with-file.png'), scale: 'css', animations: 'disabled' });
  await page.getByRole('button', { name: '发送回复' }).click();
  await expect(page.getByText(turns.mediaReply, { exact: true })).toBeVisible();
  const received = fixture.mock.attachmentInputs.at(-1)?.text;
  expect(received).toContain(`[desktop_msg_id: ${ownerId}]`);
  expect(received).toContain('> 把这个词放在标题里');
  await page.reload();
  const files = page.locator('.message.owner').filter({ has: page.locator('.owner-attachments') });
  await expect(files.locator('.reply-quote')).toContainText('把这个词放在标题里');
  await expect(files.locator('.owner-text')).toHaveCount(0);
  await replyButton(files).click();
  await expect(quote).toContainText('[附件] 标题草稿.md');
  await send(page, '请参考这个文件');
  await expect.poll(() => fixture.mock.replyInputs.length).toBe(3);
  const last = fixture.mock.replyInputs.at(-1)?.findLast(({ role }) => role === 'user')?.text;
  expect(last).toContain('> [附件] 标题草稿.md');
  expect(last).not.toContain(fixture.data);
});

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
  test.setTimeout(process.platform === 'win32' ? 160_000 : 90_000);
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
  await expect(inline(page).getByText('等待确认 · 查看请求', { exact: true })).toBeVisible();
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
  await expect(inline(page).getByText('等待确认 · 查看请求', { exact: true })).toBeVisible();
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
  await page.keyboard.press('ControlOrMeta+.');
  await expect(inline(page).getByText('已停止', { exact: true })).toHaveCount(5);
  await expect(stop).toHaveCount(0);
  await expect(inline(page)).not.toContainText(/话题|〔/);
  await send(page, turns.queued);
  await expect(inline(page).getByText(turns.queuedReply, { exact: true })).toBeVisible();
  await expect(stop).toHaveCount(0);

  const navigation = page.getByRole('navigation', { name: '侧栏导航' });
  await expect(navigation).toBeVisible();
  await expect(navigation.getByRole('button', { name: 'Code Agent', exact: true })).toHaveCount(0);
  await expect(navigation.getByRole('button', { name: 'MCP', exact: true })).toHaveCount(0);
  await expect(page.locator('.chat-tools')).toHaveCount(0);

  // Verify stage reply claims step 1 in place while final reply carries step 2, both live and after restart.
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
  const liveReplyEarly = replyProgress(page, turns.replyEarly);
  await expect(liveReplyEarly.locator('.progress-toggle')).toContainText('1 步 · 2 次工具调用');
  const liveReplyFinal = replyProgress(page, turns.replyFinal);
  await expect(liveReplyFinal.locator('.progress-toggle')).toContainText('第 2 步 · 已压缩上下文');
  const replyVerticalOrder = await page.evaluate(([early, final]) => {
    const items = [...document.querySelectorAll('.chat-scroll .message.assistant')];
    const earlyIdx = items.findIndex((el) => el.textContent?.includes(early));
    const finalIdx = items.findIndex((el) => el.textContent?.includes(final));
    return [earlyIdx, finalIdx];
  }, [turns.replyEarly, turns.replyFinal]);
  expect(replyVerticalOrder[0]).toBeGreaterThanOrEqual(0);
  expect(replyVerticalOrder[0]).toBeLessThan(replyVerticalOrder[1]);

  const views = [
    ['chat', '对话', turns.queuedReply],
    ['tasks', '任务', taskPrompt],
    ['claude', 'Code Agent', 'Code Agent 尚未启用'],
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
  expect(savedEarly?.tools).toEqual([
    { name: 'reply', is_error: false },
    { name: 'memory_search', is_error: false },
  ]);
  expect(savedEarly?.trace?.steps[0].step).toBe(1);
  expect(savedEarly?.trace?.steps[0].reasoning).toBe('先同步进展再检索记忆。');
  await expect(inline(page).getByText(turns.replyEarly, { exact: true })).toBeVisible();
  await expect(inline(page)).not.toContainText('历史记录仅保存了调用状态');
  const restoredReplyEarly = replyProgress(page, turns.replyEarly);
  await expect(restoredReplyEarly.locator('.progress-toggle')).toHaveAttribute('aria-expanded', 'false');
  await expect(restoredReplyEarly.locator('.progress-toggle')).toContainText('1 步 · 2 次工具调用');
  await restoredReplyEarly.locator('.progress-toggle').click();
  await expect(restoredReplyEarly.getByText('先同步进展再检索记忆。', { exact: true })).toBeVisible();
  await expect(restoredReplyEarly.locator('.step-tool code').filter({ hasText: 'memory_search' })).toBeVisible();
  const restoredReplyFinal = replyProgress(page, turns.replyFinal);
  await expect(restoredReplyFinal.locator('.progress-toggle')).toHaveAttribute('aria-expanded', 'false');
  await expect(restoredReplyFinal.locator('.progress-toggle')).toContainText('第 2 步 · 已压缩上下文');
  await restoredReplyFinal.locator('.progress-toggle').click();
  await expect(restoredReplyFinal.locator('.progress-toolbar')).toContainText('输入 110 · 输出 29');
  await expect(restoredReplyFinal.locator('.step-tool')).toHaveCount(0);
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
    windowsHide: true,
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

test('creates missing configuration in the app before the conversation backend is ready', async ({ launch }) => {
  test.skip(!existsSync(releaseBinary), releaseMissing);
  const { page, fixture, pids } = await launch({ firstUse: true });
  if (process.platform !== 'win32') await page.getByRole('button', { name: '编辑设置' }).click();
  await expect(page.locator('.config-notice')).toContainText('首次使用');
  await page.getByLabel('主模型名称').fill('first-use-model');
  await page.getByLabel('接口地址', { exact: true }).fill(fixture.mock.baseUrl);
  await page.getByLabel('API 密钥', { exact: true }).fill('first-use-private');
  await page.getByRole('button', { name: '保存更改' }).click();
  await expect.poll(async () => (await readFile(fixture.config, 'utf8').catch(() => ''))).toContain('first-use-model');
  // The failed startup also has a retry timer. Either startup path must keep the new settings.
  const state = () => page.evaluate(async () => (await window.cortana.snapshot()).backend);
  if ((await state()).phase !== 'ready') await page.getByRole('button', { name: '重启后端' }).click();
  await expect.poll(async () => (await state()).status?.model).toBe('first-use-model');
  if (process.platform === 'win32') {
    const [hour, minute] = (await state()).status!.timezone.split(':');
    expect((hour.startsWith('-') ? -1 : 1) * (Math.abs(Number(hour)) * 60 + Number(minute))).toBe(-new Date().getTimezoneOffset() || 0);
  }
  pids.add((await state()).pid!);
  await page.keyboard.press('ControlOrMeta+1');
  await expect(composer(page)).toBeEnabled();
  await page.keyboard.press('ControlOrMeta+,');
  await page.locator('.config-nav').getByRole('button', { name: '主模型' }).click();
  await expect(page.getByLabel('API 密钥', { exact: true })).toHaveValue('');
  await expect(page.getByLabel('API 密钥', { exact: true })).toHaveAttribute('placeholder', /已设置/);
});

test('finds and edits advanced Lark fields with the offline CLI while the channel stays disabled', async ({ launch }) => {
  test.skip(!existsSync(releaseBinary), releaseMissing);
  const { page, fixture, app } = await launch();
  const command = join(fixture.root, process.platform === 'win32' ? 'lark-fixture.cmd' : 'lark-fixture');
  await writeFile(command, process.platform === 'win32'
    ? '@echo off\r\nif not "%~1"=="whoami" exit /b 1\r\necho {"data":{"onBehalfOf":{"openId":"ou_fixture","userName":"fixture"}}}\r\n'
    : `#!/bin/sh
[ "$1" = "whoami" ] || exit 1
echo '{"data":{"onBehalfOf":{"openId":"ou_fixture","userName":"本机测试"}}}'
`, { mode: 0o700 });
  const reply = await page.evaluate(async (command) => {
    const current = await window.cortana.request('channels');
    if (!current.ok || !current.result.revision) throw new Error('missing revision');
    return window.cortana.request('channel_update', {
      name: 'lark', enabled: false, revision: current.result.revision, settings: { command }, verify: false,
    });
  }, command);
  if (!reply.ok) throw new Error(reply.error);
  expect(reply.result.channel.fields).toHaveLength(21);
  expect(reply.result.channel.enabled).toBe(false);
  await app.evaluate(({ BrowserWindow }) => BrowserWindow.getAllWindows()[0].setSize(480, 540));
  await page.keyboard.press('ControlOrMeta+,');
  await page.getByLabel('搜索设置').fill('min_confidence');
  await page.keyboard.press('Enter');
  const field = page.getByLabel('最低置信度');
  await expect(field).toBeInViewport();
  await expect(field).toBeFocused();
  await expect(field).toHaveValue('0.88');
  await field.fill('1.3');
  const save = page.getByRole('button', { name: '保存并应用' });
  await save.click();
  await expect(page.getByRole('alert')).toContainText('0 到 1');
  await field.fill('0.79');
  await page.getByLabel('不代答的会话 ID').fill('oc_offline_1');
  await page.getByLabel('不代答的发送者 ID').fill('ou_offline_1');
  await save.click();
  const card = page.getByRole('article', { name: '飞书' });
  await expect(card.getByRole('status')).toHaveText('已保存');
  await expect(card.getByRole('switch', { name: '启用 飞书' })).not.toBeChecked();
  const content = await readFile(fixture.config, 'utf8');
  expect(content).toContain('min_confidence = 0.79');
  expect(content).toContain('never_auto_reply_chats = ["oc_offline_1"]');
  expect(content).toContain('never_auto_reply_senders = ["ou_offline_1"]');
  expect(content).not.toContain('full_poll_interval_secs');
  await page.keyboard.press('ControlOrMeta+,');
  await page.getByLabel('搜索设置').fill('最低置信度');
  await page.keyboard.press('Enter');
  await expect(field).toHaveValue('0.79');
});

test('finds, saves and removes Codex settings independently of Claude Code', async ({ launch }) => {
  test.skip(!existsSync(releaseBinary), releaseMissing);
  const { page, fixture, pids } = await launch();
  const button = (name: string) => page.getByRole('button', { name, exact: true });
  const category = (name: string) => page.locator('.config-nav').getByRole('button', { name, exact: true });
  const field = (name: string) => page.getByLabel(name, { exact: true });
  const state = () => page.evaluate(async () => (await window.cortana.snapshot()).backend);
  const status = (name: string) => page.locator('.backend-details .fields > div')
    .filter({ has: page.getByText(name, { exact: true }) }).locator('dd');
  const restart = async (enabled: boolean) => {
    await button('重启后端').click();
    await expect.poll(async () => (await state()).status?.features).toMatchObject({ claude_code: true, codex: enabled });
    pids.add((await state()).pid!);
    await category('通用').click();
    await expect(status('Code Agent')).toHaveText(enabled ? 'Codex（默认）、Claude Code' : 'Claude Code（默认）');
    expect((await state()).status?.features.code_agent).toMatchObject({
      configured_default: 'codex', default: enabled ? 'codex' : 'claude_code',
    });
  };
  const remove = async () => {
    await button('停用并移除配置').click();
    const dialog = page.getByRole('dialog', { name: '停用并移除 Codex？' });
    await expect(dialog).toContainText('保存时将删除配置文件中的 [codex]');
    await expect(dialog).toContainText('自动回退到 Claude Code');
    await dialog.getByRole('button', { name: '停用并移除', exact: true }).click();
    await expect(page.getByRole('heading', { name: '待停用 Codex' })).toBeVisible();
  };

  pids.add(await readyInSettings(page, fixture));
  await expect(status('Code Agent')).toHaveText('未启用');
  await category('Code Agent').click();
  await button('配置 Claude Code').click();
  await button('启用 Claude Code').click();
  await field('启动命令').fill('fixture-claude');
  await category('Code Agent').click();
  await expect(category('Code Agent').locator('[aria-label="未保存"]')).toBeVisible();
  const preference = page.getByRole('combobox', { name: '默认 Code Agent' });
  await preference.selectOption('codex');
  await expect(page.locator('.config-body')).toContainText('Codex 未启用，自动回退到 Claude Code');
  await field('搜索设置').fill('codex.command');
  await page.keyboard.press('Enter');
  await button('启用 Codex').click();
  await expect(field('启动命令')).toBeFocused();
  await expect(field('启动命令')).toHaveAttribute('placeholder', 'codex');
  await expect(field('启动命令')).toHaveValue('');
  await expect(field('审批方式')).toHaveValue('');
  await button('保存更改').click();
  await expect(page.locator('.config-notice')).toContainText('重启后端后生效');
  expect((await state()).status?.features.codex).toBe(false);

  await page.keyboard.press('ControlOrMeta+1');
  await expect(composer(page)).toBeEnabled();
  await page.keyboard.press('ControlOrMeta+,');
  await category('Code Agent').click();
  await button('配置 Codex').click();
  await expect(field('启动命令')).toHaveValue('');
  await expect(field('审批方式')).toHaveValue('');

  await field('启动命令').fill('fixture-codex');
  await button('添加命令行参数').click();
  await field('命令行参数 1').fill('--model');
  await button('添加命令行参数').click();
  await field('命令行参数 2').fill('offline');
  await field('审批方式').selectOption('ask');
  await button('保存更改').click();
  await expect(page.locator('.config-notice')).toContainText('重启后端后生效');

  await page.keyboard.press('ControlOrMeta+1');
  await page.reload();
  await expect(composer(page)).toBeEnabled();
  await page.keyboard.press('ControlOrMeta+,');
  await category('Code Agent').click();
  await button('配置 Codex').click();
  await expect(field('启动命令')).toHaveValue('fixture-codex');
  await expect(field('命令行参数 1')).toHaveValue('--model');
  await expect(field('命令行参数 2')).toHaveValue('offline');
  await expect(field('审批方式')).toHaveValue('ask');

  const beforeRedacted = await readFile(fixture.config, 'utf8');
  const withRedacted = beforeRedacted.replace(
    /\[codex\][\s\S]*?(?=\n\[|$)/,
    '[codex]\ncommand = "fixture-codex"\nargs = ["--api-key", "fixture-private-codex"]\napproval = "auto"\n',
  );
  await writeFile(fixture.config, withRedacted, { mode: 0o600 });
  await page.keyboard.press('ControlOrMeta+1');
  await page.keyboard.press('ControlOrMeta+,');
  await category('Code Agent').click();
  await button('配置 Codex').click();
  await expect(field('启动命令')).toHaveValue('fixture-codex');
  await expect(field('审批方式')).toHaveValue('');
  await expect(page.getByText('参数可能包含凭据，已隐藏整组内容。')).toBeVisible();
  await expect(page.locator('body')).not.toContainText('fixture-private-codex');
  await field('审批方式').selectOption('ask');
  await field('审批方式').selectOption('');
  await expect(button('保存更改')).toHaveCount(0);
  await field('审批方式').selectOption('ask');
  await button('保存更改').click();
  await expect(page.locator('.config-notice')).toContainText('重启后端后生效');
  const afterApprovalEdit = await readFile(fixture.config, 'utf8');
  expect(afterApprovalEdit).toContain('args = ["--api-key", "fixture-private-codex"]');
  expect(afterApprovalEdit).toContain('approval = "ask"');
  expect(afterApprovalEdit).toContain('[claude_code]');
  expect(afterApprovalEdit).toMatch(/\[code_agent\]\s+default = "codex"/);
  expect(afterApprovalEdit).toContain('fixture-claude');
  expect(afterApprovalEdit).toContain('api_key = "placeholder"');
  await restart(true);

  await page.keyboard.press('ControlOrMeta+1');
  const turnsBefore = fixture.mock.conversationTurns.length;
  await send(page, '核对编码工具注册');
  await expect.poll(() => fixture.mock.conversationTurns.length).toBeGreaterThan(turnsBefore);
  const activeTurn = fixture.mock.conversationTurns.at(-1)!;
  expect(activeTurn.tools).toEqual(expect.arrayContaining(['claude_code', 'claude_code_sessions', 'codex', 'codex_sessions']));
  expect(activeTurn.tools.indexOf('codex')).toBeLessThan(activeTurn.tools.indexOf('claude_code'));
  expect(activeTurn.system).toContain('`[claude_code].approval = "auto"`');
  expect(activeTurn.system).toContain('`[codex].approval = "ask"`');
  expect(activeTurn.system).toContain('configured default Code Agent is `codex`');
  expect(activeTurn.system).toContain("honor the owner's explicit choice");

  await page.keyboard.press('ControlOrMeta+,');
  await category('Code Agent').click();
  await button('配置 Codex').click();
  await remove();
  await button('恢复配置').click();
  await expect(field('启动命令')).toHaveValue('fixture-codex');
  await expect(button('保存更改')).toHaveCount(0);
  await remove();
  await button('保存更改').click();
  await expect(button('启用 Codex')).toBeVisible();
  const saved = await readFile(fixture.config, 'utf8');
  expect(saved).not.toContain('[codex]');
  expect(saved).toContain('[claude_code]');
  expect(saved).toContain('fixture-claude');
  expect(saved).toContain('api_key = "placeholder"');
  expect((await state()).status?.features.codex).toBe(true);
  await restart(false);

  await page.keyboard.press('ControlOrMeta+1');
  const turnsAfter = fixture.mock.conversationTurns.length;
  await send(page, '核对停用后编码工具注册');
  await expect.poll(() => fixture.mock.conversationTurns.length).toBeGreaterThan(turnsAfter);
  const disabledTurn = fixture.mock.conversationTurns.at(-1)!;
  expect(disabledTurn.tools).toEqual(expect.arrayContaining(['claude_code', 'claude_code_sessions']));
  expect(disabledTurn.tools).not.toContain('codex');
  expect(disabledTurn.tools).not.toContain('codex_sessions');
  await page.keyboard.press('ControlOrMeta+,');
  await category('Code Agent').click();
  await expect(preference).toHaveValue('codex');
  await expect(button('配置 Claude Code')).toContainText('默认');
  await preference.selectOption('claude_code');
  await button('保存更改').click();
  await expect(page.locator('.config-notice')).toContainText('重启后端后生效');
  expect(await readFile(fixture.config, 'utf8')).toMatch(/\[code_agent\]\s+default = "claude_code"/);
  await preference.selectOption('');
  await button('保存更改').click();
  await expect(button('重启后端')).toBeEnabled();
  expect(await readFile(fixture.config, 'utf8')).not.toContain('[code_agent]');
});

test('edits local settings, validates drafts and restarts with the saved model without exposing credentials', async ({ launch }) => {
  if (process.platform === 'win32') test.setTimeout(150_000);
  test.skip(!existsSync(releaseBinary), releaseMissing);
  const { app, page, fixture, pids } = await launch();
  const initial = await page.evaluate(() => window.cortana.snapshot());
  const original = await readFile(fixture.config, 'utf8');
  const first = initial.backend.pid!;
  pids.add(first);
  await composer(page).fill('保留这段文字');
  await page.keyboard.press('ControlOrMeta+,');
  const category = (name: string) => page.locator('.config-nav').getByRole('button', { name, exact: true });
  const button = (name: string) => page.getByRole('button', { name, exact: true });
  const field = (name: string) => page.getByLabel(name, { exact: true });
  await category('主模型').click();
  const model = field('主模型名称');
  await expect(model).toHaveValue(modelName);
  await expect(field('API 密钥')).toHaveValue('');
  await expect(field('API 密钥')).toHaveAttribute('placeholder', /已设置/);
  const before = await page.evaluate(() => window.cortana.configuration({ action: 'read' }));
  expect(JSON.stringify(before)).not.toContain('placeholder');
  await model.fill('offline-model-2');
  await button('添加参数').click();
  const dialog = page.getByRole('dialog');
  await dialog.getByLabel('参数名称').fill('temperature');
  await dialog.getByLabel('类型').selectOption('number');
  await dialog.getByLabel('参数值').fill('0.45');
  await dialog.getByRole('button', { name: '完成' }).click();
  await page.keyboard.press('ControlOrMeta+1');
  await expect(dialog).toContainText('放弃未保存');
  await dialog.getByRole('button', { name: '取消' }).click();
  await expect(model).toHaveValue('offline-model-2');
  await field('搜索设置').fill('max_steps');
  await page.keyboard.press('Enter');
  const limit = field('每次回复或任务的步数上限');
  await expect(limit).toBeFocused();
  await limit.fill('1');
  await page.keyboard.press('ControlOrMeta+s');
  await expect(page.locator('.config-notice')).toContainText('至少 2');
  expect(await readFile(fixture.config, 'utf8')).toBe(original);
  await limit.fill('24');
  await field('时区').fill('+05:30');
  await app.evaluate(({ dialog }, selected) => {
    dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [selected], bookmarks: [] });
  }, fixture.root);
  await button('选择数据目录').click();
  await expect(field('数据目录')).toHaveValue(fixture.root);
  await button('撤销 · 数据目录').click();
  await expect(field('数据目录')).toHaveValue(fixture.data);
  await category('上下文与压缩').click();
  await field('压缩超时（秒）').fill('48');
  await category('文件读写').click();
  await page.getByRole('switch', { name: '启用文件读写' }).uncheck();
  await category('Shell').click();
  await button('添加环境变量').click();
  await dialog.getByLabel('环境变量名称').fill('OFFLINE_TOKEN');
  await dialog.getByLabel('环境变量值').fill('fixture-value-private');
  await dialog.getByRole('button', { name: '完成' }).click();
  await category('Code Agent').click();
  await button('配置 Claude Code').click();
  await button('启用 Claude Code').click();
  await field('启动命令').fill('/usr/bin/false');
  await category('MCP 服务器').click();
  await button('启用 MCP').click();
  await button('添加服务器').click();
  await dialog.getByLabel('服务器名称').fill('offline');
  await dialog.getByLabel('连接方式').selectOption('http');
  await dialog.getByRole('button', { name: '下一步' }).click();
  await field('服务器地址').fill('http://127.0.0.1:9/mcp');
  await field('启用服务器').uncheck();
  await button('添加请求头').click();
  await dialog.getByLabel('请求头名称').fill('X-Private');
  await dialog.getByLabel('请求头值').fill('fixture-header-private');
  await dialog.getByRole('button', { name: '完成' }).click();
  await button('保存更改').click();
  await expect(page.locator('.config-notice')).toContainText('重启后端后生效');
  expect((await page.evaluate(() => window.cortana.snapshot())).backend.pid).toBe(first);
  const saved = await readFile(fixture.config, 'utf8');
  for (const expected of ['# Fit the opening exchange', 'api_key = "placeholder"', 'max_steps = 24', 'temperature = 0.45',
    'timeout_secs = 48', 'fixture-value-private', 'fixture-header-private', 'offline-model-2']) expect(saved).toContain(expected);
  const after = await page.evaluate(async () => [await window.cortana.configuration({ action: 'read' }), await window.cortana.logs()]);
  expect(JSON.stringify(after)).not.toMatch(/fixture-(header|value)-private|placeholder/);
  await button('重启后端').click();
  await expect.poll(async () => (await page.evaluate(() => window.cortana.snapshot())).backend.status?.model).toBe('offline-model-2');
  const active = (await page.evaluate(() => window.cortana.snapshot())).backend;
  pids.add(active.pid!);
  expect(active.pid).not.toBe(first);
  expect(active.status?.timezone).toBe('+05:30');
  expect(active.status?.features).toMatchObject({ files: null, claude_code: true, mcp: true });
  await expect.poll(() => running(first)).toBe(false);
  await page.keyboard.press('ControlOrMeta+1');
  await expect(composer(page)).toHaveValue('保留这段文字');
  await page.keyboard.press('ControlOrMeta+6');
  await button('配置 MCP 服务器').click();
  await button('配置服务器 offline').click();
  await field('连接方式').selectOption('stdio');
  await expect(dialog).toContainText('移除 HTTP');
  await dialog.getByRole('button', { name: '取消' }).click();
  await expect(field('连接方式')).toHaveValue('http');
  await button('重命名').click();
  await dialog.getByLabel('服务器名称').fill('renamed');
  await dialog.getByRole('button', { name: '重命名' }).click();
  await button('保存更改').click();
  await expect(page.locator('.config-notice')).toContainText('已保存');
  expect(await readFile(fixture.config, 'utf8')).toContain('mcp.servers.renamed');
  expect(await readFile(fixture.config, 'utf8')).toContain('fixture-header-private');
  await app.evaluate(({ BrowserWindow }) => BrowserWindow.getAllWindows()[0].setSize(480, 540));
  const selector = page.getByRole('combobox', { name: '设置分类' });
  await selector.selectOption('model');
  await model.fill('do-not-overwrite');
  const external = await readFile(fixture.config, 'utf8') + '\n# external edit\n';
  await writeFile(fixture.config, external);
  await button('保存更改').click();
  await expect(page.locator('.config-notice')).toContainText('配置文件已更改');
  await expect(model).toHaveValue('do-not-overwrite');
  expect(await readFile(fixture.config, 'utf8')).toBe(external);
  await button('重新载入').click();
  await dialog.getByRole('button', { name: '重新载入' }).click();
  await expect(model).toHaveValue('offline-model-2');
  await selector.selectOption('mcp');
  await button('配置服务器 renamed').click();
  await button('移除').click();
  await dialog.getByRole('button', { name: '移除' }).click();
  await button('保存更改').click();
  await expect(button('重启后端')).toBeEnabled();
  expect(await readFile(fixture.config, 'utf8')).not.toContain('fixture-header-private');
});

test('segments mid-step stage replies, late parallel tools, concurrent turns and interjections consistently across live stream and SQLite history pages', async ({ launch }) => {
  test.skip(!existsSync(releaseBinary), releaseMissing);
  test.setTimeout(90_000);
  const { app, page } = await launch();
  const verifyDir = process.env.CORTANA_VERIFY_DIR;
  if (verifyDir) await mkdir(verifyDir, { recursive: true });
  await app.evaluate(({ BrowserWindow }) => BrowserWindow.getAllWindows()[0].setContentSize(1280, 820));
  await appearance(page, 'light');
  await openView(page, '对话');

  // 1. Start multi-step turn: Step 1 dispatches [reply, shell] in parallel.
  //    reply finishes immediately while shell pauses on approval — Step 1 is still running!
  await send(page, turns.stageInterject);
  const stageArticle = inline(page).getByRole('article', { name: 'Cortana 回复' })
    .filter({ has: page.getByText(turns.stageReplyEarly, { exact: true }) });
  await expect(stageArticle).toBeVisible();
  await expect(stageArticle.locator('.segment-kicker')).toHaveText('阶段回复');
  await expect(stageArticle.locator('.progress')).toHaveAttribute('data-status', 'running');
  await expect(approvals(page).getByText(turns.stageCommand, { exact: true })).toBeVisible();
  // Ensure no ghost empty assistant card renders while Step 1 is still running.
  await expect(inline(page).getByRole('article', { name: 'Cortana 回复' })).toHaveCount(1);

  // 2. Interleave an independent concurrent turn while Step 1 is still waiting on approval.
  await send(page, turns.queued);
  await expect(inline(page).getByText(turns.queuedReply, { exact: true })).toBeVisible();

  // 3. Approve sibling shell command so tool_finished(shell) arrives AFTER stage reply and attaches to Step 1 in place.
  await approvals(page).getByRole('button', { name: '允许', exact: true }).click();
  await expect(stageArticle.locator('.progress')).toHaveAttribute('data-status', 'ok');
  await expect(stageArticle.locator('.progress-toggle')).toContainText('1 步 · 2 次工具调用');

  // 4. Step 2 starts with [memory_search, shell(stageStep2Command)] — shell pauses on approval so Step 2 has an IN-FLIGHT tool!
  await expect(approvals(page).getByText(turns.stageStep2Command, { exact: true })).toBeVisible();

  // 5. Send owner interjection WHILE Step 2's shell tool is still in-flight (before approving stageStep2Command)!
  await send(page, turns.interjectNote);
  const interjectBubble = inline(page).locator('.message.owner').filter({ hasText: turns.interjectNote });
  await expect(interjectBubble.locator('.owner-status[data-interjected="true"]')).toHaveText('已插话');

  // 6. Now approve Step 2's in-flight shell command AFTER 已插话 is already on screen:
  //    Its late tool_finished result must route back into Step 2 ABOVE 已插话, then Step 3 finishes below 已插话!
  await approvals(page).getByRole('button', { name: '允许', exact: true }).click();
  const preInterjectSeg = inline(page).locator('.message.progress-segment');
  await expect(preInterjectSeg).toBeVisible();
  await expect(preInterjectSeg.locator('.progress-toggle')).toContainText('第 2 步 · 2 次工具调用');

  const finalArticle = inline(page).getByRole('article', { name: 'Cortana 回复' })
    .filter({ has: page.getByText(turns.interjectFinal, { exact: true }) });
  await expect(finalArticle).toBeVisible();
  await expect(finalArticle.locator('.progress-toggle')).toContainText('第 3 步 · 已压缩上下文');

  const checkTimelineOrderAndExpand = async () => {
    const order = await page.evaluate((needles) => {
      const rows = [...document.querySelectorAll('.chat-scroll .message')];
      return needles.map((needle) => rows.findIndex((row) =>
        needle === '__PROGRESS_SEG__' ? row.classList.contains('progress-segment') : row.textContent?.includes(needle)));
    }, [
      turns.stageInterject,
      turns.stageReplyEarly,
      turns.queued,
      turns.queuedReply,
      '__PROGRESS_SEG__',
      turns.interjectNote,
      turns.interjectFinal,
    ]);
    for (let i = 0; i < order.length; i++) {
      expect(order[i]).toBeGreaterThanOrEqual(0);
      if (i > 0) expect(order[i - 1]).toBeLessThan(order[i]);
    }
    const stageCard = inline(page).getByRole('article', { name: 'Cortana 回复' })
      .filter({ has: page.getByText(turns.stageReplyEarly, { exact: true }) });
    const preCard = inline(page).locator('.message.progress-segment');
    const postCard = inline(page).getByRole('article', { name: 'Cortana 回复' })
      .filter({ has: page.getByText(turns.interjectFinal, { exact: true }) });

    // Expand all 3 segments so Step 1 (parallel reply + late shell), Step 2 (pre-interjection in-flight tool result), and Step 3 are all visible:
    for (const card of [stageCard, preCard, postCard]) {
      const toggle = card.locator('.progress-toggle');
      if (await toggle.getAttribute('aria-expanded') !== 'true') await toggle.click();
    }
    await expect(stageCard).toContainText('sibling-late-ok');
    await expect(preCard).toContainText(turns.stageStep2Output);
    await expect(preCard.locator('.reply-origin')).toContainText(turns.stageInterject);
    await expect(postCard.locator('.reply-origin')).toHaveCount(0);
    await expect(postCard).toContainText('已压缩上下文');
  };

  await checkTimelineOrderAndExpand();
  const fitExpandedTimeline = async () => {
    const neededHeight = await page.evaluate(() => {
      const scroller = document.querySelector<HTMLElement>('.chat-scroll');
      return Math.min(2600, Math.max(1400, (scroller?.scrollHeight ?? 1400) + 210));
    });
    await app.evaluate(({ BrowserWindow }, h) => BrowserWindow.getAllWindows()[0].setContentSize(1280, h), neededHeight);
    await page.evaluate(async () => {
      await document.fonts.ready;
      const scroller = document.querySelector<HTMLElement>('.chat-scroll');
      if (scroller) scroller.scrollTop = 0;
    });
  };
  let liveShotBase64 = '';
  if (verifyDir) {
    await fitExpandedTimeline();
    const liveBuf = await page.screenshot({ path: join(verifyDir, 'chat-chronological-expanded-live.png'), animations: 'disabled', scale: 'css' });
    await writeFile(join(verifyDir, 'chat-chronological-live.png'), liveBuf);
    liveShotBase64 = liveBuf.toString('base64');
  }

  // 7. Reload and verify real SQLite history projection, pagination, attribution, unique IDs, and reply_target guard.
  await page.reload();
  await expect(composer(page)).toBeEnabled();
  await checkTimelineOrderAndExpand();
  await expect(inline(page).locator('.message.owner').filter({ hasText: turns.interjectNote })
    .locator('.owner-status[data-interjected="true"]')).toHaveText('已插话');
  await expect(inline(page).locator('.message.progress-segment .progress-toggle')).toContainText('第 2 步 · 2 次工具调用');
  await expect(inline(page).locator('.message.progress-segment').getByRole('button', { name: '回复此消息' })).toHaveCount(0);
  if (verifyDir) {
    await fitExpandedTimeline();
    const reloadBuf = await page.screenshot({ path: join(verifyDir, 'chat-chronological-expanded-reloaded.png'), animations: 'disabled', scale: 'css' });
    await writeFile(join(verifyDir, 'chat-chronological-reloaded.png'), reloadBuf);
    const reloadShotBase64 = reloadBuf.toString('base64');
    const sideBySideBase64 = await page.evaluate(async ([leftB64, rightB64]) => {
      const loadImg = (b64: string) => new Promise<HTMLImageElement>((resolve, reject) => {
        const img = new Image();
        img.onload = () => resolve(img);
        img.onerror = reject;
        img.src = 'data:image/png;base64,' + b64;
      });
      const [leftImg, rightImg] = await Promise.all([loadImg(leftB64), loadImg(rightB64)]);
      const headerH = 44;
      const gap = 16;
      const pad = 16;
      const canvas = document.createElement('canvas');
      canvas.width = leftImg.width + rightImg.width + gap + pad * 2;
      canvas.height = Math.max(leftImg.height, rightImg.height) + headerH + pad * 2;
      const ctx = canvas.getContext('2d')!;
      ctx.fillStyle = '#edf1ee';
      ctx.fillRect(0, 0, canvas.width, canvas.height);
      ctx.fillStyle = '#1f2924';
      ctx.font = '600 18px -apple-system, BlinkMacSystemFont, sans-serif';
      ctx.fillText('实时流 (Live Stream · 展开态)', pad + 8, pad + 26);
      ctx.fillText('SQLite 重载 (Reloaded History · 展开态)', pad + leftImg.width + gap + 8, pad + 26);
      ctx.drawImage(leftImg, pad, pad + headerH);
      ctx.drawImage(rightImg, pad + leftImg.width + gap, pad + headerH);
      return canvas.toDataURL('image/png').replace(/^data:image\/png;base64,/, '');
    }, [liveShotBase64, reloadShotBase64]);
    await writeFile(join(verifyDir, 'chat-chronological-live-vs-reloaded.png'), Buffer.from(sideBySideBase64, 'base64'));
  }

  const audit = await page.evaluate(async () => {
    const full = await window.cortana.request('history', { limit: 50 });
    if (!full.ok) throw new Error(full.error);
    const pages: typeof full.result.items[] = [];
    let before: number | undefined;
    for (let guard = 0; guard < 30; guard++) {
      const res = await window.cortana.request('history', before === undefined ? { limit: 2 } : { limit: 2, before });
      if (!res.ok) throw new Error(res.error);
      pages.unshift(res.result.items);
      if (!res.result.more || !res.result.items.length) break;
      before = res.result.items[0].id;
    }
    const paged = pages.flat();
    const progressItem = full.result.items.find((item) => item.source === 'progress');
    const badReply = progressItem
      ? await window.cortana.request('send', { message_id: 'reject-progress-ref', text: '不应允许引用纯进度块', reply_to: progressItem.id })
      : null;
    return { full: full.result.items, paged, badReply };
  });

  const fullIds = audit.full.map((item) => item.id);
  const pagedIds = audit.paged.map((item) => item.id);
  expect(new Set(fullIds).size).toBe(fullIds.length);
  for (let i = 1; i < fullIds.length; i++) expect(fullIds[i]).toBeGreaterThan(fullIds[i - 1]);
  expect(pagedIds).toEqual(fullIds);

  const stageHistory = audit.full.find((item) => item.text === turns.stageReplyEarly)!;
  expect(stageHistory.source).toBe('reply');
  expect(stageHistory.trace?.steps.map((s) => s.step)).toEqual([1]);
  expect(stageHistory.trace?.steps[0].tools.map((t) => [t.name, t.status])).toEqual([['reply', 'done'], ['shell', 'done']]);

  const progressHistory = audit.full.find((item) => item.source === 'progress')!;
  expect(progressHistory.replyable).toBe(false);
  expect(progressHistory.trace?.steps.map((s) => s.step)).toEqual([2]);
  expect(progressHistory.trace?.steps[0].tools.map((t) => [t.name, t.status])).toEqual([['memory_search', 'done'], ['shell', 'done']]);
  expect(progressHistory.trace?.steps[0].tools[1].output).toContain(turns.stageStep2Output);
  expect(progressHistory.in_reply_to?.text).toBe(turns.stageInterject);
  expect(audit.badReply?.ok).toBe(false);

  const interjectHistory = audit.full.find((item) => item.text === turns.interjectNote)!;
  expect(interjectHistory.interjected).toBe(true);

  const finalHistory = audit.full.find((item) => item.text === turns.interjectFinal)!;
  expect(finalHistory.trace?.steps.map((s) => s.step)).toEqual([3]);
});

test('starts the packaged app with its bundled backend @package', async ({ launch }) => {
  test.skip(!['win32', 'darwin'].includes(process.platform), 'The packaged app requires Windows or macOS');
  await expect(access(packagedBackend, constants.X_OK), 'Run npm run package first').resolves.toBeUndefined();
  const { app, page, fixture, pids } = await launch({ packaged: true });
  expect(await app.evaluate(({ app: electronApp }) => ({
    packaged: electronApp.isPackaged, override: process.env.CORTANA_BIN ?? null,
  }))).toEqual({ packaged: true, override: null });
  const pid = await readyInSettings(page, fixture);
  pids.add(pid);
  expect(running(pid)).toBe(true);
  await page.locator('.config-nav').getByRole('button', { name: '主模型' }).click();
  await expect(page.getByLabel('主模型名称')).toHaveValue(modelName);
  await expect(page.getByLabel('API 密钥', { exact: true })).toHaveValue('');
});

test('keeps the main model when enabling DeepSeek Harness in the packaged app @package', async ({ launch }) => {
  test.setTimeout(120_000);
  test.skip(!['win32', 'darwin'].includes(process.platform), 'The packaged app requires Windows or macOS');
  const { app, page, fixture, pids } = await launch({ packaged: true });
  const button = (name: string) => page.getByRole('button', { name, exact: true });
  const category = (name: string) => page.locator('.config-nav').getByRole('button', { name, exact: true });
  const state = () => page.evaluate(async () => (await window.cortana.snapshot()).backend);
  pids.add(await readyInSettings(page, fixture));
  await category('Code Agent').click();
  for (const name of ['Claude Code', 'Codex']) {
    await button('配置 ' + name).click();
    await button('启用 ' + name).click();
    await category('Code Agent').click();
  }
  await button('配置 DeepSeek Harness').click();
  await button('启用 DeepSeek Harness').click();
  await expect(page.getByLabel('启动命令', { exact: true })).toHaveAttribute('placeholder', 'dsh');
  await page.getByLabel('审批方式', { exact: true }).selectOption('ask');
  await category('Code Agent').click();
  await page.getByRole('combobox', { name: '默认 Code Agent' }).selectOption('dsh');
  await button('保存更改').click();
  await expect(page.locator('.config-notice')).toContainText('重启后端后生效');
  expect((await state()).status?.features.dsh).toBe(false);
  const session = { id: 'sample-acp', title: 'DSH layout', cwd: fixture.root, created: 1, last_used: 1,
    turns: 1, context_tokens: 150, last_prompt: 'check', last_result: 'done' };
  await writeFile(join(fixture.data, 'dsh-sessions.json'), JSON.stringify([session]));
  await button('重启后端').click();
  await expect.poll(async () => (await state()).status?.features).toMatchObject({
    dsh: true, codex: true, claude_code: true, bypass: false,
    code_agent: { configured_default: 'dsh', default: 'dsh' },
  });
  const active = await state();
  pids.add(active.pid!);
  expect(active.status?.model).toBe(modelName);
  expect(active.status?.features.code_agent?.agents.find((a) => a.id === 'dsh')?.approval).toBe('ask');
  await category('通用').click();
  await expect(page.locator('.backend-details')).toContainText('DeepSeek Harness（默认）');
  await category('主模型').click();
  await expect(page.getByLabel('主模型名称')).toHaveValue(modelName);

  await openView(page, 'Code Agent');
  const group = page.getByRole('group', { name: '按代理筛选' });
  await expect(group.getByRole('button')).toHaveText(['全部', 'Claude Code', 'Codex', 'DeepSeek Harness']);
  await group.getByRole('button', { name: 'DeepSeek Harness' }).click();
  await expect(page.locator('.session-card')).toContainText('DSH layout');
  await expect(button('复制续接提示')).toBeVisible();
  for (const width of [1120, 480]) {
    await app.evaluate(({ BrowserWindow }, w) => BrowserWindow.getAllWindows()[0].setContentSize(w, 680), width);
    await expect.poll(() => page.evaluate(() => innerWidth)).toBe(width);
    await expect.poll(() => group.evaluate((g) => {
      const selected = g.querySelector('button[aria-pressed="true"]')!.getBoundingClientRect();
      const highlight = getComputedStyle(g, '::before');
      const pane = g.closest('.session-list')!;
      return pane.scrollWidth <= pane.clientWidth && [...g.querySelectorAll('button')].every((button) => {
        const range = document.createRange();
        range.selectNodeContents(button);
        return range.getClientRects().length === 1 && button.scrollWidth <= button.clientWidth + 1;
      }) && Math.abs(parseFloat(highlight.width) - selected.width) < 1 &&
        Math.abs(parseFloat(highlight.left) + g.getBoundingClientRect().left - selected.left) < 1;
    })).toBe(true);
  }
});
