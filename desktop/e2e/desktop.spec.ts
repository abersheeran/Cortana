import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { _electron, expect, test as base, type ElectronApplication, type Locator, type Page } from '@playwright/test';

type Session = { app: ElectronApplication; page: Page; data: string; config: string; close: () => Promise<void> };
type Launch = (options?: { invalid?: boolean; worker?: boolean; taskSubsteps?: boolean | 'crowded'; scene?: 'empty' | 'small' | 'large' }) => Promise<Session>;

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
    if (process.platform === 'win32') base.setTimeout(150_000);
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
      await use(async ({ invalid = false, worker = false, taskSubsteps = false, scene = '' } = {}) => {
        await writeFile(config, invalid ? '# invalid fixture\n' : '# isolated test config\n');
        app = await _electron.launch({
          args: process.platform === 'win32'
            ? ['--force-device-scale-factor=1', '--disable-backgrounding-occluded-windows',
                '--disable-renderer-backgrounding', '--disable-features=CalculateNativeWinOcclusion', resolve('.')]
            : [resolve('.')],
          cwd: resolve('.'),
          chromiumSandbox: true,
          timeout: 25_000,
          env: {
            ...(process.platform === 'win32' ? {
              SystemRoot: process.env.SystemRoot!, USERPROFILE: home, TEMP: root, TMP: root,
              LOCALAPPDATA: home, APPDATA: home, WINDIR: process.env.WINDIR!,
            } : {}),
            HOME: home,
            TMPDIR: root,
            CORTANA_DESKTOP_E2E: '1',
            CORTANA_DESKTOP_USER_DATA: join(root, 'electron'),
            CORTANA_BIN: resolve('e2e/fake-backend.mjs'),
            CORTANA_CONFIG: config,
            CORTANA_FAKE_DATA: data,
            CORTANA_FAKE_SCENE: scene,
            CORTANA_FAKE_WORKER: worker ? '1' : '0',
            CORTANA_FAKE_TASK_SUBSTEPS: taskSubsteps === 'crowded' ? 'crowded' : taskSubsteps ? '1' : '0',
            https_proxy: 'http://fixture-proxy.invalid:9000',
            PATH: process.platform === 'win32' ? process.env.PATH! : dirname(process.execPath) + ':/usr/bin:/bin',
          },
        });
        app.context().on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
        app.context().on('weberror', (error) => errors.push(error.error().message));
        const page = await app.firstWindow();
        if (process.platform === 'win32') await resize(app, page, 1120, 760);
        return { app, page, data, config, close };
      });
      expect(errors).toEqual([]);
    } finally {
      try {
        await close();
      } finally {
        await rm(root, { recursive: true, force: true, maxRetries: 4 });
      }
    }
  },
});

const windowInset = process.platform === 'win32' ? 12 : 80;
const headerInset = process.platform === 'win32' ? 12 : 76;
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

async function menuBounds(page: Page) {
  const menu = page.locator('.feature-menu');
  await menu.evaluate(async (node) => {
    await Promise.all(node.getAnimations().map((animation) => animation.finished));
  });
  return menu.boundingBox();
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
  await app.evaluate(({ BrowserWindow }, [w, h]) => BrowserWindow.getAllWindows()[0].setContentSize(w, h), [width, height]);
  await expect.poll(() => page.evaluate(() => [innerWidth, innerHeight])).toEqual([width, height]);
  await page.evaluate(() => new Promise(requestAnimationFrame));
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
    const button = (header.querySelector('button') ?? workspace.querySelector('.sidebar-bar button'))!.getBoundingClientRect();
    const depth = (element: Element) => {
      let depth = 1;
      for (let parent = element.parentElement; parent && parent.id !== 'root'; parent = parent.parentElement) depth++;
      return depth;
    };
    const elements = [...workspace.querySelectorAll('*')].filter((element) => !element.closest('.prose, svg'));
    const scrollers = [document.documentElement, workspace, ...workspace.querySelectorAll(
      '.pane-scroll, .split-nav, .split-reader, .chat-scroll, .progress, .step-io, .step-text, .activity-body, .feature-menu, ' +
      '.sidebar-body, .view-header, .chat-topbar, .composer, .work-toolbar, .task-card, .activity-task, .activity-task-monitor, .file-toolbar',
    )];
    const stepIndexOffset = Math.max(0, ...[...workspace.querySelectorAll('.progress[data-open="true"]')].map((card) => {
      const lefts = [...card.querySelectorAll('.step-index')].map((node) => node.getBoundingClientRect().left);
      return lefts.length > 1 ? Math.max(...lefts) - Math.min(...lefts) : 0;
    }));
    return {
      workspace: Math.max(...elements.map(depth)),
      progress: Math.max(0, ...elements.filter((element) => element.closest('.progress')).map(depth)),
      overflow: Math.max(...scrollers.map((element) => element.scrollWidth - element.clientWidth)),
      overflowing: scrollers.filter((el) => el.scrollWidth > el.clientWidth + 1).map((el) => ({
        name: el.className, width: el.clientWidth, content: el.scrollWidth,
        children: [...el.children].filter((c) => c.getBoundingClientRect().right > el.getBoundingClientRect().right)
          .slice(0, 3).map((c) => [c.className, c.getBoundingClientRect().right]),
      })),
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

async function expectRailPlacement(page: Page, mode: 'docked' | 'overlay', expectedWidth = 304) {
  await expect(rail(page)).toBeVisible();
  await expect(rail(page)).toHaveCSS('position', mode === 'docked' ? 'static' : 'relative');
  const size = await rail(page).evaluate((node) => {
    const chat = node.closest('.chat-surface')!;
    const surface = chat.getBoundingClientRect();
    const box = node.getBoundingClientRect();
    const conversation = chat.querySelector('.chat-scroll')!.getBoundingClientRect();
    const input = chat.querySelector('.composer')!.getBoundingClientRect();
    const header = chat.querySelector('.chat-topbar')!.getBoundingClientRect();
    return {
      titleGap: Math.abs(box.top - header.bottom),
      chatWidth: surface.width, railWidth: box.width, conversationWidth: conversation.width,
      leftEdge: Math.abs(conversation.left - surface.left), rightEdge: Math.abs(box.right - surface.right),
      topEdge: Math.abs(box.top - surface.top), bottomEdge: Math.abs(box.bottom - surface.bottom),
      conversationHeight: conversation.height, gap: box.left - conversation.right,
      composerGap: box.left - input.right, composerTopGap: input.top - box.bottom,
    };
  });
  const sheet = mode === 'overlay' && size.chatWidth < 680;
  expect(size.leftEdge).toBeLessThanOrEqual(0.5);
  expect(size.conversationHeight).toBeGreaterThan(0);
  if (mode === 'docked') {
    expect(Math.max(size.topEdge, size.bottomEdge, size.rightEdge)).toBeLessThanOrEqual(0.5);
    expect(size.railWidth).toBe(expectedWidth);
    expect(Math.abs(size.gap)).toBeLessThanOrEqual(0.5);
    expect(size.composerGap).toBeGreaterThan(0);
  } else {
    expect(size.rightEdge).toBe(8);
    expect(size.railWidth).toBe(sheet ? size.chatWidth - 16 : 312);
    const heading = (await rail(page).locator('.activity-header').boundingBox())!;
    const body = (await rail(page).locator('.activity-body').boundingBox())!;
    expect(Math.abs(body.y - heading.y - heading.height)).toBeLessThanOrEqual(.5);
    const timeline = page.locator('.chat-scroll');
    if (sheet) {
      expect(size.titleGap).toBeLessThanOrEqual(0.5);
      expect(size.conversationWidth).toBe(size.chatWidth);
      await expect(timeline).toHaveCSS('interactivity', 'inert');
      expect(await timeline.evaluate((node) => {
        node.focus({ preventScroll: true });
        const rect = node.getBoundingClientRect();
        const hit = document.elementFromPoint(rect.x + 4, rect.y + rect.height / 2);
        return node.contains(document.activeElement) || node.contains(hit);
      })).toBe(false);
    } else {
      expect(size.topEdge).toBe(6);
      expect(Math.abs(size.gap)).toBeLessThanOrEqual(0.5);
      await expect(timeline).toHaveCSS('interactivity', 'auto');
    }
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
  const stageAndInterjectOrder = await page.evaluate(() => {
    const messages = [...document.querySelectorAll('.chat-scroll .message')];
    const indexOf = (needle: string) => messages.findIndex((node) => node.textContent?.includes(needle));
    return [
      indexOf('中文输入测试'),
      indexOf('我找到了相关记录。'),
      indexOf('也看一下昨天'),
      indexOf('一切正常'),
    ];
  });
  expect(stageAndInterjectOrder[0]).toBeGreaterThanOrEqual(0);
  expect(stageAndInterjectOrder[0]).toBeLessThan(stageAndInterjectOrder[1]);
  expect(stageAndInterjectOrder[1]).toBeLessThan(stageAndInterjectOrder[2]);
  expect(stageAndInterjectOrder[2]).toBeLessThan(stageAndInterjectOrder[3]);
  const stageCard = page.getByRole('article', { name: 'Cortana 回复' })
    .filter({ has: page.getByText('我找到了相关记录。', { exact: true }) });
  await expect(stageCard.locator('.segment-kicker')).toHaveText('阶段回复');
  const stageProgress = stageCard.locator('.progress');
  const stageToggle = stageProgress.locator('.progress-toggle');
  await expect(stageToggle).toHaveAttribute('aria-expanded', 'false');
  await expect(stageToggle).toContainText('1 步 · 2 次工具调用');
  await expect(stageToggle).toContainText('1 项出错');
  await expect(stageProgress.locator('.step')).toHaveCount(0);
  await stageToggle.click();
  await expect(stageProgress.locator('.progress-toolbar')).toContainText('输入 800 · 输出 100');
  const first = stageProgress.locator('.step').first();
  const firstToggle = first.locator('.step-toggle');
  await expect(firstToggle).toHaveAttribute('aria-expanded', 'true');
  await expect(first.getByText('先核对已有笔记，再给出简短的结论。')).toBeVisible();
  await expect(first.getByText('我会先核对已有记录。')).toBeVisible();
  expect(await first.locator('.step-tool[data-status="done"] pre[aria-label="参数"]').textContent()).toBe('{\n  "query": "备份"\n}');
  await expect(first.getByText('找到一份备份笔记')).toBeVisible();
  await expect(first.locator('.step-tool[data-status="error"]')).toContainText('远端备份服务暂时不可用。');
  await expect(first.getByRole('button', { name: '复制错误输出' })).toBeVisible();
  await expect(first.getByText('已截断')).toBeVisible();
  await expect(first.locator('.step-facts')).toContainText(/耗时 \d/);

  const interjectedOwner = page.locator('.message.owner').filter({ hasText: '也看一下昨天' });
  await expect(interjectedOwner.locator('.owner-status[data-interjected="true"]')).toHaveText('已插话');

  const live = page.getByRole('article', { name: 'Cortana 回复' })
    .filter({ has: page.getByText('一切正常', { exact: true }) }).locator('.progress');
  const progress = live.locator('.progress-toggle');
  await expect(progress).toHaveAttribute('aria-expanded', 'false');
  await expect(progress).toContainText('第 2 步 · 已思考');
  await expect(live.locator('.step')).toHaveCount(0);
  await progress.click();
  await expect(live.locator('.progress-toolbar')).toContainText('输入 440 · 输出 85');
  await expect(live.locator('.progress-toolbar')).toContainText('已压缩上下文');
  await expect(live.getByText('根据备份笔记总结。')).toBeVisible();

  const archived = page.locator('[id="history:56"] .progress');
  await expect(archived.locator('.progress-toggle')).toHaveAttribute('aria-expanded', 'false');
  await expect(archived.locator('.step')).toHaveCount(0);
  await archived.locator('.progress-toggle').click();
  await archived.getByRole('button', { name: '展开全部' }).click();
  await expect(archived.getByText('先读归档记录，再核对完成情况。')).toBeVisible();
  await expect(archived.locator('.step-tool-summary')).toHaveText('归档');
  await expect(archived.locator('.step-tool[data-status="error"]')).toContainText('备份服务暂时不可用。');
  await archived.getByRole('button', { name: '收起全部' }).click();
  await expect(archived.locator('.step-section, .step-tool')).toHaveCount(0);
  await archived.getByRole('button', { name: '展开全部' }).click();
  await expect(page.getByLabel('对话消息')).not.toContainText(/\btopic\b|话题|〔/i);

  await page.emulateMedia({ reducedMotion: 'reduce' });
  await app.evaluate(({ BrowserWindow }) => {
    const window = BrowserWindow.getAllWindows()[0];
    window.setMinimumSize(680, 540);
    window.setContentSize(680, 600);
  });
  await expect.poll(() => page.evaluate(() => innerWidth)).toBe(680);
  const geometry = await workspaceGeometry(page);
  expect(geometry.workspace).toBeLessThanOrEqual(10);
  expect(geometry.progress).toBeLessThanOrEqual(9);
  expect(geometry.overflow, JSON.stringify(geometry.overflowing)).toBeLessThanOrEqual(1);
  expect(geometry.stepIndexOffset).toBeLessThanOrEqual(0.5);
  await live.scrollIntoViewIfNeeded();
  await page.screenshot({ path: info.outputPath('progress-680.png'), animations: 'disabled', scale: 'css' });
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
  await page.screenshot({ path: info.outputPath('progress-live-light.png'), animations: 'disabled', scale: 'css' });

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
    expect(geometry.overflow, JSON.stringify(geometry.overflowing)).toBeLessThanOrEqual(1);
    expect(geometry.stepIndexOffset).toBeLessThanOrEqual(0.5);
    measurements.push({ width, height, state: 'expanded', ...geometry });
  }
  await progress.locator('.step-tool-head').scrollIntoViewIfNeeded();
  await page.screenshot({ path: info.outputPath('progress-expanded-dark-680.png'), animations: 'disabled', scale: 'css' });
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
  expect(geometry.overflow, JSON.stringify(geometry.overflowing)).toBeLessThanOrEqual(1);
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
  await page.keyboard.press('ControlOrMeta+.');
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
  await expect(inline.getByRole('button', { name: '等待确认 · 查看请求', exact: true })).toBeVisible();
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
  await expect(inline.getByRole('button', { name: '等待确认 · 查看请求', exact: true })).toBeVisible();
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

test('Code Agent combines sessions and opens one searchable settings category', async ({ launch }) => {
  const { page } = await launch();
  await expect(composer(page)).toBeEnabled();
  await openView(page, 'Code Agent');
  const list = page.getByRole('region', { name: 'Code Agent 会话' });
  const cards = list.locator('.session-card');
  await expect(cards).toHaveCount(2);
  await expect(cards.first()).toContainText('Claude Code');
  await expect(cards.last()).toContainText('Codex');
  const filters = list.getByRole('group', { name: '按代理筛选' });
  await filters.getByRole('button', { name: 'Codex' }).click();
  await expect(cards).toHaveCount(1);
  await expect(cards).toContainText('修复导出文件命名');
  const search = list.getByPlaceholder('搜索标题、目录、代理或会话 ID');
  await search.fill('claude_code');
  await expect(list).toContainText('没有匹配的会话');
  await filters.getByRole('button', { name: '全部' }).click();
  await expect(cards).toHaveCount(1);
  await expect(cards).toContainText('整理读书笔记索引');
  for (const query of ['Codex', '示例工具', 'session-sample-02', '导出']) {
    await search.fill(query);
    await expect(cards).toHaveCount(1);
    await expect(cards).toContainText('Codex');
  }
  await page.getByRole('button', { name: '配置 Code Agent' }).click();
  const preference = page.getByRole('combobox', { name: '默认 Code Agent' });
  await expect(preference).toHaveValue('codex');
  await expect(page.getByRole('button', { name: '配置 Codex' })).toContainText('默认');
  await preference.selectOption('claude_code');
  await expect(page.getByRole('button', { name: '配置 Claude Code' })).toContainText('默认');
  await preference.selectOption('');
  await expect(page.getByRole('button', { name: '配置 Claude Code' })).toContainText('默认');
  await page.getByLabel('搜索设置').fill('codex.approval');
  await page.keyboard.press('Enter');
  await expect(page.getByLabel('审批方式')).toBeFocused();
  await expect(page.getByLabel('审批方式')).toHaveValue('ask');
  await page.locator('.config-body').getByRole('button', { name: 'Code Agent', exact: true }).click();
  await expect(preference).toHaveValue('');
});

test('fits all eight views with wide navigation and compact chat in both themes', async ({ launch }, info) => {
  test.setTimeout(process.platform === 'win32' ? 240_000 : 90_000);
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
    ['claude', 'Code Agent', '整理读书笔记索引'],
    ['memory', '记忆', '记忆索引'],
    ['records', '记录', 'Telegram 会话'],
    ['mcp', 'MCP', '当前对话已加载的工具'],
    ['channels', '通道', '始终开启'],
    ['settings', '设置', 'cortana-test-model'],
  ] as const;
  for (const theme of ['light', 'dark'] as const) {
    await setTheme(page, theme);
    for (const [width, height] of [[1120, 760], [760, 540], [480, 540]] as const) {
      await resize(app, page, width, height);
      for (const [id, label, example] of examples) {
        await openView(page, label);
        if (id === 'chat') await expect(composer(page)).toBeEnabled();
        else await expect(page.getByRole('heading', { name: label, exact: true })).toBeVisible();
        if (id === 'records' && width < 680) {
          await expect(page.getByLabel('选择记录来源')).toContainText(example);
        } else await expect(page.getByText(example, { exact: true }).first()).toBeVisible();
        const sidebar = page.getByRole('navigation', { name: '侧栏导航' });
        await expect(sidebar).toHaveCount(width >= 1080 ? 1 : 0);
        if (width >= 1080) {
          await expect(sidebar.getByRole('button', { name: label, exact: true })).toHaveAttribute('aria-current', 'page');
          expect((await sidebar.boundingBox())?.x).toBe(0);
        }
        const geometry = await workspaceGeometry(page);
        expect(geometry.header.height).toBe(48);
        expect(geometry.header.border).toBe(id === 'chat' ? '0px' : '1px');
        expect(geometry.header.firstButtonLeft).toBeGreaterThanOrEqual(headerInset);
        expect(geometry.header.centerOffset).toBeLessThanOrEqual(0.5);
        expect(geometry.frame).toEqual({ left: 0, width, bottom: height });
        expect(geometry.overflow, JSON.stringify(geometry.overflowing)).toBeLessThanOrEqual(1);
        expect(geometry.workspace).toBeLessThanOrEqual(10);
        expect(geometry.progress).toBeLessThanOrEqual(9);

        const screenshot = (name: string) => page.screenshot({
          path: info.outputPath(theme, `${width}x${height}`, `${name}.png`), animations: 'disabled', scale: 'css',
        });
        if (id === 'chat') {
          await expect(rail(page)).toHaveCount(0);
          await expect(page.locator('.chat-topbar-activity')).toHaveCount(0);
          await expect(page.locator('.chat-tools')).toHaveCount(0);
          await expect(page.getByRole('heading', { name: '对话', exact: true })).toHaveCount(0);
          const sideWidth = width >= 1080 ? (await sidebar.boundingBox())!.width : 0;
          const timeline = (await page.locator('.chat-scroll').boundingBox())!;
          expect(Math.abs(timeline.x - sideWidth)).toBeLessThanOrEqual(0.5);
          expect(Math.abs(timeline.width + sideWidth - width)).toBeLessThanOrEqual(0.5);
          await screenshot('chat-idle');
          await openMenu(page);
          await expect(featureNav(page).getByRole('button')).toHaveCount(8);
          const menu = await menuBounds(page);
          const settings = await nav(page, '设置').boundingBox();
          expect(menu?.x).toBe(windowInset);
          expect(menu?.y).toBe(50);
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
  await page.screenshot({ path: info.outputPath('activity-docked-light-1120x760.png'), animations: 'disabled', scale: 'css' });
  await page.evaluate(() => { document.documentElement.dataset.theme = 'dark'; });
  await page.screenshot({ path: info.outputPath('activity-docked-dark-1120x760.png'), animations: 'disabled', scale: 'css' });

  await resize(app, page, 1440, 900);
  await page.evaluate(() => { document.documentElement.dataset.theme = 'light'; });
  await expectRailPlacement(page, 'docked');
  await expectAttachmentDrop(page, 'docked');
  const wide = await workspaceGeometry(page);
  expect(wide.workspace).toBeLessThanOrEqual(10);
  expect(wide.progress).toBeLessThanOrEqual(9);
  expect(wide.overflow).toBeLessThanOrEqual(1);
  await page.screenshot({ path: info.outputPath('activity-docked-light-1440x900.png'), animations: 'disabled', scale: 'css' });
  await page.evaluate(() => { document.documentElement.dataset.theme = 'dark'; });

  await resize(app, page, 760, 540);
  await expectRailPlacement(page, 'overlay');
  await expectAttachmentDrop(page, 'overlay');
  const overlay = await workspaceGeometry(page);
  expect(overlay.overflow).toBeLessThanOrEqual(1);
  expect(overlay.header.firstButtonLeft).toBeGreaterThanOrEqual(headerInset);
  await expect(approvals(page).getByRole('textbox', { name: '文字答复' })).toBeVisible();
  await page.screenshot({ path: info.outputPath('activity-approval-dark-760x540.png'), animations: 'disabled', scale: 'css' });
  await page.evaluate(() => { document.documentElement.dataset.theme = 'light'; });
  await page.screenshot({ path: info.outputPath('activity-approval-light-760x540.png'), animations: 'disabled', scale: 'css' });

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

  await page.keyboard.press('ControlOrMeta+k');
  await expect(featureNav(page)).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(menuTrigger(page)).toBeFocused();
  await expect(rail(page)).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(rail(page)).toHaveCount(0);
  await expect(activityPill(page)).toHaveClass(/warning/);
  await expect(activityPill(page)).toHaveText('等你确认 1');
  await expect(stopAll(page)).toHaveCount(1);
  await page.screenshot({ path: info.outputPath('activity-collapsed-760x540.png'), animations: 'disabled', scale: 'css' });
  await activityPill(page).click();
  await expect(approvals(page)).toBeVisible();
  await rail(page).getByRole('button', { name: '收起活动栏' }).click();
  await expect(activityPill(page)).toBeFocused();
  await page.getByRole('button', { name: '等待确认 · 查看请求' }).click();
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

test('clears both menu surfaces in the renderer, even when changing menus during the first frame', async ({ launch }) => {
  const { app, page } = await launch({ scene: 'small' });
  await expect(composer(page)).toBeEnabled();
  if (process.platform === 'darwin') {
    // A transparent macOS window still needs native resizing, zoom and a shadow.
    expect(await app.evaluate(({ BrowserWindow }) => {
      const win = BrowserWindow.getAllWindows()[0];
      return { resizable: win.isResizable(), maximizable: win.isMaximizable(), fullscreenable: win.isFullScreenable(),
        shadow: win.hasShadow() };
    })).toEqual({ resizable: true, maximizable: true, fullscreenable: true, shadow: true });
  }
  await page.emulateMedia({ reducedMotion: 'no-preference' });
  const commands = page.getByRole('listbox', { name: '应用命令' });
  const frame = () => page.evaluate(() => new Promise<void>((resolve) => requestAnimationFrame(() =>
    requestAnimationFrame(() => resolve()))));
  // capturePage samples Chromium before the macOS window compositor. For the
  // separate native glass check see desktop/README.md. Don't force a repaint here.
  const sample = async (rect: { x: number; y: number; width: number; height: number }) =>
    app.evaluate(async ({ BrowserWindow }, bounds) => {
      const window = BrowserWindow.getAllWindows()[0];
      const image = await window.webContents.capturePage(bounds, { stayHidden: true });
      return [...image.resize({ width: 48, height: 48 }).toBitmap()];
    }, rect);
  const distance = (a: number[], b: number[]) => a.reduce((sum, v, i) => sum + Math.abs(v - b[i]), 0) / a.length;
  for (const [width, theme] of [[480, 'light'], [1120, 'dark']] as const) {
    await resize(app, page, width, 620);
    await page.evaluate((theme) => { document.documentElement.dataset.theme = theme; }, theme);
    await composer(page).fill('/');
    await expect(commands).toBeVisible();
    await page.keyboard.press('ControlOrMeta+k');
    await expect(commands).toHaveCount(0);
    await expect(featureNav(page)).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(page.locator('.command-menu, .feature-menu')).toHaveCount(0);
    await expect(composer(page)).toHaveValue('/');
    for (const mode of ['feature', 'command']) {
      const open = () => mode === 'feature' ? page.keyboard.press('ControlOrMeta+k')
        : page.getByRole('button', { name: '应用命令', exact: true }).evaluate((el) => (el as HTMLElement).click());
      const menu = page.locator('.' + mode + '-menu');
      await open();
      await expect(menu).toHaveCSS('animation-name', 'none');
      await frame();
      const box = (await menu.boundingBox())!;
      const rect = { x: Math.ceil(box.x + 3), y: Math.ceil(box.y + 3),
        width: Math.floor(box.width - 6), height: Math.floor(box.height - 6) };
      const visible = await sample(rect);
      await page.keyboard.press('Escape');
      await expect(menu).toHaveCount(0);
      await frame();
      const clean = await sample(rect);
      expect(distance(visible, clean)).toBeGreaterThan(2);
      for (const byMouse of [false, true, false]) {
        await open();
        await expect(menu).toHaveCount(1);
        if (byMouse) await page.mouse.click(width - 4, 610);
        else await page.keyboard.press('Escape');
        await expect(menu).toHaveCount(0);
        await frame();
        expect(distance(await sample(rect), clean)).toBeLessThan(.7);
      }
    }
    await composer(page).fill('');
  }
});

test('opens the feature menu with click or Command+K and navigates with focus, shortcuts and back', async ({ launch }) => {
  const { page } = await launch();
  const trigger = menuTrigger(page);
  const back = page.getByRole('button', { name: '返回对话', exact: true });
  await expect(composer(page)).toBeEnabled();
  await expect(trigger).toHaveAttribute('aria-expanded', 'false');
  await page.keyboard.press('ControlOrMeta+k');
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
  expect(await menuBounds(page)).toMatchObject({ x: windowInset, y: 50 });
  await page.keyboard.press('Escape');
  await expect(trigger).toBeFocused();
  await expect(back).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(composer(page)).toBeEnabled();
  await openMenu(page);
  await composer(page).click();
  await expect(featureNav(page)).toHaveCount(0);

  await openMenu(page);
  await page.keyboard.press('ControlOrMeta+,');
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
  await expect(nav(page, 'Code Agent')).toBeFocused();
  await page.keyboard.press('Space');
  await expect(page.locator('.view-header').getByRole('heading', { name: 'Code Agent', exact: true })).toBeVisible();
  await expect(featureNav(page)).toHaveCount(0);
  await page.keyboard.press('ControlOrMeta+k');
  await expect(nav(page, 'Code Agent')).toBeFocused();
  await page.keyboard.press('ControlOrMeta+k');
  await expect(featureNav(page)).toHaveCount(0);
  await expect(trigger).toBeFocused();
  await openMenu(page);
  await page.keyboard.press('ControlOrMeta+1');
  await expect(composer(page)).toBeEnabled();
  await expect(featureNav(page)).toHaveCount(0);
});

test('performs task, memory, transcript, and MCP actions', async ({ launch }) => {
  const { app, page } = await launch();
  await expect(composer(page)).toBeEnabled();
  await page.keyboard.press('ControlOrMeta+2');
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
  await expect(page.getByText('命中 1 条记忆', { exact: true }).first()).toBeVisible();
  await expect(page.getByText('2 次工具调用', { exact: true })).toBeVisible();
  const inspector = page.getByRole('complementary', { name: '轨迹详情' });
  await expect(inspector).toBeVisible();
  await expect(inspector.locator('pre[aria-label="参数"]').first()).toContainText('备份 校验 归档');
  await expect(page.getByText('{"status":"ok","steps":2}')).toHaveCount(0);
  await page.getByRole('checkbox', { name: '显示事件' }).check();
  await expect(page.getByText('"status": "ok"').first()).toBeAttached();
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

  // Verify honest batch timing, clean per-segment search hits, and deep scroll-to-highlight in both wide and narrow layouts.
  await expect(page.locator('.record-entry-head').filter({ hasText: '2 次工具调用' })).toContainText('共 340ms');
  await expect(page.locator('.record-entry-head').filter({ hasText: '2 次工具调用' })).not.toContainText('520ms');
  await page.getByRole('textbox', { name: '搜索记录' }).fill('sha256:9f84c2');
  await page.getByRole('button', { name: '搜索', exact: true }).click();
  const deepHit = page.locator('.hit').first();
  await expect(deepHit.locator('.hit-source')).toHaveText('桌面');
  await expect(deepHit.locator('.badge')).toHaveText('工具结果');
  await expect(deepHit.locator('code')).toHaveText('backup_verify');
  await expect(deepHit).not.toContainText('memory_search');
  await expect(deepHit).not.toContainText('**');
  await deepHit.click();
  await expect(inspector.locator('.inspector-call[data-call-id="call-chk-1"] pre[aria-label="结果"] mark')).toHaveText('sha256:9f84c2');
  const wideDeep = await page.evaluate(() => {
    const ins = document.querySelector<HTMLElement>('aside.record-inspector')!;
    const header = ins.querySelector<HTMLElement>('.inspector-header')!.getBoundingClientRect();
    const insRect = ins.getBoundingClientRect();
    const call = ins.querySelector<HTMLElement>('.inspector-call[data-call-id="call-chk-1"]')!;
    const pre = call.querySelector<HTMLElement>('pre[aria-label="结果"]')!;
    const mark = pre.querySelector<HTMLElement>('mark')!;
    const preRect = pre.getBoundingClientRect();
    const markRect = mark.getBoundingClientRect();
    return {
      preScrolled: pre.scrollTop > 0,
      markText: mark.textContent,
      inPre: markRect.top >= preRect.top - 1 && markRect.bottom <= preRect.bottom + 1,
      inInspector: markRect.top >= header.bottom - 1 && markRect.bottom <= insRect.bottom + 1,
    };
  });
  expect(wideDeep).toEqual({ preScrolled: true, markText: 'sha256:9f84c2', inPre: true, inInspector: true });

  await resize(app, page, 492, 680);
  await deepHit.click();
  await expect(page.locator('.record-reader .inspector-call[data-call-id="call-chk-1"] pre[aria-label="结果"] mark')).toHaveText('sha256:9f84c2');
  const narrowDeep = await page.evaluate(() => {
    const reader = document.querySelector<HTMLElement>('.record-reader')!;
    const title = reader.querySelector<HTMLElement>('.reader-title')!.getBoundingClientRect();
    const pager = reader.querySelector<HTMLElement>('.pager')!.getBoundingClientRect();
    const call = reader.querySelector<HTMLElement>('.inspector-call[data-call-id="call-chk-1"]')!;
    const pre = call.querySelector<HTMLElement>('pre[aria-label="结果"]')!;
    const mark = pre.querySelector<HTMLElement>('mark')!;
    const preRect = pre.getBoundingClientRect();
    const markRect = mark.getBoundingClientRect();
    return {
      preScrolled: pre.scrollTop > 0,
      inPre: markRect.top >= preRect.top - 1 && markRect.bottom <= preRect.bottom + 1,
      inReader: markRect.top >= title.bottom - 1 && markRect.bottom <= pager.top + 1,
    };
  });
  expect(narrowDeep).toEqual({ preScrolled: true, inPre: true, inReader: true });
  await resize(app, page, 1200, 780);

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
  await expect(page.locator('.chat-topbar')).toHaveCSS('height', '48px');
  await openView(page, '设置');
  await expect(page.locator('.view-header').getByRole('heading', { name: '设置', exact: true })).toBeVisible();
  await expect(page.locator('.view-header').getByRole('button', { name: '重启后端', exact: true })).toBeEnabled();
  await page.getByRole('button', { name: '返回对话', exact: true }).click();
  await writeFile(config, '# recovered fixture\n');
  await expect(composer(page)).toBeEnabled();
  const readPid = async (kind: string) => Number(await readFile(join(data, `fake-${kind}.pid`), 'utf8'));
  const first = [await readPid('backend'), await readPid('worker')];
  expect(first.every(running)).toBe(true);
  if (process.platform === 'win32') {
    await expect(page.locator('.chat-topbar')).not.toHaveCSS('padding-left', '80px');
    expect(await page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue('--window-inset').trim())).toBe('12px');
    expect(await app.evaluate(({ BrowserWindow }) =>
      BrowserWindow.getAllWindows()[0].listenerCount('session-end'))).toBeGreaterThan(0);
  }
  const phases = await page.evaluateHandle(() => {
    const phases: string[] = [];
    const unsubscribe = window.cortana.subscribe((message) => {
      if (message.type === 'backend' && message.state.retryAt) phases.push(message.state.phase);
    });
    return { phases, unsubscribe };
  });
  await send(page, '模拟连接中断');
  await page.keyboard.press('ControlOrMeta+8');
  await expect(page.getByText(/已断开 · [1-9]\d* 秒后重试/)).toBeVisible();
  await expect.poll(() => first.every((pid) => !running(pid))).toBe(true);
  // A slow initial repair may have advanced the exponential backoff several times.
  await expect(page.getByText('已连接', { exact: true })).toBeVisible({ timeout: 35_000 });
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
  await page.keyboard.press('ControlOrMeta+7');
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
  await page.keyboard.press('ControlOrMeta+8');
  await expect(page.getByRole('heading', { name: '设置', exact: true })).toBeVisible();
  const autoStart = page.getByRole('switch', { name: '登录时启动（在后台）' });
  if (process.platform === 'win32') await expect(autoStart).toHaveCount(0);
  else await expect(autoStart).toBeDisabled();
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

test('previews local Markdown and isolated interactive HTML without granting unrelated paths', async ({ launch }, info) => {
  const { app, page, data } = await launch();
  const secret = join(data, 'unmentioned.txt');
  const note = join(data, '调研报告.md');
  const html = join(data, 'report(1).html');
  await Promise.all([
    writeFile(secret, 'not visible in the conversation'),
    writeFile(note, '# 调研报告\n\n这里是报告正文。\n\n![图例](./图例.png)\n\n[详见附录](./appendix.md#小结)'),
    writeFile(join(data, 'appendix.md'), '# 附录\n\n## 小结\n\n全部检查通过。'),
    writeFile(join(data, '图例.png'), Buffer.from(
      'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=', 'base64')),
    writeFile(join(data, 'report.css'), 'h1 { color: rgb(27, 101, 93); }'),
    writeFile(html, `<!doctype html><meta charset="utf-8">
      <link rel="stylesheet" href="./report.css"><style>button { font-size: 19px }</style>
      <h1>交互报告</h1><button>计数 0</button><output></output>
      <script>
        const button = document.querySelector('button');
        let count = 0;
        button.onclick = () => { button.textContent = '计数 ' + ++count; };
        try { void window.parent.cortana; }
        catch (error) { document.querySelector('output').textContent = error.name; }
      </script>`),
  ]);
  await resize(app, page, 1280, 800);
  await expect(composer(page)).toBeEnabled();
  await send(page, '查看输出文件');
  const message = page.locator('.assistant .markdown').filter({ hasText: '打开交互页面' });
  const viewer = page.locator('.workspace > .file-viewer');
  const action = (name: string) => viewer.getByRole('button', { name, exact: true });
  const expectViewerGeometry = async (docked: boolean) => {
    const metrics = await viewer.evaluate(async (node) => {
      await document.fonts.ready;
      const toolbar = node.querySelector('.file-toolbar')!;
      const controls = Array.from(toolbar.children, (el) => el.getBoundingClientRect());
      const centers = controls.map((rect) => rect.top + rect.height / 2);
      const box = node.getBoundingClientRect();
      return {
        left: box.left, rightGap: window.innerWidth - box.right, top: box.top, bottomGap: window.innerHeight - box.bottom,
        chatEdge: document.querySelector('.chat-surface')!.getBoundingClientRect().right,
        start: controls[0].left, overflow: toolbar.scrollWidth - toolbar.clientWidth,
        offset: Math.max(...centers) - Math.min(...centers),
      };
    });
    expect(metrics.offset).toBeLessThanOrEqual(0.5);
    expect(metrics.overflow).toBeLessThanOrEqual(1);
    expect(Math.abs(metrics.left - (docked ? metrics.chatEdge : 0))).toBeLessThanOrEqual(0.5);
    expect(Math.max(Math.abs(metrics.rightGap), Math.abs(metrics.top), Math.abs(metrics.bottomGap))).toBeLessThanOrEqual(0.5);
    if (!docked) expect(metrics.start).toBeGreaterThanOrEqual(windowInset);
  };
  await expect(message.locator('.local-file-link')).toHaveText([note, '打开交互页面', html]);
  await message.locator('.local-file-chip').click();
  await expect(viewer).toHaveClass(/docked/);
  await expect(viewer.locator('.file-markdown h1')).toHaveText('调研报告');
  await expect(viewer.locator('.file-markdown')).toContainText('这里是报告正文。');
  await expect.poll(() => viewer.getByRole('img', { name: '图例' }).evaluate((img: HTMLImageElement) => img.naturalWidth)).toBe(1);
  await viewer.getByRole('link', { name: '详见附录' }).click();
  await expect(viewer.locator('.heading-target')).toHaveText('小结');
  await expectViewerGeometry(true);
  await expect(viewer.locator('.file-markdown')).toContainText('全部检查通过。');
  await action('返回').click();
  await action('原文').click();
  await expect(viewer.locator('.file-source pre')).toContainText('![图例](./图例.png)');
  await action('预览').click();
  await expect(viewer.locator('.file-markdown h1')).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(viewer).toHaveCount(0);

  await message.locator('button.local-file-link').first().click();
  await expect(viewer.locator('.file-markdown h1')).toHaveText('调研报告');
  await writeFile(note, '# 刷新后的报告');
  await message.locator('button.local-file-link').first().click();
  await expect(viewer.locator('.file-markdown h1')).toHaveText('刷新后的报告');
  await message.getByRole('button', { name: '打开交互页面' }).click();
  const frame = page.frameLocator('.file-html-frame');
  await expect(viewer.locator('iframe')).toHaveAttribute('sandbox', 'allow-scripts');
  await expect(frame.locator('h1')).toHaveText('交互报告');
  await expect(frame.locator('h1')).toHaveCSS('color', 'rgb(27, 101, 93)');
  await expect(frame.locator('button')).toHaveCSS('font-size', '19px');
  await expect(frame.locator('output')).toHaveText('SecurityError');
  // A hidden window can expose the iframe DOM before it routes pointer events to the child.
  // Confirm the child actually receives the pointer, then issue exactly one click.
  const counter = frame.locator('button');
  await expect.poll(async () => {
    await counter.hover();
    return counter.evaluate((button) => button.matches(':hover'));
  }).toBe(true);
  await counter.click();
  await expect(frame.locator('button')).toHaveText('计数 1');
  await expectComposerAccessible(page);
  await expect(activityPill(page)).toBeVisible();
  await activityPill(page).click();
  await expectRailPlacement(page, 'overlay');
  await page.keyboard.press('Escape');
  await expect(rail(page)).toHaveCount(0);
  await expect(viewer).toHaveClass(/docked/);
  await composer(page).fill('保留这条草稿');
  await page.screenshot({ path: info.outputPath('file-viewer-split.png') });
  await action('全宽预览').click();
  await expect(viewer).toHaveClass(/overlay/);
  await expect(frame.locator('button')).toHaveText('计数 1');
  await action('分栏预览').click();
  await expect(viewer).toHaveClass(/docked/);
  await expect(composer(page)).toHaveValue('保留这条草稿');
  await resize(app, page, 760, 620);
  await expect(viewer).toHaveClass(/overlay/);
  await expectViewerGeometry(false);
  await expect(frame.locator('button')).toHaveText('计数 1');
  await page.screenshot({ path: info.outputPath('file-viewer-full.png') });
  await resize(app, page, 480, 540);
  await expect(viewer).toHaveClass(/overlay/);
  await expect(action('关闭预览')).toBeInViewport();
  await expect(frame.locator('button')).toHaveText('计数 1');
  expect(await viewer.locator('.file-toolbar').evaluate((node) => node.scrollWidth - node.clientWidth)).toBe(0);
  await resize(app, page, 1060, 680);
  await expect(viewer).toHaveClass(/docked/);
  await expectViewerGeometry(true);
  await expect(frame.locator('button')).toHaveText('计数 1');
  await expectComposerAccessible(page);
  await action('源码').click();
  await expect(viewer.locator('.file-source pre')).toContainText('window.parent.cortana');
  await action('关闭预览').click();

  const failures = await page.evaluate(async (path) => {
    const api = window.cortana;
    const responses = await Promise.allSettled([api.previewFile(path), api.openLocalFile(path), api.revealLocalFile(path)]);
    return responses.map((result) => result.status === 'rejected' ? String(result.reason) : 'unexpected access');
  }, secret);
  for (const error of failures) expect(error).toContain('仅支持打开对话中出现的文件。');
});

test('offers editable task starters on an empty timeline and switches navigation at the width boundary', async ({ launch }, info) => {
  const { app, page } = await launch({ scene: 'empty' });
  await expect(composer(page)).toBeEnabled();
  const sidebar = page.getByRole('navigation', { name: '侧栏导航' });
  await expect(sidebar).toBeVisible();
  await expect(sidebar.locator('.result-link')).toHaveCount(0);
  await page.getByRole('button', { name: '收起侧栏' }).click();
  await expect(sidebar).toHaveCount(0);
  await page.keyboard.press('ControlOrMeta+Backslash');
  await expect(sidebar).toBeVisible();
  await expect(page.locator('.chat-tools')).toHaveCount(0);
  for (const [width, height] of [[1440, 900], [1080, 640], [1079, 640], [760, 540], [480, 540]]) {
    await resize(app, page, width, height);
    await expect(sidebar).toHaveCount(width >= 1080 ? 1 : 0);
    await expect(menuTrigger(page)).toBeInViewport();
    await expect(page.getByRole('button', { name: '定时提醒' })).toBeInViewport();
    const mark = (await page.locator('.chat-empty .presence-mark').boundingBox())!;
    const field = (await page.locator('.composer-field').boundingBox())!;
    const starters = (await page.locator('.task-starters').boundingBox())!;
    expect(mark.y + mark.height).toBeLessThan(field.y);
    expect(field.y + field.height).toBeLessThan(starters.y);
    expect(Math.abs(field.y + field.height / 2 - height / 2)).toBeLessThan(height * .09);
    await expectComposerAccessible(page);
    expect((await workspaceGeometry(page)).overflowing).toEqual([]);
    await page.screenshot({ path: info.outputPath('empty-' + width + '.png'), animations: 'disabled', scale: 'css' });
  }
  await page.getByRole('button', { name: '定时提醒' }).click();
  await expect(composer(page)).toHaveValue('明天上午 9 点提醒我');
  await expect(composer(page)).toBeFocused();
  await expect(page.locator('.message')).toHaveCount(0);
  await composer(page).fill('');
  await openView(page, '任务');
  await expect(page.locator('.work-empty')).toBeVisible();
  await page.getByRole('button', { name: '新任务' }).click();
  await page.getByRole('button', { name: '每日安排' }).click();
  await expect(composer(page)).toHaveValue('每天早上 9 点帮我');
  await expect(composer(page)).toBeFocused();
  await expect(page.locator('.message')).toHaveCount(0);
});

test('uses one glass field from the first draft through the conversation', async ({ launch }) => {
  const { app, page } = await launch({ scene: 'empty' });
  await resize(app, page, 480, 540);
  const input = composer(page);
  await expect(input).toBeEnabled();
  for (const selector of ['.chat-empty', '.chat-title']) {
    const mark = page.locator(selector + ' .presence-mark');
    await expect(mark.locator('svg path')).toHaveCount(2);
    await expect(mark.locator('svg circle')).toBeVisible();
    await expect(mark.locator('img, defs, filter')).toHaveCount(0);
    await expect(mark).toHaveCSS('background-image', 'none');
    await expect(mark).toHaveCSS('backdrop-filter', 'none');
    await expect(mark).toHaveCSS('box-shadow', 'none');
  }
  await input.fill('/');
  const commands = page.getByRole('listbox', { name: '应用命令' });
  await expect(commands).toBeInViewport({ ratio: 1 });
  expect((await commands.boundingBox())!.y).toBeGreaterThan((await input.boundingBox())!.y);
  await input.press('Escape');
  await input.fill('检查备份状态\n并给出摘要');
  const actions = page.locator('.composer-actions');
  const draft = (await input.boundingBox())!;
  expect(draft.y + draft.height).toBeLessThan((await actions.boundingBox())!.y);
  await expectComposerAccessible(page);
  await input.press('Enter');
  await expect(page.locator('.chat-empty')).toHaveCount(0);
  await expect(page.locator('.message.owner')).toContainText('检查备份状态');
  await expect(page.getByText('一切正常', { exact: true })).toBeVisible();
  await expect(input).toHaveValue('');
  const field = (await page.locator('.composer-field').boundingBox())!;
  expect(field.y + field.height).toBeGreaterThan(520);
  await expectComposerAccessible(page);
});

test('preserves drafts with ten attachments across search, navigation and compact approvals', async ({ launch }, info) => {
  const { app, page } = await launch({ scene: 'small' });
  await expect(page.locator('.message')).toHaveCount(2);
  await expect(page.locator('.chat-empty')).toHaveCount(0);
  await send(page, '并行 长内容需要确认');
  await expect(approvals(page)).toBeVisible();
  const draft = '先核对附件\n' + '这是一条尚未发送的补充消息。'.repeat(24);
  await composer(page).fill(draft);
  await composer(page).evaluate((node) => {
    const files = new DataTransfer();
    for (let i = 0; i < 10; i++) files.items.add(new File(['fixture'], '笔记'.repeat(15) + i + '.txt', { type: 'text/plain' }));
    node.dispatchEvent(new ClipboardEvent('paste', { bubbles: true, cancelable: true, clipboardData: files }));
  });
  await expect(page.locator('.attachment-draft')).toHaveCount(10);
  const expanded = (await page.locator('.composer-field').boundingBox())!;
  const draftBox = (await composer(page).boundingBox())!;
  const actionBox = (await page.locator('.composer-actions').boundingBox())!;
  expect(draftBox.width).toBeGreaterThan(expanded.width - 24);
  expect(draftBox.y + draftBox.height).toBeLessThan(actionBox.y);
  const firstFile = (await page.locator('.attachment-draft').first().boundingBox())!;
  const textInset = await composer(page).evaluate((node) => parseFloat(getComputedStyle(node).paddingLeft));
  expect(Math.abs(firstFile.x - draftBox.x - textInset)).toBeLessThanOrEqual(.5);
  await page.keyboard.press('ControlOrMeta+f');
  await expect(page.getByRole('textbox', { name: '搜索记录' })).toBeFocused();
  await page.keyboard.press('ControlOrMeta+2');
  await page.getByRole('button', { name: '新任务' }).click();
  await page.getByRole('button', { name: '后台任务' }).click();
  await expect(composer(page)).toHaveValue(draft);
  await expect(page.locator('.attachment-draft')).toHaveCount(10);
  await expect(page.locator('.toast')).toHaveCount(0);
  for (const width of [1120, 900, 899, 760, 680, 679, 480]) {
    await resize(app, page, width, 540);
    await expectRailPlacement(page, width >= 900 ? 'docked' : 'overlay');
    await expect(menuTrigger(page)).toBeInViewport();
    await menuTrigger(page).click({ trial: true });
    await expect(composer(page)).toHaveValue(draft);
    expect((await workspaceGeometry(page)).overflowing).toEqual([]);
  }
  await page.screenshot({ path: info.outputPath('pending-with-files.png'), animations: 'disabled', scale: 'css' });
  await page.keyboard.press('Escape');
  await expect(rail(page)).toHaveCount(0);
  await expect(page.getByLabel('对话消息')).toBeVisible();
  await page.getByRole('button', { name: '等待确认 · 查看请求' }).click();
  await expect(approvals(page)).toBeFocused();
  await approvals(page).getByRole('button', { name: '拒绝' }).click();
  await expect(approvals(page)).toHaveCount(0);
  await expect(page.locator('.attachment-draft')).toHaveCount(10);
});

test('jumps between the matching active task, pending approval and delivered result', async ({ launch }) => {
  const { page } = await launch();
  await expect(composer(page)).toBeEnabled();
  await send(page, '并行 长内容需要确认');
  await expect(approvals(page).locator('.prompt-card')).toHaveCount(1);
  await send(page, '并行 任务需要确认');
  await expect(approvals(page).locator('.prompt-card')).toHaveCount(2);
  await rail(page).getByRole('button', { name: '查看任务 #4 详情' }).click();
  await expect(page.getByLabel('搜索任务')).toHaveValue('#4');
  await page.getByRole('button', { name: /^需关注/ }).click();
  await expect(page.locator('.task-card')).toHaveCount(1);
  await expect(page.locator('.task-prompt .markdown')).toBeVisible();
  await page.getByRole('button', { name: '查看待确认请求' }).click();
  const card = approvals(page).locator('.prompt-card').filter({ hasText: '任务 #4' });
  await expect(card).toBeFocused();
  await expect(card).toBeInViewport();
  await card.getByRole('button', { name: '拒绝' }).click();
  await expect(approvals(page).locator('.prompt-card')).toHaveCount(1);
  await expect(approvals(page)).toContainText('项目归档说明');
  await stopAll(page).click();
  await expect(rail(page).locator('.prompt-card')).toHaveCount(0);
  await page.keyboard.press('ControlOrMeta+4');
  await openMenu(page);
  await expect(page.getByRole('region', { name: '最近任务结果' })).toHaveCount(1);
  await page.keyboard.press('Escape');
  await page.getByRole('region', { name: '最近任务结果' }).getByRole('button').first().click();
  await expect(page.locator('.message.notification-target')).toContainText('已完成本周备份检查');
  await expect(page.locator('.message.notification-target')).toBeInViewport();
  await page.keyboard.press('ControlOrMeta+Backslash');
  await openMenu(page);
  await expect(page.locator('.feature-menu').getByRole('region', { name: '最近任务结果' })).toBeVisible();
  await page.keyboard.press('Escape');
  await page.keyboard.press('ControlOrMeta+Backslash');
});

test('paginates a long conversation and searches large task, session and source lists without clipping', async ({ launch }, info) => {
  const { app, page } = await launch({ scene: 'large' });
  await expect(composer(page)).toBeEnabled();
  await expect(page.locator('.sidebar .result-link')).toHaveCount(5);
  await expect(page.locator('.activity-task')).toHaveCount(8);
  await expect(page.locator('.chat-scroll .message')).toHaveCount(50);
  await page.locator('.chat-scroll').evaluate((node) => { node.scrollTop = 0; });
  await expect(page.locator('.chat-scroll .message')).toHaveCount(100);
  const message = page.locator('[id="history:191"]');
  await message.evaluate((node) => node.scrollIntoView({ block: 'start' }));
  await expect(message).toBeInViewport();
  await expect(page.getByRole('button', { name: '回到底部' })).toBeVisible();
  const offset = (await message.boundingBox())!.y;
  await page.keyboard.press('ControlOrMeta+4');
  await expect(page.getByLabel('记忆浏览')).toBeVisible();
  await resize(app, page, 760, 540);
  await page.keyboard.press('ControlOrMeta+1');
  await expect(message).toBeInViewport();
  expect(Math.abs((await message.boundingBox())!.y - offset)).toBeLessThanOrEqual(1);
  await resize(app, page, 1120, 760);
  await page.getByRole('button', { name: '回到底部' }).click();
  await expect(page.locator('.assistant table')).toBeInViewport();
  await openView(page, '任务');
  const cards = page.locator('.task-card');
  await expect(cards).toHaveCount(40);
  await expect(cards.first()).toContainText('待投递');
  await expect(cards.nth(1)).toContainText('等待重试');
  await page.getByRole('button', { name: /显示更多任务/ }).click();
  await expect(cards).toHaveCount(80);
  await page.getByRole('button', { name: /^需关注/ }).click();
  await expect(cards).toHaveCount(2);
  await page.getByRole('button', { name: /^进行中/ }).click();
  await expect(cards).toHaveCount(8);
  await page.getByRole('button', { name: /^已安排/ }).click();
  await page.getByLabel('搜索任务').fill('#219');
  await expect(cards).toHaveCount(1);
  await expect(cards).toHaveAttribute('data-task-id', '219');
  await page.getByLabel('搜索任务').fill('不存在的任务');
  await page.getByRole('button', { name: '查看全部任务' }).click();
  await expect(cards).toHaveCount(40);
  await resize(app, page, 480, 540);
  await cards.nth(1).locator('summary').click();
  await expect(cards.nth(1).locator('.markdown')).toContainText('LongIdentifier');
  expect((await workspaceGeometry(page)).overflowing).toEqual([]);
  await page.keyboard.press('ControlOrMeta+3');
  await expect(page.locator('.session-card')).toHaveCount(40);
  await page.getByLabel('搜索会话').fill('other-59');
  await expect(page.locator('.session-card')).toHaveCount(1);
  await page.locator('.session-card summary').click();
  await expect(page.getByRole('button', { name: '复制继续命令' })).toBeVisible();
  expect((await workspaceGeometry(page)).overflowing).toEqual([]);
  await page.keyboard.press('ControlOrMeta+4');
  await page.getByLabel('搜索记忆').fill('离线副本');
  await expect(page.getByLabel('选择记忆笔记')).toHaveValue('');
  await page.getByLabel('选择记忆笔记').selectOption('主题/备份.md');
  await expect(page.getByRole('heading', { name: '核对清单' })).toBeVisible();
  await page.keyboard.press('ControlOrMeta+5');
  const sources = page.getByLabel('选择记录来源');
  await expect(sources.locator('option')).toHaveCount(95);
  // The initial source is selected by an effect after the options render.
  const reader = page.getByRole('region', { name: '记录内容' });
  await expect(reader.locator('.reader-title strong')).toHaveText('桌面');
  await sources.selectOption('cortana:task:189');
  await expect(sources).toHaveValue('cortana:task:189');
  await expect(reader).toContainText('任务 #189');
  await page.getByRole('textbox', { name: '搜索记录' }).fill('历史记录');
  await page.getByRole('button', { name: '搜索', exact: true }).click();
  await expect(page.locator('.hit')).toHaveCount(50);
  await page.locator('.hit').last().click();
  await expect(page.locator('.highlight-entry mark')).toBeInViewport();
  await page.screenshot({ path: info.outputPath('compact-search.png'), animations: 'disabled', scale: 'css' });
  expect((await workspaceGeometry(page)).overflowing).toEqual([]);
});

test('keeps server discovery and diagnostics accessible in compact layouts', async ({ launch }) => {
  const { app, page } = await launch({ scene: 'large' });
  await expect(composer(page)).toBeEnabled();
  await resize(app, page, 480, 540);
  await page.keyboard.press('ControlOrMeta+6');
  const servers = page.locator('.server-card');
  await expect(servers).toHaveCount(6);
  await page.getByRole('button', { name: '查看全部 20 台服务器' }).click();
  await expect(servers).toHaveCount(20);
  const query = page.getByLabel('搜索服务器');
  await query.fill('server_17');
  await expect(servers).toHaveCount(1);
  await servers.locator('summary').click();
  await expect(servers.locator('.fields')).toBeVisible();
  await page.getByLabel('提示词服务器').selectOption('notes');
  await page.getByRole('button', { name: '发现提示词' }).click();
  await expect(page.getByText('工作小结')).toBeVisible();
  expect((await workspaceGeometry(page)).overflowing).toEqual([]);
  await page.keyboard.press('ControlOrMeta+,');
  await expect(page.getByLabel('外观')).toBeInViewport();
  await expect(page.locator('.log-tail')).toBeHidden();
  await page.locator('.backend-log summary').click();
  await expect(page.locator('.log-tail')).toContainText('Fake Cortana backend ready.');
  await expect(page.getByRole('button', { name: '复制日志' })).toBeVisible();
  expect((await workspaceGeometry(page)).overflowing).toEqual([]);
});

test('scrolls wide Markdown tables locally without moving the conversation or composer', async ({ launch }, info) => {
  const { app, page } = await launch({ scene: 'small' });
  await resize(app, page, 480, 540);
  await send(page, '查看多列报表');
  const table = page.locator('.chat-scroll .table-scroll');
  await expect(table.getByRole('columnheader')).toHaveCount(9);
  await expect(table.getByText('核对后发布')).not.toBeInViewport();
  await table.evaluate((node) => { node.scrollLeft = node.scrollWidth; });
  await expect(table.getByText('核对后发布')).toBeInViewport();
  await expectComposerAccessible(page);
  expect((await workspaceGeometry(page)).overflowing).toEqual([]);
  await page.screenshot({ path: info.outputPath('wide-table.png'), scale: 'css' });
});

test('attributes interleaved concurrent replies after reload and locates the triggering request', async ({ launch }) => {
  const { page } = await launch({ scene: 'small' });
  await expect(composer(page)).toBeEnabled();
  await send(page, '交错 慢速 部署清单');
  await send(page, '交错 快速 备份状态');
  await expect(page.getByText('已完成「备份状态」的核对结论。', { exact: true })).toBeVisible();
  await expect(page.getByText('已完成「部署清单」的核对结论。', { exact: true })).toBeVisible();
  await page.reload();
  await expect(composer(page)).toBeEnabled();
  const origins = page.locator('.reply-origin');
  await expect(origins).toHaveCount(1);
  await expect(origins.first()).toContainText('交错 慢速 部署清单');
  await origins.first().click();
  await expect(page.locator('.message.owner.notification-target')).toContainText('交错 慢速 部署清单');
});

// Chromium serializes color-mix as color(srgb …), even for fully opaque colors.
const fillAlpha = (element: Locator, pseudo?: string) => element.evaluate((node, pseudo) => {
  const context = new OffscreenCanvas(1, 1).getContext('2d')!;
  context.fillStyle = getComputedStyle(node, pseudo).backgroundColor;
  context.fillRect(0, 0, 1, 1);
  return context.getImageData(0, 0, 1, 1).data[3] / 255;
}, pseudo);

test('keeps the document opaque and separates the scrolled toolbar and floating controls from the content', async ({ launch }) => {
  const { app, page } = await launch({ scene: 'large' });
  await expect(composer(page)).toBeEnabled();
  const media = await page.context().newCDPSession(page);
  const setMedia = (transparency: string, motion: string, contrast = 'no-preference') =>
    media.send('Emulation.setEmulatedMedia', { features: [
      { name: 'prefers-reduced-transparency', value: transparency },
      { name: 'prefers-reduced-motion', value: motion },
      { name: 'prefers-contrast', value: contrast },
    ] });
  try {
    await setMedia('no-preference', 'no-preference');
    const input = page.locator('.composer-field');
    const title = page.locator('.chat-topbar');
    const timeline = page.locator('.chat-scroll');
    const bubble = page.locator('.owner-text').last();
    await expect(input).toHaveCSS('backdrop-filter', /blur\(.+url\(.+glass-input/);
    await expect(title).toHaveCSS('backdrop-filter', /blur/);
    await expect(page.locator('.message.assistant > .prose').last()).toHaveCSS('backdrop-filter', 'none');
    for (const theme of ['light', 'dark']) {
      await page.evaluate((value) => { document.documentElement.dataset.theme = value; }, theme);
      await expect(page.locator('.workspace')).toHaveCSS('background-image', /linear-gradient.*rgb\(/);
      await expect(page.locator('.sidebar')).toHaveCSS('background-color', /rgba\(/);
      // Keep the document itself free of gradients, filters and luminous outlines.
      await expect(bubble).toHaveCSS('background-image', 'none');
      await expect(bubble).toHaveCSS('box-shadow', 'none');
      await expect(bubble).toHaveCSS('backdrop-filter', 'none');
      const alpha = await fillAlpha(bubble);
      expect(alpha).toBeGreaterThan(0);
      expect(alpha).toBeLessThanOrEqual(.24);
    }

    // Ensure the scroll edges cover the document without hiding the first or last row.
    const end = await timeline.evaluate((node) => {
      const last = node.lastElementChild!.getBoundingClientRect();
      const form = document.querySelector('.composer')!.getBoundingClientRect();
      return { below: node.getBoundingClientRect().bottom - form.top, gap: form.top - last.bottom };
    });
    expect(end.below).toBeGreaterThan(0);
    expect(end.gap).toBeGreaterThan(0);
    await timeline.evaluate((node) => { node.scrollTop -= 140; });
    await expect(page.getByRole('button', { name: '回到底部' })).toBeVisible();
    await expectComposerAccessible(page);

    await page.keyboard.press('ControlOrMeta+2');
    const newTask = page.getByRole('button', { name: '新任务', exact: true });
    expect(await fillAlpha(newTask)).toBeLessThanOrEqual(.25);
    await expect(newTask).toHaveCSS('background-image', /gradient/);
    const segment = page.locator('.task-filters');
    expect(await fillAlpha(segment, '::before')).toBeCloseTo(await fillAlpha(newTask));
    await expect.poll(() => segment.evaluate((node) => getComputedStyle(node, '::before').backgroundImage))
      .toContain('gradient');
    for (const width of [1120, 480]) {
      await resize(app, page, width, 540);
      await page.locator('.work-list').evaluate((node) => { node.scrollTop = 0; });
      const toolbar = page.locator('.work-toolbar');
      await expect(page.locator('.view-header')).toHaveCSS('backdrop-filter', 'none');
      const bar = (await toolbar.boundingBox())!;
      const first = (await page.locator('.task-card').first().boundingBox())!;
      const header = (await page.locator('.view-header').boundingBox())!;
      expect(Math.abs(bar.y - header.y - header.height)).toBeLessThanOrEqual(.5);
      expect(first.y).toBeGreaterThanOrEqual(bar.y + bar.height - .5);
      await page.locator('.work-list').evaluate((node) => { node.scrollTop = 240; });
      await expect(page.locator('.view-header')).toHaveCSS('backdrop-filter', /blur/);
      await expect(toolbar).toHaveCSS('backdrop-filter', /blur/);
      expect(Math.abs((await toolbar.boundingBox())!.y - bar.y)).toBeLessThanOrEqual(.5);
    }
    await page.keyboard.press('ControlOrMeta+1');
    await setMedia('reduce', 'reduce');
    await expect(input).toHaveCSS('backdrop-filter', 'none');
    await expect(title).toHaveCSS('backdrop-filter', 'none');
    await expect.poll(() => fillAlpha(input)).toBe(1);
    await expect.poll(() => fillAlpha(bubble)).toBe(1);
    await expect(bubble).not.toHaveCSS('background-image', /gradient/);
    await expect(page.locator('.chat-title .presence-mark circle')).toHaveCSS('animation-name', 'none');
    // The buttons share the same glass as the message field.
    await input.getByRole('button', { name: '应用命令' }).hover();
    await page.mouse.down();
    try {
      await expect.poll(() => fillAlpha(input)).toBe(1);
      await expect(input).toHaveCSS('backdrop-filter', 'none');
    } finally {
      await page.mouse.move(4, 125);
      await page.mouse.up();
    }
    await openMenu(page);
    await expect(page.locator('.feature-menu')).toHaveCSS('backdrop-filter', 'none');
    await expect(page.locator('.feature-menu')).toHaveCSS('animation-name', 'none');
    await page.keyboard.press('Escape');
    await setMedia('no-preference', 'no-preference', 'more');
    await expect(input).toHaveCSS('backdrop-filter', 'none');
    await expect.poll(() => fillAlpha(bubble)).toBe(1);
    await expectComposerAccessible(page);
    await page.keyboard.press('ControlOrMeta+2');
    await expect.poll(() => fillAlpha(newTask)).toBe(1);
    await expect.poll(() => fillAlpha(segment, '::before')).toBe(1);
    await expect(newTask).not.toHaveCSS('background-image', /gradient/);
    await expect.poll(() => segment.evaluate((node) => getComputedStyle(node, '::before').backgroundImage))
      .not.toContain('gradient');
  } finally {
    await media.detach();
  }
});

test('keeps the command menu interactive above a compact approval sheet', async ({ launch }) => {
  const { app, page } = await launch();
  // Check the glass treatment independently of the runner's accessibility defaults.
  const media = await page.context().newCDPSession(page);
  await media.send('Emulation.setEmulatedMedia', { features: [
    { name: 'prefers-reduced-transparency', value: 'no-preference' },
    { name: 'prefers-contrast', value: 'no-preference' },
    { name: 'forced-colors', value: 'none' },
  ] });
  await resize(app, page, 480, 540);
  await expect(composer(page)).toBeEnabled();
  await send(page, '需要确认');
  await expect(approvals(page)).toBeInViewport();
  await expectRailPlacement(page, 'overlay');
  await expect(rail(page)).toHaveCSS('backdrop-filter', /glass-popover/);
  await media.detach();
  await composer(page).fill('/');
  await page.getByRole('option', { name: /整理记忆/ }).click();
  await expect(composer(page)).toHaveValue('/dream');
  await expect(approvals(page)).toBeVisible();
  await expect(page.locator('.command-menu')).toHaveCount(0);
});

test('replies to a chosen bubble, preserves the draft and follows the reference across history pages', async ({ launch }, info) => {
  const { app, page } = await launch({ scene: 'large' });
  const input = composer(page);
  const draft = page.getByRole('group', { name: '正在回复' });
  const item = (id: number) => page.locator(`.chat-scroll [data-history-id="${id}"]`);
  const pick = (id: number) => item(id).getByRole('button', { name: '回复此消息' }).click();
  await expect(input).toBeEnabled();
  await input.fill('明天再提醒我一次');
  await pick(259);
  await expect(draft).toContainText('周二那篇');
  await expect(input).toBeFocused();
  await pick(260);
  await expect(draft).toContainText('这周有哪些需要我跟进的事');
  await expect(draft).not.toContainText('周二那篇');
  await input.press('Escape');
  await expect(draft).toHaveCount(0);
  await expect(input).toHaveValue('明天再提醒我一次');
  await pick(257);
  await expect(draft).toContainText('本周阅读清单已整理');
  await page.keyboard.press('ControlOrMeta+2');
  await page.keyboard.press('ControlOrMeta+1');
  await expect(draft).toContainText('本周阅读清单已整理');
  await expect(input).toHaveValue('明天再提醒我一次');
  for (const [width, height] of [[1120, 760], [760, 540], [480, 540]]) {
    await resize(app, page, width, height);
    await expectComposerAccessible(page);
    await expect(draft.getByRole('button', { name: '取消回复' })).toBeInViewport();
    expect((await workspaceGeometry(page)).overflowing).toEqual([]);
    await page.screenshot({ path: info.outputPath(`quote-${width}.png`), scale: 'css', animations: 'disabled' });
  }
  await draft.getByRole('button', { name: '取消回复' }).click();
  await expect(input).toBeFocused();
  await expect(input).toHaveValue('明天再提醒我一次');
  await pick(259);
  await input.fill('/stop');
  await input.press('Enter');
  await expect(page.locator('.composer .error-line')).toContainText('取消回复');
  await expect(draft).toBeVisible();
  await input.fill('我说的是这篇文章。');
  await input.press('Enter');
  const sent = page.locator('.message.owner').filter({ hasText: '我说的是这篇文章。' });
  await expect(sent.locator('.reply-quote')).toContainText('周二那篇');
  await expect(sent.locator('.owner-text')).toHaveText('我说的是这篇文章。');
  await expect(draft).toHaveCount(0);
  await expect(sent.getByRole('button', { name: '回复此消息' })).toBeVisible();
  await expect(page.getByText('一切正常', { exact: true })).toBeVisible();
  await page.reload();
  await expect(sent.locator('.reply-quote')).toContainText('周二那篇');
  await sent.locator('.reply-quote').click();
  await expect(item(259)).toHaveClass(/notification-target/);
  await page.locator('.chat-scroll').evaluate((node) => { node.scrollTop = 0; });
  await pick(178);
  await input.fill('针对之前的阅读笔记再补充一点。');
  await input.press('Enter');
  await expect(page.getByText('一切正常', { exact: true })).toHaveCount(2);
  await page.reload();
  const quoted = page.locator('.message.owner').filter({ hasText: '针对之前的阅读笔记' }).locator('.reply-quote');
  await expect(quoted).toContainText('阅读笔记 178');
  await expect(item(178)).toHaveCount(0);
  await quoted.click();
  await expect(item(178)).toBeInViewport();
  await expect(item(178)).toHaveClass(/notification-target/);
});

test('resizes left sidebar and right activity rail independently, protects center width on shrink, and restores dimensions after reload', async ({ launch }) => {
  const { app, page } = await launch({ taskSubsteps: true });
  const verifyDir = process.env.CORTANA_VERIFY_DIR;
  if (verifyDir) await mkdir(verifyDir, { recursive: true });
  await setTheme(page, 'light');
  await openView(page, '对话');
  await resize(app, page, 1280, 800);
  await expect(composer(page)).toBeEnabled();
  await expectRailPlacement(page, 'docked');

  const measureLayout = () => page.evaluate(() => {
    const sidebar = document.querySelector<HTMLElement>('.sidebar');
    const chatScroll = document.querySelector<HTMLElement>('.chat-scroll')!;
    const activityRail = document.querySelector<HTMLElement>('.activity-rail');
    const sb = sidebar?.getBoundingClientRect();
    const cs = chatScroll.getBoundingClientRect();
    const ar = activityRail?.getBoundingClientRect();
    return {
      viewportWidth: window.innerWidth,
      viewportHeight: window.innerHeight,
      sidebarWidth: sb ? Math.round(sb.width) : 0,
      chatLeft: Math.round(cs.left),
      chatWidth: Math.round(cs.width),
      railLeft: ar ? Math.round(ar.left) : 0,
      railWidth: ar ? Math.round(ar.width) : 0,
    };
  });

  const dragSeparator = async (label: string, deltaX: number) => {
    const handle = page.getByRole('separator', { name: label });
    await expect(handle).toBeVisible();
    const box = (await handle.boundingBox())!;
    const startX = Math.round(box.x + box.width / 2);
    const startY = Math.round(box.y + box.height / 2);
    await page.mouse.move(startX, startY);
    await page.mouse.down();
    await page.mouse.move(startX + deltaX, startY, { steps: 6 });
    await page.mouse.up();
  };

  const initial = await measureLayout();
  expect(initial).toEqual({
    viewportWidth: 1280,
    viewportHeight: 800,
    sidebarWidth: 220,
    chatLeft: 220,
    chatWidth: 756,
    railLeft: 976,
    railWidth: 304,
  });

  // Drag left sidebar +56px (220 -> 276) and verify right rail stays 304px.
  await dragSeparator('调整左侧栏宽度', 56);
  const afterLeftDrag = await measureLayout();
  expect(afterLeftDrag.sidebarWidth).toBe(276);
  expect(afterLeftDrag.railWidth).toBe(304);
  expect(afterLeftDrag.chatWidth).toBe(1280 - 276 - 304);

  // Drag right activity rail left by 92px (304 -> 396) and verify left sidebar stays 276px.
  await dragSeparator('调整右侧活动栏宽度', -92);
  const afterBothDrag = await measureLayout();
  expect(afterBothDrag).toEqual({
    viewportWidth: 1280,
    viewportHeight: 800,
    sidebarWidth: 276,
    chatLeft: 276,
    chatWidth: 608,
    railLeft: 884,
    railWidth: 396,
  });
  if (verifyDir) {
    await page.evaluate(async () => { await document.fonts.ready; });
    await page.screenshot({ path: join(verifyDir, 'dual-rails-dragged-1280x800.png'), animations: 'disabled', scale: 'css' });
  }

  // Shrink window to 1080x760 where both rails remain open, but 276 + 396 + 420 = 1092 > 1080:
  // dynamic clamping protects >= 420px center conversation width without overwriting saved preferences.
  await resize(app, page, 1080, 760);
  await expect.poll(async () => (await measureLayout()).chatWidth).toBeGreaterThanOrEqual(420);
  const constrained1080 = await measureLayout();
  expect(constrained1080.sidebarWidth).toBeGreaterThanOrEqual(184);
  expect(constrained1080.railWidth).toBeGreaterThanOrEqual(268);
  expect(constrained1080.chatWidth).toBeGreaterThanOrEqual(420);
  expect(constrained1080.sidebarWidth + constrained1080.chatWidth + constrained1080.railWidth).toBe(1080);

  // Shrink window further to 980x760 (< 1080px): left sidebar auto-hides, right rail stays docked at 396px, center >= 420px.
  await resize(app, page, 980, 760);
  const shrunk980 = await measureLayout();
  expect(shrunk980).toEqual({
    viewportWidth: 980,
    viewportHeight: 760,
    sidebarWidth: 0,
    chatLeft: 0,
    chatWidth: 584,
    railLeft: 584,
    railWidth: 396,
  });

  // Restore window to 1280x800: saved preferred widths (276px and 396px) return intact.
  await resize(app, page, 1280, 800);
  const restoredWindow = await measureLayout();
  expect(restoredWindow).toEqual(afterBothDrag);

  // Reload renderer: PreferenceStore restores exact 276px and 396px widths.
  await page.reload();
  await expect(composer(page)).toBeEnabled();
  await expectRailPlacement(page, 'docked', 396);
  const afterReload = await measureLayout();
  expect(afterReload).toEqual(afterBothDrag);
  if (verifyDir) {
    await page.evaluate(async () => { await document.fonts.ready; });
    await page.screenshot({ path: join(verifyDir, 'dual-rails-reloaded-1280x800.png'), animations: 'disabled', scale: 'css' });
  }

  // Collapse sidebar via Cmd+\, reload, verify collapsed persists, then expand via Cmd+\ and verify 276px persists.
  await page.keyboard.press('ControlOrMeta+Backslash');
  await expect(page.locator('.sidebar')).toHaveCount(0);
  const collapsedLayout = await measureLayout();
  expect(collapsedLayout.sidebarWidth).toBe(0);
  expect(collapsedLayout.railWidth).toBe(396);
  expect(collapsedLayout.chatWidth).toBe(1280 - 396);
  await page.reload();
  await expect(composer(page)).toBeEnabled();
  await expect(page.locator('.sidebar')).toHaveCount(0);
  await page.keyboard.press('ControlOrMeta+Backslash');
  await expect(page.locator('.sidebar')).toBeVisible();
  const reExpandedLayout = await measureLayout();
  expect(reExpandedLayout).toEqual(afterBothDrag);

  // Double-click each separator to reset to defaults (220px and 304px).
  await page.getByRole('separator', { name: '调整左侧栏宽度' }).dblclick();
  await page.getByRole('separator', { name: '调整右侧活动栏宽度' }).dblclick();
  const afterReset = await measureLayout();
  expect(afterReset).toEqual(initial);

  if (verifyDir) {
    await writeFile(join(verifyDir, 'rail-measurements.json'), JSON.stringify({
      initial,
      afterLeftDrag,
      afterBothDrag,
      constrained1080,
      shrunk980,
      restoredWindow,
      afterReload,
      collapsedLayout,
      reExpandedLayout,
      afterReset,
    }, null, 2));
  }
});

test('renders crowded and summaryless background task monitor cards cleanly at 304px default and 268px minimum widths', async ({ launch }) => {
  const { app, page } = await launch({ taskSubsteps: 'crowded' });
  const verifyDir = process.env.CORTANA_VERIFY_DIR;
  if (verifyDir) await mkdir(verifyDir, { recursive: true });
  await setTheme(page, 'light');
  await openView(page, '对话');
  await resize(app, page, 1280, 820);
  await expect(composer(page)).toBeEnabled();
  await expectRailPlacement(page, 'docked');

  const task400 = rail(page).locator('.activity-task[data-task-id="400"]');
  const task401 = rail(page).locator('.activity-task[data-task-id="401"]');
  const task402 = rail(page).locator('.activity-task[data-task-id="402"]');
  const task403 = rail(page).locator('.activity-task[data-task-id="403"]');
  await expect(task400).toBeVisible();
  await expect(task401).toBeVisible();
  await expect(task402).toBeVisible();
  await expect(task403).toBeVisible();
  await expect(rail(page).locator('.activity-task .progress')).toHaveCount(0);
  await expect(task400.locator('.activity-task-head .meta')).toHaveText('桌面 · 后台');
  await expect(task400.locator('.activity-duration')).toHaveText(/^6m 5\ds$/);
  await expect(task400.locator('.activity-task-badges')).toContainText('中断后继续');
  await expect(task400.locator('.activity-task-badges')).toContainText('已回忆');
  await expect(task402.locator('.activity-task-badges')).toHaveCount(0);
  await expect(task402.locator('.activity-task-sub')).toHaveCount(0);
  await expect(task403.locator('.activity-task-sub')).toHaveCount(0);
  await expect(task402).toContainText('第 2 步 · 正在思考');
  await expect(task403).toContainText('运行中');

  const checkCardGeometry = async (expectedRailWidth: number, openIds: number[]) => {
    const metrics = await page.evaluate(() => {
      const railBox = document.querySelector<HTMLElement>('.activity-rail')!.getBoundingClientRect();
      const inspect = (id: number) => {
        const card = document.querySelector<HTMLElement>(`.activity-task[data-task-id="${id}"]`)!;
        const head = card.querySelector<HTMLElement>('.activity-task-head')!.getBoundingClientRect();
        const prompt = card.querySelector<HTMLElement>('.activity-task-link')!.getBoundingClientRect();
        const badges = card.querySelector<HTMLElement>('.activity-task-badges')!.getBoundingClientRect();
        const monitor = card.querySelector<HTMLElement>('.activity-task-monitor')!.getBoundingClientRect();
        const stateTool = card.querySelector<HTMLElement>('.activity-state-tool')!;
        const sub = card.querySelector<HTMLElement>('.activity-task-sub');
        const subTarget = card.querySelector<HTMLElement>('.activity-sub-target');
        const expandedSummaries = [...card.querySelectorAll<HTMLElement>('.tool-activity-summary, .step-tool-summary')];
        const timers = card.querySelectorAll('.activity-duration, .progress-duration');
        return {
          promptBelowHead: prompt.top >= head.bottom - 1,
          badgesBelowPrompt: badges.top >= prompt.bottom - 1,
          monitorBelowBadges: monitor.top >= badges.bottom - 1,
          promptHeight: Math.round(prompt.height),
          stateText: card.querySelector<HTMLElement>('.activity-task-state')?.textContent ?? '',
          stateToolText: stateTool.textContent ?? '',
          stateToolClipped: stateTool.scrollWidth > stateTool.clientWidth + 1,
          subTool: card.querySelector<HTMLElement>('.activity-sub-tool')?.textContent ?? '',
          subState: card.querySelector<HTMLElement>('.activity-sub-state')?.textContent ?? '',
          subTargetText: subTarget?.textContent ?? '',
          subTargetClipped: subTarget ? subTarget.scrollHeight > subTarget.clientHeight + 2 : false,
          subPresent: Boolean(sub),
          expandedTexts: expandedSummaries.map((el) => el.textContent ?? ''),
          expandedClipped: expandedSummaries.some((el) => el.scrollHeight > el.clientHeight + 2),
          timerCount: timers.length,
        };
      };
      return { railWidth: Math.round(railBox.width), c400: inspect(400), c401: inspect(401) };
    });
    expect(metrics.railWidth).toBe(expectedRailWidth);
    for (const [id, c] of [[400, metrics.c400], [401, metrics.c401]] as const) {
      expect(c.promptBelowHead).toBe(true);
      expect(c.badgesBelowPrompt).toBe(true);
      expect(c.monitorBelowBadges).toBe(true);
      expect(c.promptHeight).toBeLessThanOrEqual(48);
      expect(c.stateToolText).toBe('claude_code');
      expect(c.stateToolClipped).toBe(false);
      expect(c.timerCount).toBe(1);
      if (!openIds.includes(id)) {
        expect(c.subPresent).toBe(true);
        expect(c.subTargetClipped).toBe(false);
      } else {
        expect(c.subPresent).toBe(false);
        expect(c.expandedClipped).toBe(false);
      }
    }
    expect(metrics.c400.stateText).toBe('第 4 步 · 正在运行 claude_code');
    expect(metrics.c401.stateText).toBe('第 14 步 · 正在运行 claude_code');
    if (!openIds.includes(400)) {
      expect(metrics.c400.subTool).toBe('Edit');
      expect(metrics.c400.subTargetText).toContain('activity_task_monitor_card.tsx');
    } else {
      expect(metrics.c400.expandedTexts.some((t) => t.includes('activity_task_monitor_card.tsx'))).toBe(true);
    }
    if (!openIds.includes(401)) {
      expect(metrics.c401.subTool).toBe('Bash');
      expect(metrics.c401.subState).toBe('等待确认');
      expect(metrics.c401.subTargetText).toBe('npm test -- tests/tasks.test.ts');
    } else {
      expect(metrics.c401.expandedTexts.some((t) => t.includes('task_runner_inspector.tsx'))).toBe(true);
      expect(metrics.c401.expandedTexts.some((t) => t.includes('npm test -- tests/tasks.test.ts'))).toBe(true);
    }
    const geometry = await workspaceGeometry(page);
    expect(geometry.workspace).toBeLessThanOrEqual(10);
    expect(geometry.overflow, JSON.stringify(geometry.overflowing)).toBeLessThanOrEqual(1);
  };

  // 1. Default 304px width (collapsed + full dual-rail screenshot, then expanded)
  await checkCardGeometry(304, []);
  if (verifyDir) {
    await page.evaluate(async () => { await document.fonts.ready; });
    await page.screenshot({ path: join(verifyDir, 'dual-rails-task-scene-1280x820.png'), animations: 'disabled', scale: 'css' });
    await rail(page).screenshot({ path: join(verifyDir, 'task-rail-304-collapsed-light.png'), animations: 'disabled', scale: 'css' });
  }
  await task400.locator('.activity-task-toggle').click();
  await task401.locator('.activity-task-toggle').click();
  await expect(task400).toContainText('上下文 24,600 token');
  await expect(task401).toContainText('上下文 18,400 token');
  await checkCardGeometry(304, [400, 401]);
  if (verifyDir) {
    await rail(page).screenshot({ path: join(verifyDir, 'task-rail-304-expanded-light.png'), animations: 'disabled', scale: 'css' });
  }
  await task400.locator('.activity-task-toggle').click();
  await task401.locator('.activity-task-toggle').click();

  // 2. Drag right rail to minimum 268px width (+80px rightward clamps at 268px) — collapsed & expanded, light & dark
  const handle = page.getByRole('separator', { name: '调整右侧活动栏宽度' });
  const box = (await handle.boundingBox())!;
  await page.mouse.move(Math.round(box.x + box.width / 2), Math.round(box.y + box.height / 2));
  await page.mouse.down();
  await page.mouse.move(Math.round(box.x + box.width / 2) + 80, Math.round(box.y + box.height / 2), { steps: 6 });
  await page.mouse.up();
  await page.mouse.move(4, 4);

  await checkCardGeometry(268, []);
  if (verifyDir) {
    await rail(page).screenshot({ path: join(verifyDir, 'task-rail-268-collapsed-light.png'), animations: 'disabled', scale: 'css' });
  }
  await task400.locator('.activity-task-toggle').click();
  await checkCardGeometry(268, [400]);
  if (verifyDir) {
    await task400.screenshot({ path: join(verifyDir, 'task-400-268-expanded-card.png'), animations: 'disabled', scale: 'css' });
    await rail(page).screenshot({ path: join(verifyDir, 'task-rail-268-expanded-light.png'), animations: 'disabled', scale: 'css' });
  }
  await task401.locator('.activity-task-toggle').click();
  await checkCardGeometry(268, [400, 401]);
  if (verifyDir) {
    await page.evaluate(() => { document.documentElement.dataset.theme = 'dark'; });
    await rail(page).screenshot({ path: join(verifyDir, 'task-rail-268-expanded-dark.png'), animations: 'disabled', scale: 'css' });
  }
});
