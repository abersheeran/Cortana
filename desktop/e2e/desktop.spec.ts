import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { _electron, expect, test as base, type ElectronApplication, type Page } from '@playwright/test';

type Session = { app: ElectronApplication; page: Page; data: string; config: string; close: () => Promise<void> };
type Launch = (options?: { invalid?: boolean; worker?: boolean }) => Promise<Session>;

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
      await use(async ({ invalid = false, worker = false } = {}) => {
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
            PATH: dirname(process.execPath) + ':/usr/bin:/bin',
          },
        });
        const page = await app.firstWindow();
        return { app, page, data, config, close };
      });
    } finally {
      try {
        await close();
      } finally {
        for (const name of ['fake-worker.pid', 'fake-backend.pid']) {
          const pid = Number(await readFile(join(data, name), 'utf8').catch(() => ''));
          if (pid > 1 && running(pid)) {
            try { process.kill(pid, 'SIGKILL'); } catch { /* already exiting */ }
          }
        }
        await rm(root, { recursive: true, force: true });
      }
    }
  },
});

const nav = (page: Page, name: string) => page.getByRole('navigation', { name: '主导航' }).getByRole('button', { name, exact: true });
const composer = (page: Page) => page.getByRole('textbox', { name: '消息', exact: true });
const tray = (page: Page) => page.getByRole('complementary', { name: '待确认托盘' });

async function send(page: Page, text: string) {
  await composer(page).fill(text);
  await composer(page).press('Enter');
}

test('loads a hidden, sandboxed window and streams turns with IME-safe sending', async ({ launch }) => {
  const { app, page } = await launch();
  const consoleErrors: string[] = [];
  page.on('console', (message) => { if (message.type() === 'error') consoleErrors.push(message.text()); });
  page.on('pageerror', (error) => consoleErrors.push(error.message));
  await expect(page.getByRole('heading', { name: '对话' })).toBeVisible();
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
  await page.getByText('思考过程', { exact: true }).click();
  await expect(page.getByText('先核对已有笔记，再给出简短的结论。')).toBeVisible();
  await page.locator('details.tool summary').click();
  await expect(page.getByText('找到一份备份笔记')).toBeVisible();
  await expect(page.getByRole('button', { name: '复制代码' })).toBeVisible();
  await expect(page.getByText('任务 #4 的结果')).toBeVisible();
  await expect(page.getByText('Cortana · 中途回复')).toBeVisible();
  await expect(page.getByText('笔记服务器的目录缓存已刷新。')).toBeVisible();

  await page.locator('.chat-scroll').evaluate((node) => { node.scrollTop = 0; });
  await expect(page.getByText('最早的测试消息')).toBeAttached();
  await page.getByRole('button', { name: '回到最新消息' }).click();
  await composer(page).fill('/');
  await expect(page.locator('.command-menu').getByText('/mcp login', { exact: true })).toBeVisible();
  await composer(page).press('Escape');
  await expect(page.locator('.command-menu')).toHaveCount(0);
  expect(consoleErrors).toEqual([]);
});

test('restores open prompts after reload, applies updates, and stops a turn', async ({ launch }) => {
  const { app, page } = await launch();
  const inline = page.locator('.chat-scroll');
  await expect(composer(page)).toBeEnabled();
  await send(page, '需要确认（长内容）');
  await expect(tray(page).getByText('归档前需要确认')).toBeVisible();
  await expect(page.getByRole('button', { name: '允许', exact: true })).toHaveCount(1);
  await expect(inline.getByText('等待确认 · 见下方', { exact: true })).toBeVisible();
  await expect(inline.getByText('归档前需要确认')).toHaveCount(0);
  await expect(nav(page, '对话').locator('.nav-badge')).toHaveText('1');
  const checkTray = async () => {
    const size = await tray(page).evaluate((node) => {
      const chat = node.closest('.chat-screen')!;
      const box = node.getBoundingClientRect();
      const input = chat.querySelector('.composer')!.getBoundingClientRect();
      return { chat: chat.clientHeight, conversation: chat.querySelector('.chat-scroll')!.clientHeight,
        tray: box.height, scroll: node.scrollHeight, client: node.clientHeight,
        left: Math.abs(box.left - input.left), right: Math.abs(box.right - input.right), gap: input.top - box.bottom };
    });
    expect(size.tray).toBeLessThanOrEqual(size.chat * 0.45 + 1);
    expect(size.scroll).toBeGreaterThan(size.client);
    expect(size.conversation).toBeGreaterThan(0);
    expect(Math.max(size.left, size.right)).toBeLessThanOrEqual(0.5);
    expect(size.gap).toBeGreaterThan(0);
  };
  await checkTray();
  await app.evaluate(({ BrowserWindow }) => { BrowserWindow.getAllWindows()[0].setSize(760, 540); });
  await expect.poll(() => page.evaluate(() => innerWidth)).toBe(760);
  await checkTray();
  await page.reload();
  await expect(page.getByRole('button', { name: '允许', exact: true })).toHaveCount(1);
  await expect(inline.getByText('等待确认 · 见下方', { exact: true })).toBeVisible();
  await tray(page).getByRole('button', { name: '允许', exact: true }).click();
  await expect(tray(page)).toHaveCount(0);
  await expect(nav(page, '对话').locator('.nav-badge')).toHaveCount(0);
  await expect(inline.getByText('已处理', { exact: true })).toBeVisible();
  await expect(inline.getByText('已允许归档')).toBeVisible();
  await expect(page.getByText('已按你的选择完成归档。')).toBeVisible();

  await send(page, '请选择选项');
  await tray(page).getByRole('button', { name: '提交', exact: true }).click();
  await expect(tray(page)).toBeVisible();
  await tray(page).getByRole('button', { name: '工作记录', exact: true }).click();
  await expect(tray(page).getByRole('button', { name: '✓ 工作记录' })).toBeVisible();
  await tray(page).getByRole('textbox').fill('先归档工作记录');
  await tray(page).getByRole('button', { name: '回复', exact: true }).click();
  await expect(tray(page)).toHaveCount(0);

  await send(page, '需要确认');
  await expect(tray(page).getByText('归档前需要确认')).toBeVisible();
  await page.getByRole('button', { name: '停止', exact: true }).click();
  await expect(tray(page)).toHaveCount(0);
  await expect(inline.getByText('请求已结束', { exact: true })).toBeVisible();

  await send(page, '请等一下');
  await expect(page.getByText('正在处理，可以停止。')).toBeVisible();
  await page.getByRole('button', { name: '停止', exact: true }).click();
  await expect(page.getByText('已停止', { exact: true })).toHaveCount(2);
  await send(page, '模拟回复失败');
  await expect(page.getByRole('alert')).toHaveText('测试回复失败。');
});

test('shows every view and captures both appearances', async ({ launch }) => {
  const { page } = await launch();
  await expect(composer(page)).toBeEnabled();
  await send(page, '帮我检查备份状态');
  await expect(page.getByText('一切正常', { exact: true })).toBeVisible();

  const examples = [
    ['tasks', '任务', '任务 #4'],
    ['claude', 'Claude Code', '整理读书笔记索引'],
    ['memory', '记忆', '记忆索引'],
    ['records', '记录', 'Telegram 会话'],
    ['mcp', 'MCP', '当前话题挂载的工具'],
    ['settings', '设置', 'cortana-test-model'],
  ] as const;
  for (const theme of ['light', 'dark'] as const) {
    await nav(page, '设置').click();
    await page.getByRole('combobox', { name: '外观' }).selectOption(theme);
    await expect(page.locator('html')).toHaveAttribute('data-theme', theme);
    const capture = async (id: string) => {
      await page.evaluate(async () => {
        await document.fonts.ready;
        if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
      });
      const dimensions = await page.locator('.workspace').evaluate((node) => {
        const box = node.getBoundingClientRect();
        const body = node.querySelector('.pane-scroll, .chat-screen')!.getBoundingClientRect();
        return { client: node.clientWidth, scroll: node.scrollWidth, top: box.top, bottom: body.bottom, viewport: innerHeight };
      });
      expect(dimensions.scroll).toBeLessThanOrEqual(dimensions.client + 1);
      expect(dimensions.top).toBe(0);
      expect(dimensions.bottom).toBeLessThanOrEqual(dimensions.viewport + 1);
      await page.screenshot({ path: `test-results/screenshots/${theme}/${id}.png`, animations: 'disabled' });
    };
    await nav(page, '对话').click();
    await expect(page.getByText('一切正常', { exact: true })).toBeVisible();
    await capture('chat');
    await send(page, '需要确认');
    await expect(tray(page).getByText('归档前需要确认')).toBeVisible();
    await capture('prompts');
    await tray(page).getByRole('button', { name: '允许', exact: true }).click();
    await expect(tray(page)).toHaveCount(0);
    for (const [id, label, example] of examples) {
      await nav(page, label).click();
      await expect(page.getByRole('heading', { name: label, exact: true })).toBeVisible();
      await expect(page.getByText(example, { exact: true }).first()).toBeVisible();
      if (id === 'settings') {
        await expect(page.getByText('Fake Cortana backend ready.', { exact: true })).toBeVisible();
        await expect(page.getByText('暂无机器人进程运行')).toBeVisible();
      }
      await capture(id);
    }
  }
});

test('performs task, memory, transcript, and MCP actions', async ({ launch }) => {
  const { page } = await launch();
  await expect(composer(page)).toBeEnabled();
  await page.keyboard.press('Meta+2');
  await expect(page.getByRole('heading', { name: '任务', exact: true })).toBeVisible();
  await expect(page.getByText('每天', { exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: '取消任务', exact: true })).toHaveCount(1);
  await page.getByRole('button', { name: '取消任务', exact: true }).click();
  await page.keyboard.press('Escape');
  await expect(page.getByRole('dialog')).toHaveCount(0);
  await page.getByRole('button', { name: '取消任务', exact: true }).click();
  await page.getByRole('dialog').getByRole('button', { name: '取消任务', exact: true }).click();
  await expect(page.getByRole('heading', { name: '任务 #4', exact: true })).toHaveCount(0);

  await nav(page, '记忆').click();
  await page.getByRole('link', { name: '每周备份' }).click();
  await expect(page.getByRole('heading', { name: '核对清单' })).toBeVisible();
  await page.getByRole('textbox', { name: '搜索记忆' }).fill('离线副本');
  await expect(page.getByRole('button', { name: '备份.md' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'MEMORY.md' })).toHaveCount(0);
  await page.getByRole('button', { name: '立即整理记忆' }).click();
  await expect(page.getByRole('button', { name: '正在整理…' })).toBeDisabled();
  await expect(page.getByText('已整理记忆：核对了 3 条记录，更新了 1 份笔记。')).toBeVisible();

  await nav(page, '记录').click();
  await expect(page.getByText('新话题', { exact: true })).toBeAttached();
  await expect(page.getByText('{"status":"ok","steps":2}')).toHaveCount(0);
  await page.getByRole('checkbox', { name: '显示事件' }).check();
  await expect(page.getByText('{"status":"ok","steps":2}')).toBeAttached();
  await page.getByRole('button', { name: '更早', exact: true }).click();
  await expect(page.getByText('历史记录 1', { exact: true })).toBeAttached();
  await page.getByRole('button', { name: '较新', exact: true }).click();
  await expect(page.getByText('新话题', { exact: true })).toBeAttached();
  await page.getByRole('textbox', { name: '搜索记录' }).fill('备份');
  await page.getByRole('button', { name: '搜索', exact: true }).click();
  await expect(page.locator('mark').first()).toHaveText('备份');
  await page.locator('.hit').first().click();
  await expect(page.locator('.highlight-entry')).toBeVisible();

  await nav(page, 'MCP').click();
  await expect(page.getByText('notes__find_note')).toBeVisible();
  await page.getByRole('button', { name: '撤销全部', exact: true }).click();
  await page.getByRole('dialog').getByRole('button', { name: '撤销全部', exact: true }).click();
  await expect(page.getByText('calendar/example.invalid', { exact: true })).toHaveCount(0);
  await page.getByRole('button', { name: '登录', exact: true }).click();
  await expect(page.getByText('/mcp login calendar', { exact: true })).toBeVisible();

  await nav(page, 'MCP').click();
  await page.getByRole('button', { name: '发现提示词', exact: true }).click();
  await page.getByText('工作小结', { exact: true }).click();
  await page.getByRole('textbox', { name: /team/ }).fill('核心 "一组"');
  await page.getByRole('button', { name: '在对话中运行' }).click();
  await expect(page.getByText('/mcp prompt notes standup team="核心 \\"一组\\""', { exact: true })).toBeVisible();
});

test('recovers a startup error and an unexpected exit, then reaps the backend and its worker', async ({ launch }) => {
  const { page, app, close, data, config } = await launch({ invalid: true, worker: true });
  await expect(page.getByRole('heading', { name: 'Cortana 启动失败' })).toBeVisible();
  await expect(page.getByRole('button', { name: '打开配置文件' })).toBeVisible();
  await writeFile(config, '# recovered fixture\n');
  await page.getByRole('button', { name: '重试' }).click();
  await expect(composer(page)).toBeEnabled();
  const readPid = async (kind: string) => Number(await readFile(join(data, `fake-${kind}.pid`), 'utf8'));
  const first = [await readPid('backend'), await readPid('worker')];
  await send(page, '模拟连接中断');
  await expect(page.getByRole('heading', { name: '后端已断开' })).toBeVisible();
  await expect.poll(() => first.every((pid) => !running(pid))).toBe(true);
  await page.getByRole('button', { name: '重新连接' }).click();
  await expect(composer(page)).toBeEnabled();
  const pids = [app.process().pid!, await readPid('backend'), await readPid('worker')];
  expect(pids.every(running)).toBe(true);
  await close();
  await expect.poll(() => pids.every((pid) => !running(pid))).toBe(true);
});
