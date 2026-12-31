import { execFileSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { access, appendFile, mkdir, readFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { _electron, expect, test, type ElectronApplication, type Page } from '@playwright/test';
import { createRealFixture, releaseBinary, releaseMissing, running } from './real-fixture.mjs';

const desktop = fileURLToPath(new URL('../', import.meta.url));
const bundle = process.env.CORTANA_PACKAGE_APP
  ? resolve(process.env.CORTANA_PACKAGE_APP)
  : process.platform === 'win32'
    ? join(desktop, 'release/win-unpacked')
    : join(desktop, 'release', process.arch === 'x64' ? 'mac' : `mac-${process.arch}`, 'Cortana.app');
const packagedBackend = join(bundle, process.platform === 'win32' ? 'resources/bin/cortana.exe' : 'Contents/Resources/bin/cortana');
const realLayerfsBin = process.env.CORTANA_REAL_LAYERFS_BIN ? resolve(process.env.CORTANA_REAL_LAYERFS_BIN) : '';
const screenshotDir = process.env.CORTANA_LAYERFS_SCREENSHOT_DIR ? resolve(process.env.CORTANA_LAYERFS_SCREENSHOT_DIR) : '';

const menuTrigger = (page: Page) => page.getByRole('button', { name: '功能菜单', exact: true });
const nav = (page: Page, name: string) => page.getByRole('navigation', { name: '功能导航' }).getByRole('button', { name, exact: true });
const settingsNav = (page: Page, name: string) => page.getByRole('navigation', { name: '设置分类' }).getByRole('button', { name, exact: true });
const composer = (page: Page) => page.getByRole('textbox', { name: '消息', exact: true });

function processTree(pid: number) {
  const tree = [pid];
  try {
    const rows = execFileSync('/bin/ps', ['-ax', '-o', 'pid=', '-o', 'ppid='], { encoding: 'utf8', timeout: 2000 })
      .trim().split('\n').map((row) => row.trim().split(/\s+/).map(Number));
    for (const parent of tree) {
      for (const [child, ppid] of rows) if (ppid === parent && child !== parent) tree.push(child);
    }
  } catch (error) {
    if (!['EACCES', 'EPERM'].includes((error as NodeJS.ErrnoException).code ?? '')) throw error;
  }
  return tree;
}

async function openSettingsCategory(page: Page, category: string) {
  await menuTrigger(page).click();
  await nav(page, '设置').click();
  await settingsNav(page, category).click();
}

async function setTheme(page: Page, theme: 'light' | 'dark') {
  const category = page.getByRole('combobox', { name: '设置分类' });
  if (await category.isVisible()) await category.selectOption('general');
  else await settingsNav(page, '通用').click();
  await page.getByRole('combobox', { name: '外观', exact: true }).selectOption(theme);
  await expect(page.locator(':root')).toHaveAttribute('data-theme', theme);
}

async function capture(page: Page, name: string) {
  if (!screenshotDir) return;
  await mkdir(screenshotDir, { recursive: true });
  await page.screenshot({ path: join(screenshotDir, name), fullPage: false, animations: 'disabled' });
}

async function closeFixture(fixture: Awaited<ReturnType<typeof createRealFixture>>, app: ElectronApplication | undefined,
  page: Page | undefined, pids: Set<number>) {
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
    await fixture.close();
    await expect(access(fixture.root)).rejects.toMatchObject({ code: 'ENOENT' });
  }
}

async function resizeHidden(app: ElectronApplication, page: Page, width: number) {
  expect(await app.evaluate(({ BrowserWindow }, width) => {
    const window = BrowserWindow.getAllWindows()[0];
    // Exercise the narrowest settings container below the normal desktop minimum.
    if (width < window.getMinimumSize()[0]) window.setMinimumSize(width, window.getMinimumSize()[1]);
    window.setContentSize(width, 780);
    return { visible: window.isVisible(), focused: window.isFocused() };
  }, width)).toEqual({ visible: false, focused: false });
  await expect.poll(() => page.evaluate(() => [innerWidth, innerHeight])).toEqual([width, 780]);
}

async function checkLayout(page: Page, screenshot?: string) {
  const card = page.locator('.layerfs-settings');
  await card.evaluate(async (node) => {
    await document.fonts.ready;
    node.scrollIntoView({ block: 'start', behavior: 'instant' });
    await new Promise(requestAnimationFrame);
  });
  for (const selector of ['.settings-pane', '.config-body', '.layerfs-settings']) {
    const overflow = await page.locator(selector).evaluate((node) => node.scrollWidth - node.clientWidth);
    expect(overflow, selector).toBeLessThanOrEqual(0);
  }
  if (screenshot) await capture(page, screenshot);
}

test('real backend preserves legacy agents across LayerFS edits, restarts and responsive themes', async ({}, info) => {
  test.skip(!existsSync(releaseBinary), releaseMissing);
  test.skip(!realLayerfsBin, 'Set CORTANA_REAL_LAYERFS_BIN to the LayerFS v2.0.1 executable.');
  expect(existsSync(realLayerfsBin)).toBe(true);
  info.setTimeout(90_000);
  const fixture = await createRealFixture({ stdioOnly: true });
  const agentSections = `[claude_code]
command = "legacy-claude"
approval = "auto"

[codex]
command = "legacy-codex"
approval = "ask"

[dsh]
command = "legacy-dsh"
approval = "ask"`;
  const errors: string[] = [];
  const pids = new Set<number>();
  let app: ElectronApplication | undefined;
  let page: Page | undefined;
  try {
    await appendFile(fixture.config, '\n' + agentSections + '\n');
    expect(await readFile(fixture.config, 'utf8')).not.toContain('[code_agent.layerfs]');
    app = await _electron.launch({
      cwd: desktop, args: ['--disable-background-networking', '--disable-component-update', desktop],
      chromiumSandbox: true, timeout: 15_000,
      env: {
        ...fixture.env, CORTANA_DESKTOP_E2E: '1', CORTANA_BIN: releaseBinary,
        CORTANA_DESKTOP_USER_DATA: join(fixture.root, 'electron'),
      },
    });
    app.context().on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
    app.context().on('weberror', (error) => errors.push(error.error().message));
    page = await app.firstWindow();
    await resizeHidden(app, page, 1180);
    await expect(composer(page)).toBeEnabled({ timeout: 20_000 });
    const initial = await page.evaluate(async () => (await window.cortana.snapshot()).backend);
    expect(initial.status?.data_dir).toBe(fixture.data);
    expect(initial.pid).toBeTruthy();
    pids.add(initial.pid!);

    await page.keyboard.press('ControlOrMeta+,');
    await setTheme(page, 'light');
    await expect(page.getByRole('switch', { name: '开启全局 Bypass' })).toBeEnabled();
    const search = page.getByRole('searchbox', { name: '搜索设置' });
    const find = async (query: string) => {
      await search.focus();
      await search.pressSequentially(query);
      await search.press('Enter');
    };
    await find('LayerFS');
    await expect(settingsNav(page, 'Code Agent')).toHaveAttribute('aria-current', 'page');
    const card = page.getByRole('region', { name: 'LayerFS', exact: true });
    const badge = card.locator('.card-header .badge');
    const dependency = card.locator('.layerfs-status .badge');
    const toggle = card.getByRole('switch', { name: '启用 LayerFS 工作区' });
    const paths = card.locator('details');
    const summary = paths.locator('summary');
    const command = card.getByRole('textbox', { name: 'LayerFS 命令', exact: true });
    const restart = page.locator('.view-header').getByRole('button', { name: '重启后端', exact: true });
    const notice = page.locator('.config-notice');
    const save = async (expected: string) => {
      await page!.keyboard.press('ControlOrMeta+s');
      await expect(notice).toHaveText('已保存，重启后端后生效。');
      await expect(restart).toHaveClass(/\bprimary\b/);
      await expect(badge).toHaveText(expected);
    };
    const restartBackend = async () => {
      await restart.click();
      await expect.poll(async () => {
        const { phase, pid } = await page!.evaluate(async () => (await window.cortana.snapshot()).backend);
        if (phase !== 'ready' || !pid || pids.has(pid)) return false;
        pids.add(pid);
        return true;
      }, { timeout: 20_000 }).toBe(true);
      await expect(notice).toHaveCount(0);
    };

    await expect(toggle).toBeFocused();
    await expect(toggle).not.toBeChecked();
    await expect(badge).toHaveText('已关闭（默认）');
    await expect(dependency).toHaveText('缺少依赖');
    await expect(card).not.toHaveAttribute('data-state');
    await expect(paths).toHaveJSProperty('open', false);
    for (const name of ['Claude Code', 'Codex', 'DeepSeek Harness']) {
      await expect(page.getByRole('button', { name: '配置 ' + name, exact: true })).toContainText('已启用');
    }
    await checkLayout(page, '01-wide-light-default-off-missing-dep.png');

    await page.keyboard.press('Space');
    await expect(toggle).toBeChecked();
    await expect(badge).toHaveText('待保存开启');
    await expect(card).toHaveAttribute('data-state', 'warning');
    await expect(paths).toHaveJSProperty('open', true);
    await save('已保存开启 · 重启后端后生效');
    await checkLayout(page, '02-wide-light-pending-restart.png');
    await restartBackend();
    await expect(badge).toHaveText('当前后端已开启');
    await expect(dependency).toHaveText('缺少依赖');
    await settingsNav(page, '通用').click();
    await expect(page.locator('.backend-details')).toContainText('已开启 · 依赖不可用');

    await find('layerfs.command');
    await expect(command).toBeFocused();
    await command.fill(realLayerfsBin);
    await expect(badge).toHaveText('待保存更改');
    await save('已保存更改 · 重启后端后生效');
    await restartBackend();
    await expect(dependency).toHaveText('依赖可用 · v2.0.1');
    await expect(badge).toHaveText('当前后端已开启');
    await expect(card).toHaveAttribute('data-state', 'active');
    await expect(summary).toHaveText('命令与目录设置（可选）');
    await summary.focus();
    await page.keyboard.press('Enter');
    await expect(command).toBeHidden();
    await page.keyboard.press('Enter');
    await expect(command).toBeVisible();
    await checkLayout(page, '03-wide-light-enabled-v201.png');

    await setTheme(page, 'dark');
    await expect(page.locator('.backend-details')).toContainText('已开启 · v2.0.1');
    await settingsNav(page, 'Code Agent').click();
    await expect(command).toHaveValue(realLayerfsBin);
    await checkLayout(page, '04-wide-dark-enabled-v201.png');

    await resizeHidden(app, page, 560);
    const category = page.getByRole('combobox', { name: '设置分类' });
    await expect(category).toBeVisible();
    await setTheme(page, 'light');
    await category.selectOption('code_agent');
    await expect(dependency).toHaveText('依赖可用 · v2.0.1');
    await checkLayout(page, '05-narrow-light-enabled-v201.png');
    await setTheme(page, 'dark');
    await category.selectOption('code_agent');
    await toggle.click();
    await expect(toggle).not.toBeChecked();
    await expect(badge).toHaveText('待保存关闭');
    await save('已保存关闭 · 重启后端后生效');
    await checkLayout(page, '06-narrow-dark-pending-restart.png');
    await resizeHidden(app, page, 375);
    await checkLayout(page);
    await resizeHidden(app, page, 560);
    await restartBackend();
    await expect(badge).toHaveText('已关闭（默认）');
    await expect(toggle).not.toBeChecked();
    const savedToml = await readFile(fixture.config, 'utf8');
    expect(savedToml).toMatch(/^\[code_agent\.layerfs\]\n(?:[^\[]*\n)?enabled = false$/m);
    expect(savedToml).toContain(agentSections);
    for (const [name, executable, approval] of [
      ['Claude Code', 'legacy-claude', ''],
      ['Codex', 'legacy-codex', 'ask'],
      ['DeepSeek Harness', 'legacy-dsh', 'ask'],
    ]) {
      await page.getByRole('button', { name: '配置 ' + name, exact: true }).click();
      await expect(page.getByRole('heading', { name, exact: true })).toBeVisible();
      await expect(page.getByRole('textbox', { name: '启动命令', exact: true })).toHaveValue(executable);
      await expect(page.getByLabel('审批方式')).toHaveValue(approval);
      await expect(page.getByRole('alert')).toHaveCount(0);
      await page.locator('.config-body').getByRole('button', { name: 'Code Agent', exact: true }).click();
    }
    await expect(page.locator('.config-save-bar')).toHaveCount(0);
    await expect(page.getByRole('alert')).toHaveCount(0);
    expect(errors).toEqual([]);
  } finally {
    await closeFixture(fixture, app, page, pids);
  }
});

test('packaged Settings → Code Agent → LayerFS toggle, availability, restart persistence, and screenshots @package', async ({}, info) => {
  test.skip(!existsSync(packagedBackend), `Packaged app missing at ${bundle}. Build with desktop/scripts/package.mjs first.`);
  info.setTimeout(90_000);
  expect(process.env.CORTANA_BIN ?? '').toBe('');

  const fixture = await createRealFixture();
  await appendFile(fixture.config, `
[code_agent]
default = "claude_code"

[claude_code]
approval = "auto"

[codex]
approval = "ask"

[dsh]
approval = "ask"
`);

  let app: ElectronApplication | undefined;
  let page: Page | undefined;
  const pids = new Set<number>();
  const errors: string[] = [];

  try {
    app = await _electron.launch({
      executablePath: join(bundle, process.platform === 'win32' ? 'Cortana.exe' : 'Contents/MacOS/Cortana'),
      args: process.platform === 'win32'
        ? ['--force-device-scale-factor=1', '--disable-backgrounding-occluded-windows',
            '--disable-renderer-backgrounding', '--disable-features=CalculateNativeWinOcclusion']
        : [],
      cwd: desktop,
      chromiumSandbox: true,
      timeout: 20_000,
      env: {
        ...fixture.env,
        CORTANA_DESKTOP_E2E: '1',
        CORTANA_DESKTOP_USER_DATA: join(fixture.root, 'electron'),
      },
    });
    app.context().on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
    app.context().on('weberror', (error) => errors.push(error.error().message));
    page = await app.firstWindow();
    expect(await app.evaluate(({ BrowserWindow }) => {
      const window = BrowserWindow.getAllWindows()[0];
      return { visible: window.isVisible(), focused: window.isFocused() };
    })).toEqual({ visible: false, focused: false });

    await expect(composer(page)).toBeEnabled({ timeout: 20_000 });
    const initialPid = await page.evaluate(async () => (await window.cortana.snapshot()).backend.pid);
    expect(initialPid).toBeTruthy();
    if (initialPid) pids.add(initialPid);

    await openSettingsCategory(page, '通用');
    await setTheme(page, 'light');
    await expect(page.getByText('已连接', { exact: true })).toBeVisible();
    await expect(page.locator('.backend-details')).toContainText('LayerFS');
    await expect(page.locator('.backend-details')).toContainText('已关闭（默认）');

    await settingsNav(page, 'Code Agent').click();
    const layerfsCard = page.getByRole('region', { name: 'LayerFS', exact: true });
    await expect(layerfsCard).toBeVisible();
    const toggle = layerfsCard.getByRole('switch', { name: '启用 LayerFS 工作区', exact: true });
    await expect(toggle).not.toBeChecked();
    await expect(layerfsCard).toContainText('已关闭（默认）');
    await expect(layerfsCard).toContainText(process.platform === 'win32' ? '平台不支持' : '缺少依赖');
    const checkAgents = async (enabled: boolean) => {
      const features = await page!.evaluate(async () => (await window.cortana.snapshot()).backend.status?.features);
      expect(features).toMatchObject({
        claude_code: true, codex: true, dsh: true,
        code_agent: { configured_default: 'claude_code', default: 'claude_code', layerfs: { enabled } },
      });
      expect(features?.code_agent?.agents.find((agent) => agent.id === 'dsh')?.approval).toBe('ask');
      await expect(page!.getByRole('button', { name: '配置 DeepSeek Harness' })).toContainText('已启用');
    };
    await checkAgents(false);
    await layerfsCard.scrollIntoViewIfNeeded();
    await capture(page, '01-settings-code-agent-layerfs-default-off-light.png');

    // Toggle ON -> save -> restart -> verify active ON even with missing dependency.
    await toggle.click();
    await expect(toggle).toBeChecked();
    await expect(layerfsCard).toContainText('待保存开启');
    await page.getByRole('button', { name: '保存更改', exact: true }).click();
    await expect(layerfsCard).toContainText('已保存开启 · 重启后端后生效');
    await page.getByRole('button', { name: '重启后端', exact: true }).click();
    await expect(layerfsCard).toContainText('当前后端已开启', { timeout: 20_000 });
    const secondPid = await page.evaluate(async () => (await window.cortana.snapshot()).backend.pid);
    expect(secondPid && secondPid !== initialPid).toBeTruthy();
    if (secondPid) pids.add(secondPid);
    await checkAgents(true);

    await settingsNav(page, '通用').click();
    await expect(page.locator('.backend-details')).toContainText('已开启 · 依赖不可用');

    // If real LayerFS binary is provided, configure its command path, save, restart, verify live version 2.0.1 & capture light + dark screenshots.
    await settingsNav(page, 'Code Agent').click();
    if (realLayerfsBin && existsSync(realLayerfsBin)) {
      const commandInput = layerfsCard.getByRole('textbox', { name: 'LayerFS 命令', exact: true });
      if (!await commandInput.isVisible()) {
        await layerfsCard.getByText('命令与目录设置（可选）', { exact: true }).click();
      }
      await expect(commandInput).toBeVisible();
      await commandInput.fill(realLayerfsBin);
      await page.getByRole('button', { name: '保存更改', exact: true }).click();
      await page.getByRole('button', { name: '重启后端', exact: true }).click();
      await expect(layerfsCard).toContainText('依赖可用 · v2.0.1', { timeout: 20_000 });
      await expect(layerfsCard).toContainText('当前后端已开启');
      const thirdPid = await page.evaluate(async () => (await window.cortana.snapshot()).backend.pid);
      if (thirdPid) pids.add(thirdPid);

      await layerfsCard.scrollIntoViewIfNeeded();
      await capture(page, '02-settings-code-agent-layerfs-enabled-v201-light.png');

      await setTheme(page, 'dark');
      await expect(page.locator('.backend-details')).toContainText('已开启 · v2.0.1');
      await settingsNav(page, 'Code Agent').click();
      await layerfsCard.scrollIntoViewIfNeeded();
      await capture(page, '03-settings-code-agent-layerfs-enabled-v201-dark.png');
    }

    // Toggle back OFF -> save -> restart -> verify restored OFF state and persisted config.
    await toggle.click();
    await expect(toggle).not.toBeChecked();
    await expect(layerfsCard).toContainText('待保存关闭');
    await page.getByRole('button', { name: '保存更改', exact: true }).click();
    await expect(layerfsCard).toContainText('已保存关闭 · 重启后端后生效');
    await page.getByRole('button', { name: '重启后端', exact: true }).click();
    await expect(layerfsCard).toContainText('已关闭（默认）', { timeout: 20_000 });
    const finalPid = await page.evaluate(async () => (await window.cortana.snapshot()).backend.pid);
    if (finalPid) pids.add(finalPid);
    await checkAgents(false);

    const savedToml = await readFile(fixture.config, 'utf8');
    expect(savedToml).toContain('[code_agent.layerfs]');
    expect(savedToml).toContain('enabled = false');

    await expect(page.getByRole('alert')).toHaveCount(0);
    expect(errors).toEqual([]);
  } finally {
    await closeFixture(fixture, app, page, pids);
  }
});
