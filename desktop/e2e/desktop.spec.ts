import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { _electron, expect, test as base, type ElectronApplication, type Page } from '@playwright/test';

type Session = { app: ElectronApplication; page: Page; data: string; config: string; close: () => Promise<void> };
type Launch = (options?: { invalid?: boolean; worker?: boolean; taskSubsteps?: boolean }) => Promise<Session>;

function running(pid: number) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === 'EPERM';
  }
}

const test = base.extend<{ launch: Launch }>({
  launch: async ({}, use) => {
    const root = await mkdtemp(join(tmpdir(), 'cortana-e2e-'));
    const data = join(root, 'data');
    const home = join(root, 'home');
    const config = join(root, 'config.toml');
    let app: ElectronApplication | undefined;
    let closed = false;
    const errors: string[] = [];
    const close = async () => {
      if (!app || closed) return;
      await app.close();
      closed = true;
    };
    try {
      await mkdir(join(data, 'memory/主题'), { recursive: true });
      await mkdir(home);
      await Promise.all([
        writeFile(join(data, 'memory/MEMORY.md'),
          '# 记忆索引\n\n## 常用笔记\n\n- [每周备份](主题/备份.md#核对清单)\n- [本周阅读](主题/阅读.txt)\n\n这里保留经过核实、今后还会用到的信息。\n'),
        writeFile(join(data, 'memory/SHORT-TERM.md'), '# 短期记忆\n\n待核实：下周的阅读讨论。\n'),
        writeFile(join(data, 'memory/主题/备份.md'), '# 每周备份\n\n## 核对清单\n\n检查文件同步是否完成，以及离线副本是否可读。\n'),
        writeFile(join(data, 'memory/主题/阅读.txt'), '阅读主题：工具、习惯和工作流程。\n'),
      ]);
      await use(async ({ invalid = false, worker = false, taskSubsteps = false } = {}) => {
        await writeFile(config, invalid ? '# invalid fixture\n' : '# isolated test config\n');
        app = await _electron.launch({
          args: [resolve('.')],
          cwd: resolve('.'),
          chromiumSandbox: true,
          timeout: 15_000,
          env: {
            HOME: home,
            TMPDIR: root,
            CORTANA_DESKTOP_E2E: '1',
            CORTANA_DESKTOP_USER_DATA: join(root, 'electron'),
            CORTANA_BIN: resolve('e2e/fake-backend.mjs'),
            CORTANA_CONFIG: config,
            CORTANA_FAKE_DATA: data,
            CORTANA_FAKE_WORKER: worker ? '1' : '0',
            CORTANA_FAKE_TASK_SUBSTEPS: taskSubsteps ? '1' : '0',
            https_proxy: 'http://fixture-proxy.invalid:9000',
            PATH: dirname(process.execPath) + ':/usr/bin:/bin',
          },
        });
        app.context().on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
        app.context().on('weberror', (error) => errors.push(error.error().message));
        const page = await app.firstWindow();
        return { app, page, data, config, close };
      });
      expect(errors).toEqual([]);
    } finally {
      try {
        await close();
      } finally {
        await rm(root, { recursive: true, force: true });
      }
    }
  },
});

const menuTrigger = (page: Page) => page.getByRole('button', { name: '功能菜单', exact: true });
const featureNav = (page: Page) => page.getByRole('navigation', { name: '功能导航' });
const nav = (page: Page, name: string) => featureNav(page).getByRole('button', { name, exact: true });
const composer = (page: Page) => page.getByRole('textbox', { name: '消息', exact: true });
const rail = (page: Page) => page.getByRole('complementary', { name: '右侧活动栏' });
const approvals = (page: Page) => rail(page).getByRole('region', { name: '待确认', exact: true });
const activityPill = (page: Page) => page.getByRole('button', { name: '展开右侧活动栏', exact: true });
const stopAll = (page: Page) => page.getByRole('button', { name: '停止', exact: true });
const telegram = (page: Page) => page.getByRole('article', { name: 'Telegram' });
const toggle = (page: Page) => telegram(page).getByRole('switch', { name: '启用 Telegram' });
const requests = async (data: string) => (await readFile(join(data, 'fake-channel-requests.jsonl'), 'utf8'))
  .trim().split('\n').map((line) => JSON.parse(line));

async function openMenu(page: Page) {
  const trigger = menuTrigger(page);
  await expect(trigger).toBeVisible();
  if (await trigger.getAttribute('aria-expanded') !== 'true') await trigger.click();
  await expect(featureNav(page)).toBeVisible();
}

async function openView(page: Page, view: string) {
  await openMenu(page);
  await nav(page, view).click();
  await expect(featureNav(page)).toHaveCount(0);
}

async function expectChannelAlerts(page: Page, count: number) {
  const trigger = menuTrigger(page);
  await expect(trigger.locator('.menu-alert')).toHaveCount(count ? 1 : 0);
  if (count) await expect(trigger).toHaveAccessibleDescription(`${count} 个通道异常`);
  else await expect(trigger).not.toHaveAttribute('aria-description');
  await openMenu(page);
  const badge = nav(page, '通道').locator('.nav-badge.danger');
  if (count) await expect(badge).toHaveText(String(count));
  else await expect(badge).toHaveCount(0);
  await page.keyboard.press('Escape');
  await expect(trigger).toBeFocused();
}

async function resize(app: ElectronApplication, page: Page, width: number, height: number) {
  await app.evaluate(({ BrowserWindow }, [w, h]) => BrowserWindow.getAllWindows()[0].setSize(w, h), [width, height]);
  await expect.poll(() => page.evaluate(() => [innerWidth, innerHeight])).toEqual([width, height]);
}

async function setTheme(page: Page, theme: 'light' | 'dark') {
  await openView(page, '设置');
  await page.getByRole('combobox', { name: '外观' }).selectOption(theme);
  await expect(page.locator('html')).toHaveAttribute('data-theme', theme);
}

async function workspaceGeometry(page: Page) {
  return page.evaluate(async () => {
    await document.fonts.ready;
    const workspace = document.querySelector('.workspace')!;
    const frame = workspace.getBoundingClientRect();
    const header = workspace.querySelector('.chat-topbar, .view-header')!;
    const bar = header.getBoundingClientRect();
    const button = header.querySelector('button')!.getBoundingClientRect();
    const depth = (element: Element) => {
      let depth = 1;
      for (let parent = element.parentElement; parent && parent.id !== 'root'; parent = parent.parentElement) depth++;
      return depth;
    };
    const elements = [...workspace.querySelectorAll('*')].filter((element) => !element.closest('.prose, svg'));
    const scrollers = [document.documentElement, workspace, ...workspace.querySelectorAll(
      '.pane-scroll, .split-nav, .split-reader, .chat-scroll, .progress, .step-io, .step-text, .activity-body, .feature-menu',
    )];
    const stepIndexOffset = Math.max(0, ...[...workspace.querySelectorAll('.progress[data-open="true"]')].map((card) => {
      const lefts = [...card.querySelectorAll('.step-index')].map((node) => node.getBoundingClientRect().left);
      return lefts.length > 1 ? Math.max(...lefts) - Math.min(...lefts) : 0;
    }));
    return {
      workspace: Math.max(...elements.map(depth)),
      progress: Math.max(0, ...elements.filter((element) => element.closest('.progress')).map(depth)),
      overflow: Math.max(...scrollers.map((element) => element.scrollWidth - element.clientWidth)),
      stepIndexOffset,
      frame: { left: frame.left, width: frame.width, bottom: frame.bottom },
      header: { height: bar.height, firstButtonLeft: button.left, border: getComputedStyle(header).borderBottomWidth,
        centerOffset: Math.abs(button.y + button.height / 2 - bar.y - bar.height / 2) },
    };
  });
}

async function expectComposerAccessible(page: Page) {
  const result = await page.evaluate(() => {
    const surface = document.querySelector('.chat-surface');
    const box = surface?.querySelector('.composer')?.getBoundingClientRect();
    const textarea = surface?.querySelector<HTMLTextAreaElement>('.composer textarea');
    const sendButton = surface?.querySelector<HTMLButtonElement>('.send-button');
    const actions = [...(surface?.querySelectorAll<HTMLButtonElement>('.composer-actions button') ?? [])];
    const railNode = surface?.querySelector('.activity-rail');
    if (!box || !textarea || !sendButton) return { missing: true };
    const inViewport = (rect: DOMRect) => rect.width > 0 && rect.height > 0 &&
      rect.left >= 0 && rect.top >= 0 && rect.right <= window.innerWidth + 0.5 && rect.bottom <= window.innerHeight + 0.5;
    const hitInfo = (el: Element, x: number, y: number) => {
      const hit = document.elementFromPoint(x, y);
      return {
        ok: !!hit && (hit === el || el.contains(hit)),
        hit: hit ? `${hit.tagName.toLowerCase()}.${[...hit.classList].join('.')}` : null,
        x: Math.round(x), y: Math.round(y),
      };
    };
    const ta = textarea.getBoundingClientRect();
    const btn = sendButton.getBoundingClientRect();
    const railRect = railNode?.getBoundingClientRect();
    const overlapX = railRect ? Math.max(0, Math.min(box.right, railRect.right) - Math.max(box.left, railRect.left)) : 0;
    const overlapY = railRect ? Math.max(0, Math.min(box.bottom, railRect.bottom) - Math.max(box.top, railRect.top)) : 0;
    return {
      missing: false,
      viewport: { width: window.innerWidth, height: window.innerHeight },
      composerInViewport: inViewport(box),
      textareaInViewport: inViewport(ta),
      sendInViewport: inViewport(btn),
      railOverlap: Math.round(overlapX * overlapY),
      sendHit: hitInfo(sendButton, btn.left + btn.width / 2, btn.top + btn.height / 2),
      textareaHits: [0.2, 0.5, 0.85].map((ratio) => hitInfo(textarea, ta.left + ta.width * ratio, ta.top + ta.height / 2)),
      actionHits: actions.map((button) => {
        const rect = button.getBoundingClientRect();
        return { label: button.getAttribute('aria-label'), inViewport: inViewport(rect),
          ...hitInfo(button, rect.left + rect.width / 2, rect.top + rect.height / 2) };
      }),
    };
  });
  expect(result.missing).toBe(false);
  expect(result.composerInViewport).toBe(true);
  expect(result.textareaInViewport).toBe(true);
  expect(result.sendInViewport).toBe(true);
  expect(result.sendHit?.ok, `send button hit ${JSON.stringify(result.sendHit)}`).toBe(true);
  expect(result.railOverlap).toBe(0);
  for (const hit of result.textareaHits ?? []) {
    expect(hit.ok, `textarea hit ${JSON.stringify(hit)}`).toBe(true);
  }
  for (const hit of result.actionHits ?? []) {
    expect(hit.inViewport).toBe(true);
    expect(hit.ok, `action button hit ${JSON.stringify(hit)}`).toBe(true);
  }
}

async function expectAttachmentDrop(page: Page, mode: 'docked' | 'overlay') {
  const trigger = (eventType: 'dragenter' | 'dragleave') => page.locator('.chat-surface').evaluate((node, type) => {
    const dataTransfer = new DataTransfer();
    dataTransfer.items.add(new File(['hello'], 'note.txt', { type: 'text/plain' }));
    node.dispatchEvent(new DragEvent(type, { bubbles: true, cancelable: true, dataTransfer }));
  }, eventType);
  await trigger('dragenter');
  try {
    const drop = page.locator('.attachment-drop');
    await expect(drop).toBeVisible();
    const layout = await drop.evaluate((node) => {
      const surface = node.closest('.chat-surface')!.getBoundingClientRect();
      const box = node.getBoundingClientRect();
      const railNode = node.closest('.chat-surface')!.querySelector('.activity-rail');
      const railBox = railNode?.getBoundingClientRect();
      return {
        width: box.width, height: box.height,
        inSurface: box.left >= surface.left - 0.5 && box.top >= surface.top - 0.5 &&
          box.right <= surface.right + 0.5 && box.bottom <= surface.bottom + 0.5,
        railClear: !railBox || box.right <= railBox.left + 0.5,
        zIndex: Number(getComputedStyle(node).zIndex),
        railZIndex: railNode ? Number(getComputedStyle(railNode).zIndex || 0) : 0,
      };
    });
    expect(layout.width).toBeGreaterThan(200);
    expect(layout.height).toBeGreaterThan(200);
    expect(layout.inSurface).toBe(true);
    if (mode === 'docked') expect(layout.railClear).toBe(true);
    else expect(layout.zIndex).toBeGreaterThan(layout.railZIndex);
    expect((await workspaceGeometry(page)).overflow).toBeLessThanOrEqual(1);
  } finally {
    await trigger('dragleave');
  }
  await expect(page.locator('.attachment-drop')).toHaveCount(0);
}

async function expectRailPlacement(page: Page, mode: 'docked' | 'overlay') {
  await expect(rail(page)).toBeVisible();
  await expect(rail(page)).toHaveCSS('position', mode === 'docked' ? 'static' : 'relative');
  const size = await rail(page).evaluate((node) => {
    const chat = node.closest('.chat-surface')!;
    const surface = chat.getBoundingClientRect();
    const box = node.getBoundingClientRect();
    const conversation = chat.querySelector('.chat-scroll')!.getBoundingClientRect();
    const input = chat.querySelector('.composer')!.getBoundingClientRect();
    return {
      chatWidth: surface.width, railWidth: box.width, conversationWidth: conversation.width,
      leftEdge: Math.abs(conversation.left - surface.left), rightEdge: Math.abs(box.right - surface.right),
      topEdge: Math.abs(box.top - surface.top), bottomEdge: Math.abs(box.bottom - surface.bottom),
      conversationHeight: conversation.height, gap: box.left - conversation.right,
      composerGap: box.left - input.right, composerTopGap: input.top - box.bottom,
    };
  });
  expect(Math.max(size.leftEdge, size.rightEdge, size.topEdge)).toBeLessThanOrEqual(0.5);
  expect(size.conversationHeight).toBeGreaterThan(0);
  if (mode === 'docked') {
    expect(size.bottomEdge).toBeLessThanOrEqual(0.5);
    expect(size.railWidth).toBe(304);
    expect(Math.abs(size.gap)).toBeLessThanOrEqual(0.5);
    expect(size.composerGap).toBeGreaterThan(0);
  } else {
    expect(size.railWidth).toBe(320);
    expect(size.conversationWidth).toBe(size.chatWidth);
    expect(size.composerTopGap).toBeGreaterThanOrEqual(4);
  }
  await expectComposerAccessible(page);
}

async function channelState(page: Page, state: string, fields: object = {}) {
  const text = 'fake channels ' + JSON.stringify({ state, ...fields });
  expect(await page.evaluate((text) => window.cortana.request('send', { message_id: 'fixture-channel', text }), text))
    .toEqual({ ok: true, result: {} });
}

async function send(page: Page, text: string) {
  await composer(page).fill(text);
  await composer(page).press('Enter');
}

test('streams turns with IME-safe sending and opens progress on demand', async ({ launch }, info) => {
  const { app, page } = await launch();
  await expect(menuTrigger(page)).toBeVisible();
  await expect(composer(page)).toBeEnabled();
  expect(await app.evaluate(({ BrowserWindow }) => {
    const window = BrowserWindow.getAllWindows()[0];
    return { visible: window.isVisible(), focused: window.isFocused() };
  })).toEqual({ visible: false, focused: false });
  expect(await page.evaluate(() => ({
    bridge: typeof window.cortana.request,
    nodeGlobals: 'require' in window || 'process' in window,
  }))).toEqual({ bridge: 'function', nodeGlobals: false });

  const input = composer(page);
  await input.fill('中文输入测试');
  await input.dispatchEvent('compositionstart', { data: '中文' });
  await input.dispatchEvent('keydown', { key: 'Enter', isComposing: true });
  await expect(input).toHaveValue('中文输入测试');
  await input.dispatchEvent('compositionend', { data: '中文' });
  await input.press('Shift+Enter');
  await expect(input).toHaveValue('中文输入测试\n');
  await input.press('Enter');
  await expect(page.getByRole('button', { name: '停止', exact: true })).toBeVisible();
  await send(page, '也看一下昨天');
  await expect(page.getByText('已插话', { exact: true })).toBeVisible();
  await expect(page.getByText('已查到备份', { exact: true })).toBeVisible();
  await expect(page.getByText('一切正常', { exact: true })).toBeVisible();
  const live = page.getByRole('article', { name: 'Cortana 回复' })
    .filter({ has: page.getByText('一切正常', { exact: true }) }).locator('.progress');
  const progress = live.locator('.progress-toggle');
  await expect(progress).toHaveAttribute('aria-expanded', 'false');
  await expect(progress).toContainText('2 步 · 2 次工具调用');
  await expect(progress).toContainText('1 项出错');
  await expect(live.locator('.step')).toHaveCount(0);
  await progress.click();
  await expect(live.locator('.progress-toolbar')).toContainText('输入 1,240 · 输出 185');
  await expect(live.locator('.progress-toolbar')).toContainText('已压缩上下文');
  const first = live.locator('.step').first();
  const firstToggle = first.locator('.step-toggle');
  await expect(firstToggle).toHaveAttribute('aria-expanded', 'false');
  await expect(first.locator('.step-tool')).toHaveCount(0);
  await firstToggle.click();
  await expect(first.getByText('先核对已有笔记，再给出简短的结论。')).toBeVisible();
  await expect(first.getByText('我会先核对已有记录。')).toBeVisible();
  expect(await first.locator('.step-tool[data-status="done"] pre[aria-label="参数"]').textContent()).toBe('{\n  "query": "备份"\n}');
  await expect(first.getByText('找到一份备份笔记')).toBeVisible();
  await expect(first.locator('.step-tool[data-status="error"]')).toContainText('远端备份服务暂时不可用。');
  await expect(first.getByRole('button', { name: '复制错误输出' })).toBeVisible();
  await expect(first.getByText('已截断')).toBeVisible();
  await expect(first.locator('.step-facts')).toContainText(/耗时 \d/);
  await live.getByRole('button', { name: '展开全部' }).click();
  await expect(live.getByText('根据备份笔记总结。')).toBeVisible();
  await live.getByRole('button', { name: '收起全部' }).click();
  await expect(live.locator('.step-section, .step-tool')).toHaveCount(0);
  await live.getByRole('button', { name: '展开全部' }).click();

  const archived = page.locator('[id="history:56"] .progress');
  await expect(archived.locator('.progress-toggle')).toHaveAttribute('aria-expanded', 'false');
  await expect(archived.locator('.step')).toHaveCount(0);
  await archived.locator('.progress-toggle').click();
  await archived.getByRole('button', { name: '展开全部' }).click();
  await expect(archived.getByText('先读归档记录，再核对完成情况。')).toBeVisible();
  await expect(archived.locator('.step-tool-summary')).toHaveText('归档');
  await expect(archived.locator('.step-tool[data-status="error"]')).toContainText('备份服务暂时不可用。');
  await expect(page.getByLabel('对话消息')).not.toContainText(/\btopic\b|话题|〔/i);

  await page.emulateMedia({ reducedMotion: 'reduce' });
  await app.evaluate(({ BrowserWindow }) => {
    const window = BrowserWindow.getAllWindows()[0];
    window.setMinimumSize(680, 540);
    window.setSize(680, 600);
  });
  await expect.poll(() => page.evaluate(() => innerWidth)).toBe(680);
  const geometry = await workspaceGeometry(page);
  expect(geometry.workspace).toBeLessThanOrEqual(10);
  expect(geometry.progress).toBeLessThanOrEqual(9);
  expect(geometry.overflow).toBeLessThanOrEqual(1);
  expect(geometry.stepIndexOffset).toBeLessThanOrEqual(0.5);
  await live.scrollIntoViewIfNeeded();
  await page.screenshot({ path: info.outputPath('progress-680.png'), animations: 'disabled' });
  await expect(page.getByRole('button', { name: '复制代码' })).toBeVisible();
  await expect(page.getByText('后台任务 · #4', { exact: true })).toBeVisible();
  await expect(page.getByText('我找到了相关记录。', { exact: true })).toBeVisible();
  await expect(page.getByText('笔记服务器的目录缓存已刷新。')).toBeVisible();

  await page.locator('.chat-scroll').evaluate((node) => { node.scrollTop = 0; });
  await expect(page.getByText('最早的测试消息')).toBeAttached();
  await page.getByRole('button', { name: '回到底部' }).click();
  await composer(page).fill('/');
  const menu = page.getByRole('listbox', { name: '应用命令' });
  await expect(menu.locator('code')).toHaveText(['/dream', '/mcp', '/mcp prompts', '/skill', '/stop']);
  await composer(page).press('ArrowDown');
  await composer(page).press('Tab');
  await expect(composer(page)).toHaveValue('/dream');
  await composer(page).fill('/');
  await composer(page).press('Escape');
  await expect(menu).toHaveCount(0);
});

test('shows live reply detail and keeps the expanded timeline aligned at all window sizes', async ({ launch }, info) => {
  const { app, page } = await launch();
  await page.emulateMedia({ colorScheme: 'light', reducedMotion: 'reduce' });
  await app.evaluate(({ BrowserWindow }) => BrowserWindow.getAllWindows()[0].setMinimumSize(680, 540));
  await resize(app, page, 1120, 760);
  await expect(composer(page)).toBeEnabled();
  await send(page, '查看实时处理过程');

  const progress = page.locator('[id^="turn:"] .progress');
  const preview = progress.locator('.progress-live');
  const railDetail = rail(page).locator('.activity-reply .activity-live-detail');
  await expect(preview).toContainText('思考中');
  await expect(preview.locator('.progress-live-text')).toContainText('先检查 服务端入口。');
  await expect(railDetail).toHaveText('先检查 服务端入口。');
  await page.screenshot({ path: info.outputPath('progress-live-light.png'), animations: 'disabled' });

  await expect(preview).toContainText('src/checks');
  await expect(railDetail).toHaveText('src/checks');
  await expect(progress).not.toContainText('先核对相关文件。');
  await preview.click();
  await expect(progress.locator('.step-facts')).toContainText('模型 380ms');
  await expect(progress.locator('.progress-toolbar')).toContainText('输入 1,000 · 输出 100');
  await expect(progress.locator('.step-tool[data-status="running"] .step-tool-summary')).toHaveText('src/checks');
  const live = await workspaceGeometry(page);
  expect(live.workspace).toBeLessThanOrEqual(10);
  expect(live.progress).toBeLessThanOrEqual(9);
  expect(live.overflow).toBeLessThanOrEqual(1);

  await expect(page.getByText('服务端核对完成。', { exact: true })).toBeVisible();
  await expect(preview).toHaveCount(0);
  await expect(progress.locator('.progress-toggle')).toHaveAttribute('aria-expanded', 'true');
  const steps = progress.locator('.step-toggle');
  await expect(steps.nth(0)).toHaveAttribute('aria-expanded', 'true');
  await expect(steps.nth(1)).toHaveAttribute('aria-expanded', 'false');
  await progress.getByRole('button', { name: '展开全部' }).click();
  await expect(progress.locator('.step-tool-summary')).toHaveText('src/checks');

  const reasoning = progress.locator('.step-section[data-variant="reasoning"]').first();
  const reasoningText = reasoning.getByLabel('思考过程', { exact: true });
  const output = progress.getByLabel('输出', { exact: true });
  const outputHeader = progress.locator('.step-tool .step-io-head').filter({ has: page.getByText('输出', { exact: true }) });
  for (const [section, body, maxHeight] of [[reasoning, reasoningText, '320px'], [outputHeader, output, '280px']] as const) {
    await expect(body).toHaveCSS('max-height', maxHeight);
    await expect(body).toHaveCSS('overflow-y', 'auto');
    expect(await body.evaluate((node) => {
      node.scrollTop = 48;
      return node.scrollTop;
    })).toBeGreaterThan(0);
    await section.getByRole('button', { name: '展开全文' }).click();
    await expect(body).toHaveCSS('max-height', 'none');
    await section.getByRole('button', { name: '收起', exact: true }).click();
    await expect(body).toHaveCSS('max-height', maxHeight);
  }

  const measurements = [{ width: 1120, height: 760, state: 'live', ...live }];
  await page.emulateMedia({ colorScheme: 'dark', reducedMotion: 'reduce' });
  for (const [width, height] of [[1120, 760], [760, 540], [680, 600]]) {
    await resize(app, page, width, height);
    const geometry = await workspaceGeometry(page);
    expect(geometry.workspace).toBeLessThanOrEqual(10);
    expect(geometry.progress).toBeLessThanOrEqual(9);
    expect(geometry.overflow).toBeLessThanOrEqual(1);
    expect(geometry.stepIndexOffset).toBeLessThanOrEqual(0.5);
    measurements.push({ width, height, state: 'expanded', ...geometry });
  }
  await progress.locator('.step-tool-head').scrollIntoViewIfNeeded();
  await page.screenshot({ path: info.outputPath('progress-expanded-dark-680.png'), animations: 'disabled' });
  await info.attach('progress-geometry', { body: JSON.stringify(measurements, null, 2), contentType: 'application/json' });
});

test('keeps expanded background task substeps inside the progress geometry budget', async ({ launch }) => {
  const { app, page } = await launch({ taskSubsteps: true });
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await resize(app, page, 760, 540);
  await openView(page, '任务');
  const progress = page.getByRole('region', { name: '任务 #4 执行进度' });
  await expect(progress.locator('.tool-activity-summary')).toHaveText('src/server.py');
  await expect(progress.locator('.tool-activity-meta')).toHaveText('上下文 5,000 token');
  const geometry = await workspaceGeometry(page);
  expect(geometry.workspace).toBeLessThanOrEqual(10);
  expect(geometry.progress).toBeLessThanOrEqual(9);
  expect(geometry.overflow).toBeLessThanOrEqual(1);
});

test('streams four replies, queues a same-context command, and stops from the rail, keyboard and composer', async ({ launch }) => {
  const { page } = await launch();
  const timeline = page.getByLabel('对话消息');
  const stop = stopAll(page);
  const replies = rail(page).getByRole('region', { name: '正在回复' });
  await expect(composer(page)).toBeEnabled();
  await send(page, '请等一下');
  await expect(timeline.getByText('正在处理，可以停止。')).toBeVisible();
  for (const name of ['第二条', '第三条', '第四条']) {
    await send(page, '并行 ' + name);
    await expect(timeline.getByText('正在处理：' + name + '，可以停止。')).toBeVisible();
  }
  await expect(timeline.locator('.progress[data-status="running"]')).toHaveCount(4);
  await expect(replies.locator('.activity-queued')).toHaveCount(0);
  await send(page, '/mcp');
  await expect(timeline.locator('.owner').filter({ hasText: '/mcp' })).toContainText('排队中');
  await expect(timeline.getByText('已收到 MCP 命令。')).toHaveCount(0);
  await expect(replies).toContainText('4 条进行中 · 1 条排队');
  await expect(replies.locator('.activity-queued')).toContainText('/mcp');
  await expect(rail(page).getByRole('button', { name: '停止', exact: true })).toHaveCount(1);
  await stop.click();
  await expect(timeline.getByText('已停止', { exact: true })).toHaveCount(5);
  await expect(stop).toHaveCount(0);
  await expect(timeline).not.toContainText(/话题|〔/);

  await send(page, '并行 快捷键');
  await expect(stop).toBeVisible();
  await page.keyboard.press('Meta+.');
  await expect(stop).toHaveCount(0);
  await send(page, '并行 停止指令');
  await expect(stop).toBeVisible();
  await send(page, '/stop');
  await expect(stop).toHaveCount(0);
  await expect(timeline.getByText('/stop', { exact: true })).toHaveCount(0);
});

test('restores open prompts after reload, applies updates, and stops a turn', async ({ launch }) => {
  const { app, page } = await launch();
  const inline = page.locator('.chat-scroll');
  await expect(composer(page)).toBeEnabled();
  await send(page, '后台任务需要确认（长内容）');
  await expect(approvals(page).getByText('归档前需要确认')).toBeVisible();
  await expect(approvals(page).getByText('任务 #4', { exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: '允许', exact: true })).toHaveCount(1);
  await expect(inline.getByRole('button', { name: '等待确认 · 见右侧', exact: true })).toBeVisible();
  await expect(inline.getByText('归档前需要确认')).toHaveCount(0);
  await openMenu(page);
  await expect(nav(page, '对话').locator('.nav-badge.warning')).toHaveText('1');
  await page.keyboard.press('Escape');
  const railBody = rail(page).locator('.activity-body');
  await expectRailPlacement(page, 'docked');
  await expect.poll(() => railBody.evaluate((node) => node.scrollHeight - node.clientHeight)).toBeGreaterThan(0);
  await expect(page.locator('.jump-latest')).toHaveCount(0);
  await resize(app, page, 760, 540);
  await expectRailPlacement(page, 'overlay');
  await expect.poll(() => railBody.evaluate((node) => node.scrollHeight - node.clientHeight)).toBeGreaterThan(0);
  await expect(page.locator('.jump-latest')).toHaveCount(0);
  await page.reload();
  await expect(page.getByRole('button', { name: '允许', exact: true })).toHaveCount(1);
  await expect(inline.getByRole('button', { name: '等待确认 · 见右侧', exact: true })).toBeVisible();
  await approvals(page).getByRole('button', { name: '允许', exact: true }).click();
  await expect(approvals(page)).toHaveCount(0);
  await openMenu(page);
  await expect(nav(page, '对话').locator('.nav-badge')).toHaveCount(0);
  await page.keyboard.press('Escape');
  await expect(inline.getByText('已处理', { exact: true })).toBeVisible();
  await inline.getByText('已处理', { exact: true }).click();
  await expect(inline.getByText('已允许归档')).toBeVisible();
  await expect(page.getByText('已按你的选择完成归档。')).toBeVisible();

  await send(page, '请选择选项');
  await approvals(page).getByRole('button', { name: '提交', exact: true }).click();
  await expect(approvals(page)).toBeVisible();
  await approvals(page).getByRole('button', { name: '工作记录', exact: true }).click();
  await expect(approvals(page).getByRole('button', { name: '✓ 工作记录' })).toBeVisible();
  await approvals(page).getByRole('textbox', { name: '文字答复' }).fill('先归档工作记录');
  await approvals(page).getByRole('button', { name: '回复', exact: true }).click();
  await expect(approvals(page)).toHaveCount(0);

  await send(page, '需要确认');
  await expect(approvals(page).getByText('归档前需要确认')).toBeVisible();
  await stopAll(page).click();
  await expect(approvals(page)).toHaveCount(0);
  await expect(inline.getByText('请求已结束', { exact: true })).toBeVisible();

  await send(page, '请等一下');
  await expect(page.getByText('正在处理，可以停止。')).toBeVisible();
  await stopAll(page).click();
  await expect(inline.getByText('已停止', { exact: true })).toHaveCount(2);
  await send(page, '模拟回复失败');
  await expect(page.getByRole('alert')).toHaveText('测试回复失败。');
});

test('keeps idle chat full-width and fits all eight views in both themes at both window sizes', async ({ launch }, info) => {
  test.setTimeout(90_000);
  const { app, page } = await launch();
  await expect(composer(page)).toBeEnabled();
  await send(page, '帮我检查备份状态');
  await expect(page.getByText('一切正常', { exact: true })).toBeVisible();
  await rail(page).getByRole('button', { name: '查看任务', exact: true }).click();
  const task = page.locator('.task-card').filter({ has: page.getByRole('heading', { name: '任务 #4', exact: true }) });
  await task.getByRole('button', { name: '取消任务', exact: true }).click();
  await page.getByRole('dialog').getByRole('button', { name: '取消任务', exact: true }).click();
  await expect(task).toHaveCount(0);
  await expect(page.locator('.toast')).toHaveCount(0);

  const examples = [
    ['chat', '对话', '一切正常'],
    ['tasks', '任务', '任务 #7'],
    ['claude', 'Claude Code', '整理读书笔记索引'],
    ['memory', '记忆', '记忆索引'],
    ['records', '记录', 'Telegram 会话'],
    ['mcp', 'MCP', '当前对话已加载的工具'],
    ['channels', '通道', '始终开启'],
    ['settings', '设置', 'cortana-test-model'],
  ] as const;
  for (const theme of ['light', 'dark'] as const) {
    await setTheme(page, theme);
    for (const [width, height] of [[1120, 760], [760, 540]] as const) {
      await resize(app, page, width, height);
      for (const [id, label, example] of examples) {
        await openView(page, label);
        if (id === 'chat') await expect(composer(page)).toBeEnabled();
        else await expect(page.getByRole('heading', { name: label, exact: true })).toBeVisible();
        await expect(page.getByText(example, { exact: true }).first()).toBeVisible();
        await expect(page.locator('.sidebar, .window-header')).toHaveCount(0);
        const geometry = await workspaceGeometry(page);
        expect(geometry.header.height).toBe(id === 'chat' ? 40 : 48);
        expect(geometry.header.border).toBe(id === 'chat' ? '0px' : '1px');
        expect(geometry.header.firstButtonLeft).toBeGreaterThanOrEqual(76);
        expect(geometry.header.centerOffset).toBeLessThanOrEqual(0.5);
        expect(geometry.frame).toEqual({ left: 0, width, bottom: height });
        expect(geometry.overflow).toBeLessThanOrEqual(1);
        expect(geometry.workspace).toBeLessThanOrEqual(10);
        expect(geometry.progress).toBeLessThanOrEqual(9);

        const screenshot = (name: string) => page.screenshot({
          path: info.outputPath(theme, `${width}x${height}`, `${name}.png`), animations: 'disabled',
        });
        if (id === 'chat') {
          await expect(rail(page)).toHaveCount(0);
          await expect(page.locator('.chat-topbar-activity')).toHaveCount(0);
          await expect(page.getByRole('heading', { name: '对话', exact: true })).toHaveCount(0);
          await expect(page.locator('.chat-scroll')).toHaveCSS('width', `${width}px`);
          await screenshot('chat-idle');
          await openMenu(page);
          await expect(featureNav(page).getByRole('button')).toHaveCount(8);
          const menu = await page.locator('.feature-menu').boundingBox();
          const settings = await nav(page, '设置').boundingBox();
          expect(menu?.x).toBe(80);
          expect(menu?.y).toBe(42);
          expect(settings!.y + settings!.height).toBeLessThanOrEqual(height);
          await screenshot('feature-menu');
          await page.keyboard.press('Escape');
          await expect(featureNav(page)).toHaveCount(0);
        } else {
          await screenshot(id);
        }
      }
    }
  }
  await page.reload();
  await expect(composer(page)).toBeEnabled();
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
});

test('docks replies, queue, tasks and approvals, then shows the approval overlay and activity pill in a narrow window', async ({ launch }, info) => {
  const { app, page } = await launch();
  await setTheme(page, 'light');
  await openView(page, '对话');
  await expect(composer(page)).toBeEnabled();
  await expectRailPlacement(page, 'docked');
  await expect(rail(page).getByRole('region', { name: '后台任务' }).getByRole('heading', { name: '任务 #4' })).toBeVisible();
  const replies = rail(page).getByRole('region', { name: '正在回复' });
  for (const name of ['第一条', '第二条']) await send(page, '并行 ' + name);
  await expect(replies.getByRole('button', { name: '停止此回复' })).toHaveCount(2);

  await resize(app, page, 760, 540);
  await expect(rail(page)).toHaveCount(0);
  await expect(activityPill(page)).toHaveText('2 条回复中');
  await expect(page.locator('.chat-topbar').getByRole('button', { name: '停止', exact: true })).toHaveCount(1);
  await resize(app, page, 1120, 760);
  await expectRailPlacement(page, 'docked');
  await rail(page).getByRole('button', { name: '收起活动栏' }).click();
  await expect(activityPill(page)).toHaveText('2 条回复中');
  await send(page, '第三条需要确认');
  await expect(approvals(page).getByText('归档前需要确认')).toBeVisible();
  await send(page, '并行 第四条');
  await expect(replies.getByRole('button', { name: '停止此回复' })).toHaveCount(4);
  await expect(replies.locator('.activity-queued')).toHaveCount(0);
  await send(page, '/mcp');
  await expect(replies).toContainText('4 条进行中 · 1 条排队');
  await expect(replies.locator('.activity-queued')).toContainText('/mcp');
  await expect(replies.locator('.activity-state').filter({ hasText: '等待确认' })).toHaveCount(1);
  await expect(stopAll(page)).toHaveCount(1);
  await expect(activityPill(page)).toHaveCount(0);
  await expectRailPlacement(page, 'docked');
  await expectAttachmentDrop(page, 'docked');
  const docked = await workspaceGeometry(page);
  expect(docked.workspace).toBeLessThanOrEqual(10);
  expect(docked.progress).toBeLessThanOrEqual(9);
  expect(docked.overflow).toBeLessThanOrEqual(1);
  await page.screenshot({ path: info.outputPath('activity-docked-light-1120x760.png'), animations: 'disabled' });
  await page.evaluate(() => { document.documentElement.dataset.theme = 'dark'; });
  await page.screenshot({ path: info.outputPath('activity-docked-dark-1120x760.png'), animations: 'disabled' });

  await resize(app, page, 1440, 900);
  await page.evaluate(() => { document.documentElement.dataset.theme = 'light'; });
  await expectRailPlacement(page, 'docked');
  await expectAttachmentDrop(page, 'docked');
  const wide = await workspaceGeometry(page);
  expect(wide.workspace).toBeLessThanOrEqual(10);
  expect(wide.progress).toBeLessThanOrEqual(9);
  expect(wide.overflow).toBeLessThanOrEqual(1);
  await page.screenshot({ path: info.outputPath('activity-docked-light-1440x900.png'), animations: 'disabled' });
  await page.evaluate(() => { document.documentElement.dataset.theme = 'dark'; });

  await resize(app, page, 760, 540);
  await expectRailPlacement(page, 'overlay');
  await expectAttachmentDrop(page, 'overlay');
  const overlay = await workspaceGeometry(page);
  expect(overlay.overflow).toBeLessThanOrEqual(1);
  expect(overlay.header.firstButtonLeft).toBeGreaterThanOrEqual(76);
  await expect(approvals(page).getByRole('textbox', { name: '文字答复' })).toBeVisible();
  await page.screenshot({ path: info.outputPath('activity-approval-dark-760x540.png'), animations: 'disabled' });
  await page.evaluate(() => { document.documentElement.dataset.theme = 'light'; });
  await page.screenshot({ path: info.outputPath('activity-approval-light-760x540.png'), animations: 'disabled' });

  await page.locator('.chat-scroll').evaluate((node) => { node.scrollTop = 0; });
  const jumpButton = page.getByRole('button', { name: '回到底部' });
  await expect(jumpButton).toBeVisible();
  const jumpHit = await jumpButton.evaluate((node) => {
    const rect = node.getBoundingClientRect();
    const hit = document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2);
    return {
      inViewport: rect.left >= 0 && rect.top >= 0 && rect.right <= window.innerWidth && rect.bottom <= window.innerHeight,
      ok: !!hit && (hit === node || node.contains(hit)),
    };
  });
  expect(jumpHit).toEqual({ inViewport: true, ok: true });
  await jumpButton.click();

  const timeline = page.getByLabel('对话消息');
  const longMessage = '窄窗验证长消息\n' +
    '这是一段用来验证窄窗活动栏展开时输入区与发送按钮不被遮挡且长消息排版不会横向溢出的连续文本。'.repeat(3);
  await composer(page).fill(longMessage);
  await expectComposerAccessible(page);
  await page.locator('.send-button').click();
  await expect(composer(page)).toHaveValue('');
  await expect(timeline.locator('.owner').filter({ hasText: '窄窗验证长消息' })).toContainText('排队中');
  expect((await workspaceGeometry(page)).overflow).toBeLessThanOrEqual(1);
  await replies.locator('.activity-queued').filter({ hasText: '窄窗验证长消息' })
    .getByRole('button', { name: '取消排队', exact: true }).click();
  await expect(timeline.locator('.owner').filter({ hasText: '窄窗验证长消息' })).toContainText('已停止');

  await page.keyboard.press('Meta+k');
  await expect(featureNav(page)).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(menuTrigger(page)).toBeFocused();
  await expect(rail(page)).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(rail(page)).toHaveCount(0);
  await expect(activityPill(page)).toHaveClass(/warning/);
  await expect(activityPill(page)).toHaveText('等你确认 1');
  await expect(stopAll(page)).toHaveCount(1);
  await page.screenshot({ path: info.outputPath('activity-collapsed-760x540.png'), animations: 'disabled' });
  await activityPill(page).click();
  await expect(approvals(page)).toBeVisible();
  await rail(page).getByRole('button', { name: '收起活动栏' }).click();
  await expect(activityPill(page)).toBeFocused();
  await page.getByRole('button', { name: '等待确认 · 见右侧' }).click();
  await expect(approvals(page)).toBeFocused();

  await replies.getByRole('button', { name: '取消排队', exact: true }).click();
  await expect(timeline.locator('.owner').filter({ hasText: '/mcp' })).toContainText('已停止');
  await replies.locator('.activity-reply').filter({ hasText: '并行 第一条' })
    .getByRole('button', { name: '停止此回复', exact: true }).click();
  await expect(replies).toContainText('3 条进行中');
  await expect(timeline.locator('.progress[data-status="running"]')).toHaveCount(3);
  await stopAll(page).click();
  await expect(approvals(page)).toHaveCount(0);
  await expect(stopAll(page)).toHaveCount(0);
});

test('opens the feature menu with click or Command+K and navigates with focus, shortcuts and back', async ({ launch }) => {
  const { page } = await launch();
  const trigger = menuTrigger(page);
  const back = page.getByRole('button', { name: '返回对话', exact: true });
  await expect(composer(page)).toBeEnabled();
  await expect(trigger).toHaveAttribute('aria-expanded', 'false');
  await page.keyboard.press('Meta+k');
  await expect(nav(page, '对话')).toBeFocused();
  await expect(nav(page, '对话')).toHaveAttribute('aria-current', 'page');
  await expect(trigger).toHaveAttribute('aria-controls', await page.locator('.feature-menu').getAttribute('id') ?? '');
  await page.keyboard.press('ArrowUp');
  await expect(nav(page, '设置')).toBeFocused();
  await page.keyboard.press('ArrowDown');
  await expect(nav(page, '对话')).toBeFocused();
  await page.keyboard.press('End');
  await expect(nav(page, '设置')).toBeFocused();
  await page.keyboard.press('Home');
  await page.keyboard.press('ArrowDown');
  await expect(nav(page, '任务')).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(page.locator('.view-header').getByRole('heading', { name: '任务', exact: true })).toBeVisible();
  await expect(featureNav(page)).toHaveCount(0);

  await openMenu(page);
  await expect(nav(page, '任务')).toBeFocused();
  expect(await page.locator('.feature-menu').boundingBox()).toMatchObject({ x: 80, y: 50 });
  await page.keyboard.press('Escape');
  await expect(trigger).toBeFocused();
  await expect(back).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(composer(page)).toBeEnabled();
  await openMenu(page);
  await composer(page).click();
  await expect(featureNav(page)).toHaveCount(0);

  await openMenu(page);
  await page.keyboard.press('Meta+,');
  await expect(featureNav(page)).toHaveCount(0);
  await expect(page.locator('.view-header').getByRole('heading', { name: '设置', exact: true })).toBeVisible();
  const appearance = page.getByRole('combobox', { name: '外观' });
  await appearance.focus();
  await page.keyboard.press('Escape');
  await expect(appearance).toBeFocused();
  await back.click();
  await expect(composer(page)).toBeEnabled();

  await openMenu(page);
  await page.keyboard.press('ArrowDown');
  await page.keyboard.press('ArrowDown');
  await expect(nav(page, 'Claude Code')).toBeFocused();
  await page.keyboard.press('Space');
  await expect(page.locator('.view-header').getByRole('heading', { name: 'Claude Code', exact: true })).toBeVisible();
  await expect(featureNav(page)).toHaveCount(0);
  await page.keyboard.press('Meta+k');
  await expect(nav(page, 'Claude Code')).toBeFocused();
  await page.keyboard.press('Meta+k');
  await expect(featureNav(page)).toHaveCount(0);
  await expect(trigger).toBeFocused();
  await openMenu(page);
  await page.keyboard.press('Meta+1');
  await expect(composer(page)).toBeEnabled();
  await expect(featureNav(page)).toHaveCount(0);
});

test('performs task, memory, transcript, and MCP actions', async ({ launch }) => {
  const { page } = await launch();
  await expect(composer(page)).toBeEnabled();
  await page.keyboard.press('Meta+2');
  await expect(page.getByRole('heading', { name: '任务', exact: true })).toBeVisible();
  await expect(page.locator('.task-card').filter({ has: page.getByRole('heading', { name: '任务 #4', exact: true }) })
    .locator('.card-subtitle')).toHaveText('桌面 · 后台');
  await expect(page.getByText('Telegram · 定时 · 每天', { exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: '取消任务', exact: true })).toHaveCount(1);
  await page.getByRole('button', { name: '取消任务', exact: true }).click();
  await page.keyboard.press('Escape');
  await expect(page.getByRole('dialog')).toHaveCount(0);
  await page.getByRole('button', { name: '取消任务', exact: true }).click();
  await page.getByRole('dialog').getByRole('button', { name: '取消任务', exact: true }).click();
  await expect(page.getByRole('heading', { name: '任务 #4', exact: true })).toHaveCount(0);

  await openView(page, '记忆');
  await page.getByRole('link', { name: '每周备份' }).click();
  await expect(page.getByRole('heading', { name: '核对清单' })).toBeVisible();
  await page.getByRole('textbox', { name: '搜索记忆' }).fill('离线副本');
  await expect(page.getByRole('button', { name: '备份.md' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'MEMORY.md' })).toHaveCount(0);
  await page.getByRole('button', { name: '立即整理记忆' }).click();
  await expect(page.getByRole('button', { name: '正在整理…' })).toBeDisabled();
  await expect(page.getByText('已整理记忆：核对了 3 条记录，更新了 1 份笔记。')).toBeVisible();

  await openView(page, '记录');
  await expect(page.getByText('上下文分隔', { exact: true })).toBeAttached();
  await expect(page.getByText('{"status":"ok","steps":2}')).toHaveCount(0);
  await page.getByRole('checkbox', { name: '显示事件' }).check();
  await expect(page.getByText('{"status":"ok","steps":2}')).toBeAttached();
  await page.getByRole('button', { name: '更早', exact: true }).click();
  await expect(page.getByText('历史记录 1', { exact: true })).toBeAttached();
  await page.getByRole('button', { name: '较新', exact: true }).click();
  await expect(page.getByText('上下文分隔', { exact: true })).toBeAttached();
  await page.getByRole('textbox', { name: '搜索记录' }).fill('备份');
  await page.getByRole('button', { name: '搜索', exact: true }).click();
  await expect(page.locator('mark').first()).toHaveText('备份');
  await page.locator('.hit').first().click();
  await expect(page.locator('.highlight-entry')).toBeVisible();
  await expect(page.locator('.highlight-entry mark').first()).toHaveText('备份');
  const jumpLayout = await page.evaluate(() => {
    const entry = document.querySelector('.highlight-entry')!;
    const title = document.querySelector('.reader-title')!.getBoundingClientRect();
    const pager = document.querySelector('.pager')!.getBoundingClientRect();
    const rect = entry.getBoundingClientRect();
    return {
      top: rect.top, bottom: rect.bottom, titleBottom: title.bottom, pagerTop: pager.top,
      scrollMarginBottom: getComputedStyle(entry).scrollMarginBottom,
    };
  });
  expect(jumpLayout.scrollMarginBottom).toBe('64px');
  expect(jumpLayout.top).toBeGreaterThanOrEqual(jumpLayout.titleBottom - 1);
  expect(jumpLayout.bottom).toBeLessThanOrEqual(jumpLayout.pagerTop + 1);
  await expect(page.getByText('上下文整理', { exact: true })).toBeAttached();
  await expect(page.getByRole('complementary', { name: '记录来源' }).getByRole('button', { name: /^桌面 / })).toHaveCount(1);

  await openView(page, 'MCP');
  await expect(page.getByText('notes__find_note')).toBeVisible();
  await page.getByRole('button', { name: '撤销全部', exact: true }).click();
  await page.getByRole('dialog').getByRole('button', { name: '撤销全部', exact: true }).click();
  await expect(page.getByText('calendar/example.invalid', { exact: true })).toHaveCount(0);
  await page.getByRole('button', { name: '登录', exact: true }).click();
  await expect(page.getByLabel('对话消息').getByText('/mcp login calendar', { exact: true })).toBeVisible();

  await openView(page, 'MCP');
  await page.getByRole('button', { name: '发现提示词', exact: true }).click();
  await page.getByText('工作小结', { exact: true }).click();
  await page.getByRole('textbox', { name: /team/ }).fill('核心 "一组"');
  await page.getByRole('button', { name: '在对话中运行' }).click();
  await expect(page.getByLabel('对话消息').getByText('/mcp prompt notes standup team="核心 \\"一组\\""', { exact: true })).toBeVisible();
});

test('shows an automatic retry, recovers from backend exit and supports immediate manual restart', async ({ launch }) => {
  const { page, app, close, data, config } = await launch({ invalid: true, worker: true });
  await expect(page.getByRole('heading', { name: 'Cortana 启动失败' })).toBeVisible();
  await expect(page.getByRole('button', { name: '打开配置文件' })).toBeVisible();
  await expect(page.locator('.chat-topbar')).toHaveCSS('height', '40px');
  await openView(page, '设置');
  await expect(page.locator('.view-header').getByRole('heading', { name: '设置', exact: true })).toBeVisible();
  await expect(page.locator('.view-header').getByRole('button', { name: '重启后端', exact: true })).toBeEnabled();
  await page.getByRole('button', { name: '返回对话', exact: true }).click();
  await writeFile(config, '# recovered fixture\n');
  await expect(composer(page)).toBeEnabled();
  const readPid = async (kind: string) => Number(await readFile(join(data, `fake-${kind}.pid`), 'utf8'));
  const first = [await readPid('backend'), await readPid('worker')];
  const phases = await page.evaluateHandle(() => {
    const phases: string[] = [];
    const unsubscribe = window.cortana.subscribe((message) => {
      if (message.type === 'backend' && message.state.retryAt) phases.push(message.state.phase);
    });
    return { phases, unsubscribe };
  });
  await send(page, '模拟连接中断');
  await page.keyboard.press('Meta+8');
  await expect(page.getByText(/已断开 · [1-9]\d* 秒后重试/)).toBeVisible();
  await expect.poll(() => first.every((pid) => !running(pid))).toBe(true);
  await expect(page.getByText('已连接', { exact: true })).toBeVisible();
  expect(await phases.evaluate(({ phases, unsubscribe }) => { unsubscribe(); return phases; })).toContain('exited');
  const second = [await readPid('backend'), await readPid('worker')];
  expect(second[0]).not.toBe(first[0]);
  await openView(page, '通道');
  await expect(telegram(page).getByText('运行中 · @cortana_fixture_bot', { exact: true })).toBeVisible();
  await openView(page, '设置');
  await page.getByRole('button', { name: '重启后端' }).click();
  await expect.poll(() => readPid('backend')).not.toBe(second[0]);
  await expect(page.getByText('已连接', { exact: true })).toBeVisible();
  await expect.poll(() => second.every((pid) => !running(pid))).toBe(true);
  const pids = [app.process().pid!, await readPid('backend'), await readPid('worker')];
  expect(pids.every(running)).toBe(true);
  await close();
  await expect.poll(() => pids.every((pid) => !running(pid))).toBe(true);
});

test('shows every channel state, owner badge, runtime facts and diagnostics', async ({ launch }) => {
  const { page, data } = await launch();
  await expect(composer(page)).toBeEnabled();
  await page.keyboard.press('Meta+7');
  await expect(page.getByRole('heading', { name: '通道', exact: true })).toBeVisible();
  const card = telegram(page);
  await expect(page.getByRole('article', { name: '桌面' }).getByText('始终开启')).toBeVisible();
  await expect(card.getByText('运行中 · @cortana_fixture_bot', { exact: true })).toBeVisible();
  await expect(card.getByText('1 人', { exact: true })).toBeVisible();
  await expect(card.getByText('已使用', { exact: true })).toBeVisible();
  await expect(page.getByText('fixture-proxy.invalid', { exact: false })).toHaveCount(0);
  await expectChannelAlerts(page, 0);
  await channelState(page, 'starting');
  await expect(card.getByText('正在连接', { exact: true })).toBeVisible();
  await channelState(page, 'stopping');
  await expect(card.getByText('正在停止', { exact: true })).toBeVisible();
  await channelState(page, 'retrying', { detail: '测试网络超时。' });
  await expect(card.getByText(/网络重试中 · \d+ 秒后/)).toBeVisible();
  await expect(card.getByText('测试网络超时。', { exact: true })).toBeVisible();
  await expectChannelAlerts(page, 0);
  await card.getByRole('button', { name: '查看诊断' }).click();
  await expect(card.locator('.channel-diagnostics')).toContainText('测试网络超时。');
  await card.getByRole('button', { name: '收起诊断' }).click();
  await card.getByRole('button', { name: '立即重试' }).click();
  await expect(card.getByText('运行中 · @cortana_fixture_bot')).toBeVisible();

  await channelState(page, 'external');
  await expect(card.getByText('由命令行运行 · PID 12345', { exact: true })).toBeVisible();
  await expect(card.getByText(/^命令行 PID 12345 · 已运行/)).toBeVisible();
  await expect(card.getByText('Ctrl-C', { exact: true })).toBeVisible();
  await expect(card.getByText(/这里会自动接管/)).toBeVisible();
  await expect(card.getByRole('button', { name: /结束进程|停止进程/ })).toHaveCount(0);
  await expectChannelAlerts(page, 1);
  await channelState(page, 'external', { host: 'legacy', enabled: false });
  await expect(card.getByText('旧版进程 · PID 12345', { exact: true })).toBeVisible();
  await expectChannelAlerts(page, 0);

  await channelState(page, 'conflict');
  await expect(card.getByText('冲突', { exact: true })).toBeVisible();
  await expect(card.getByText(/另一个程序正在使用这个 bot token/)).toBeVisible();
  await expectChannelAlerts(page, 1);
  await card.getByRole('button', { name: '重试', exact: true }).click();
  await expect(card.getByText('运行中 · @cortana_fixture_bot')).toBeVisible();
  await expectChannelAlerts(page, 0);

  await channelState(page, 'failed', { detail: 'Telegram Bot API 返回 401 Unauthorized。' });
  await expect(card.getByText('启动失败', { exact: true })).toBeVisible();
  await expect(card.getByRole('button', { name: '更新 token' })).toBeVisible();
  await expectChannelAlerts(page, 1);
  await channelState(page, 'failed', { detail: '该 bot 配置了 webhook。' });
  await expect(card.getByText(/移除 webhook/)).toBeVisible();
  await expect(card.getByRole('button', { name: '重试' })).toHaveCount(0);
  await expect(card.getByRole('button', { name: '更新 token' })).toHaveCount(0);
  await channelState(page, 'future_state');
  await expect(card.getByText('未知状态', { exact: true })).toBeVisible();
  await channelState(page, 'disabled', { configured: false });
  await expect(card.getByText('已停用', { exact: true })).toBeVisible();
  await expect(toggle(page)).toBeDisabled();
  await card.getByRole('button', { name: '设置 Telegram' }).click();
  await expect(card.getByLabel('Bot token')).toHaveValue('');
  await expect(card.getByLabel('Bot token')).not.toHaveAttribute('placeholder');
  await card.getByRole('button', { name: '取消' }).click();
  await expectChannelAlerts(page, 0);

  await channelState(page, 'running', { pending_reload: true, diskChange: true });
  await expect(card.getByText('配置文件中的 Telegram 设置已更改')).toBeVisible();
  await card.getByRole('button', { name: '应用' }).click();
  await expect(card.getByRole('button', { name: '应用' })).toHaveCount(0);
  expect(await requests(data)).toEqual(Array.from({ length: 3 }, () => ({ method: 'channel_restart', name: 'telegram' })));
  await page.keyboard.press('Meta+8');
  await expect(page.getByRole('heading', { name: '设置', exact: true })).toBeVisible();
  await expect(page.getByRole('switch', { name: '登录时启动（在后台）' })).toBeDisabled();
  const confirmQuit = page.getByRole('switch', { name: '退出时确认' });
  await expect(confirmQuit).toBeChecked();
  await confirmQuit.click();
  await expect(confirmQuit).not.toBeChecked();
  await page.reload();
  await openView(page, '设置');
  await expect(confirmQuit).not.toBeChecked();
});

test('confirms disabling Telegram and only saves changed schema values', async ({ launch }) => {
  const { page, data } = await launch();
  const card = telegram(page);
  await openView(page, '通道');
  await expect(toggle(page)).toBeChecked();
  await toggle(page).click();
  let confirmation = page.getByRole('dialog', { name: '停用 Telegram' });
  await expect(confirmation).toContainText('停用会暂停 Telegram 消息处理。重新启用后，进行中的任务会接着做。');
  await confirmation.getByRole('button', { name: '取消' }).click();
  await expect(toggle(page)).toBeChecked();
  await toggle(page).click();
  confirmation = page.getByRole('dialog', { name: '停用 Telegram' });
  await confirmation.getByRole('button', { name: '停用', exact: true }).click();
  await expect(toggle(page)).not.toBeChecked();
  await expect(card.getByText('已停用')).toBeVisible();
  await toggle(page).click();
  await expect(toggle(page)).toBeChecked();
  await expect(card.getByText('运行中 · @cortana_fixture_bot')).toBeVisible();
  await expect(page.getByRole('dialog')).toHaveCount(0);

  await card.getByRole('button', { name: '编辑设置' }).click();
  const token = card.getByLabel('Bot token');
  await expect(token).toHaveValue('');
  await expect(token).toHaveAttribute('placeholder', '已设置 · 留空则不修改');
  const user = card.getByLabel('允许的用户 ID');
  await user.fill('1.25');
  await user.press('Enter');
  await expect(card.getByRole('alert')).toHaveText('请输入整数。');
  await user.fill('100000002');
  await card.getByRole('button', { name: '添加', exact: true }).click();
  await card.getByText('高级', { exact: true }).click();
  await card.getByLabel('API 地址').clear();
  await card.getByRole('button', { name: '保存并应用' }).click();
  await expect(card.getByRole('status')).toHaveText('已保存 · 正在重新连接');
  await expect(card.getByText('2 人', { exact: true })).toBeVisible();
  expect(await requests(data)).toEqual([
    { method: 'channel_update', name: 'telegram', revision: 'sha256:fixture-1', enabled: false },
    { method: 'channel_update', name: 'telegram', revision: 'sha256:fixture-2', enabled: true },
    { method: 'channel_update', name: 'telegram', revision: 'sha256:fixture-3',
      settings: { allowed_users: [100000001, 100000002], api_base: null }, verify: true },
  ]);
  await card.getByRole('button', { name: '编辑设置' }).click();
  await expect(token).toHaveValue('');
});

test('handles verification and revision errors across IPC without echoing or retaining a token', async ({ launch }) => {
  const { page, data } = await launch();
  const card = telegram(page);
  await openView(page, '通道');
  const edit = card.getByRole('button', { name: '编辑设置' });
  await edit.click();
  const token = card.getByLabel('Bot token');
  const save = card.getByRole('button', { name: '保存并应用' });
  const rejected = '123456:TEST-rejected';
  await token.fill(rejected);
  await card.getByRole('button', { name: '显示', exact: true }).click();
  await expect(token).toHaveAttribute('type', 'text');
  await card.getByRole('button', { name: '隐藏', exact: true }).click();
  await expect(token).toHaveAttribute('type', 'password');
  await save.click();
  await expect(card.getByRole('button', { name: '正在验证 token…' })).toBeDisabled();
  await expect(card.getByRole('alert')).toHaveText('Telegram 拒绝了这个 token');
  const logs = await page.evaluate(() => window.cortana.logs());
  expect(logs.lines.join('\n')).not.toContain(rejected);
  expect(await readFile(logs.path, 'utf8')).not.toContain(rejected);
  await card.getByRole('button', { name: '取消', exact: true }).click();
  await edit.click();
  await expect(token).toHaveValue('');
  const unreachable = '123456:TEST-unreachable';
  await token.fill(unreachable);
  await save.click();
  await expect(card.getByRole('alert')).toHaveText('无法连接 Telegram 验证');
  await card.getByRole('button', { name: '仍然保存' }).click();
  await expect(card.getByRole('status')).toHaveText('已保存 · 正在重新连接');
  await edit.click();
  await expect(token).toHaveValue('');
  expect((await requests(data)).slice(-2)).toEqual([true, false].map((verify) => ({
    method: 'channel_update', name: 'telegram', revision: 'sha256:fixture-1', settings: { token: '<provided>' }, verify,
  })));

  await token.fill('123456:TEST-stale');
  await channelState(page, 'running', { diskChange: true });
  await save.click();
  await expect(card.getByRole('alert')).toHaveText('配置文件已在别处修改，已刷新，请重试');
  await expect(token).toHaveValue('');
  await token.fill('123456:TEST-fresh');
  await save.click();
  await expect(card.getByRole('status')).toHaveText('已保存 · 正在重新连接');
  expect((await requests(data)).slice(-2).map(({ revision }) => revision)).toEqual(['sha256:fixture-2', 'sha256:fixture-3']);
  const audit = await readFile(join(data, 'fake-channel-requests.jsonl'), 'utf8');
  expect(audit).not.toMatch(/TEST-(rejected|unreachable|stale|fresh)/);

  await channelState(page, 'running', { config_error: '示例配置无效\ntoken = "123456:TEST-placeholder"' });
  await openView(page, '设置');
  await openView(page, '通道');
  await expect(page.getByRole('alert')).toHaveText('示例配置无效 token = [已隐藏]');
});
