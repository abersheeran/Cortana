import { app, BrowserWindow, clipboard, dialog, globalShortcut, ipcMain, nativeImage, nativeTheme, Notification, powerMonitor, screen, shell } from 'electron';
import type { MessageBoxOptions, Rectangle } from 'electron';
import { mkdirSync } from 'node:fs';
import { stat } from 'node:fs/promises';
import { homedir } from 'node:os';
import { dirname, isAbsolute, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { Backend } from './main/backend.js';
import { attachmentPreview, inspectFiles, isAttachmentPath } from './main/attachments.js';
import { MemoryNotes } from './main/memory.js';
import { PreferenceStore } from './main/preferences.js';
import { backendEnvironment, DiagnosticLog } from './main/system.js';
import { externalUrl, isActiveChannel, shouldConfirmQuit, type DesktopUpdate, type InspectedFiles, type Preferences, type RevealItem } from './shared/desktop.js';
import { rpcFailure, turnKey, type Result } from './shared/protocol.js';

const testMode = process.env.CORTANA_DESKTOP_E2E === '1';
const userData = process.env.CORTANA_DESKTOP_USER_DATA;
const binOverride = process.env.CORTANA_BIN;
const configOverride = process.env.CORTANA_CONFIG ? resolve(process.env.CORTANA_CONFIG) : undefined;
const dist = dirname(fileURLToPath(import.meta.url));
const entry = join(dist, 'renderer/index.html');
const entryUrl = pathToFileURL(entry).href;
const hotkey = 'Control+Option+Space';
const minWidth = 760;
const minHeight = 540;
const loginItemAvailable = app.isPackaged && process.platform === 'darwin';

let window: BrowserWindow | null = null;
let backend: Backend;
let preferences: PreferenceStore;
let log: DiagnosticLog;
let environment: Promise<NodeJS.ProcessEnv>;
let restarting: Promise<void> | null = null;
let pendingNavigation: string | null = null;
let quitting = false;
let quitReady = false;
let skipQuitConfirmation = false;
let quitDialog: AbortController | null = null;
let saveTimer: ReturnType<typeof setTimeout> | undefined;
const notifications = new Set<Notification>();
const knownAttachmentPaths = new Set<string>();

app.setName('Cortana');
if (testMode && (!userData || !configOverride || (!app.isPackaged && !binOverride))) {
  throw new Error('Electron E2E requires temporary userData and config paths. Unpackaged tests also require CORTANA_BIN.');
}
if (testMode) {
  const location = resolve(userData!);
  mkdirSync(location, { recursive: true });
  app.setPath('userData', location);
  app.setAppLogsPath(join(location, 'logs'));
}

if (!app.requestSingleInstanceLock()) {
  app.quit();
} else {
  app.on('second-instance', showWindow);
  app.on('activate', showWindow);
  app.on('window-all-closed', () => {
    if (process.platform !== 'darwin' || testMode) app.quit();
  });
  app.on('before-quit', (event) => {
    if (quitReady || !backend) return;
    event.preventDefault();
    if (quitting) return;
    const channels = backend.state.channels?.channels ?? [];
    if (!shouldConfirmQuit(channels, preferences.values.confirmQuit, testMode || skipQuitConfirmation)) {
      beginQuit();
      return;
    }
    if (quitDialog) return;
    quitDialog = new AbortController();
    const telegramActive = channels.some((channel) => channel.name === 'telegram' && isActiveChannel(channel));
    const options: MessageBoxOptions = {
      type: 'question', title: '退出 Cortana',
      message: telegramActive ? '退出后 Telegram 将停止接收消息' : '退出后 Cortana 将停止接收消息',
      buttons: ['退出', '取消'], defaultId: 1, cancelId: 1, checkboxLabel: '不再提示', signal: quitDialog.signal,
    };
    const answer = window?.isVisible() ? dialog.showMessageBox(window, options) : dialog.showMessageBox(options);
    void answer.then(({ response, checkboxChecked }) => {
      if (quitting || response !== 0) return;
      if (checkboxChecked) {
        try { preferences.update({ confirmQuit: false }); } catch { /* quit even if preferences cannot be saved */ }
      }
      beginQuit();
    }).catch(() => log.add('无法显示退出确认')).finally(() => { quitDialog = null; });
  });
  process.once('SIGTERM', quitWithoutConfirmation);
  process.once('SIGINT', quitWithoutConfirmation);
  void app.whenReady().then(initialize);
}

function initialize() {
  if (testMode && process.platform === 'darwin') app.setActivationPolicy('accessory');
  mkdirSync(app.getPath('userData'), { recursive: true, mode: 0o700 });
  preferences = new PreferenceStore(join(app.getPath('userData'), 'preferences.json'));
  nativeTheme.themeSource = preferences.values.theme;
  log = new DiagnosticLog(join(app.getPath('logs'), 'backend.log'));
  backend = new Backend(configOverride || join(homedir(), '.cortana/config.toml'), log, publish, testMode ? 500 : undefined);
  environment = backendEnvironment(!testMode);
  const login = loginItemAvailable && !testMode
    ? app.getLoginItemSettings() as Electron.LoginItemSettings & { wasOpenedAsHidden?: boolean }
    : null;
  if (login) preferences.values.openAtLogin = login.openAtLogin;
  powerMonitor.on('shutdown', (event?: Electron.Event) => {
    event?.preventDefault();
    quitWithoutConfirmation();
  });
  configureIpc();
  if (!login?.wasOpenedAtLogin && !login?.wasOpenedAsHidden) createWindow();
  configureShortcut();
  void startBackend();
}

function quitWithoutConfirmation() {
  skipQuitConfirmation = true;
  quitDialog?.abort();
  app.quit();
}

function beginQuit() {
  quitting = true;
  rememberBounds();
  globalShortcut.unregisterAll();
  for (const notification of notifications) notification.close();
  void Promise.allSettled([backend.stop(), environment]).then(() => {
    quitReady = true;
    app.quit();
  });
}

async function startBackend() {
  const env = await environment;
  if (quitting) return;
  if (!configOverride && env.HOME) backend.state.configPath = join(env.HOME, '.cortana/config.toml');
  const bin = binOverride
    ? (binOverride.includes('/') ? resolve(binOverride) : binOverride)
    : app.isPackaged
      ? join(process.resourcesPath, 'bin/cortana')
      : resolve(dist, '../../target/desktop/release/cortana');
  const cwd = testMode && configOverride ? dirname(configOverride) : app.getPath('home');
  backend.start(bin, configOverride, cwd, env);
}

function showWindow() {
  if (!backend || quitting || testMode) return;
  if (!window) {
    createWindow();
    return;
  }
  if (window.isMinimized()) window.restore();
  window.show();
  window.focus();
}

function visibleBounds(bounds?: Rectangle) {
  if (!bounds) return undefined;
  return screen.getAllDisplays().some(({ workArea: area }) => {
    const width = Math.min(bounds.x + bounds.width, area.x + area.width) - Math.max(bounds.x, area.x);
    const height = Math.min(bounds.y + bounds.height, area.y + area.height) - Math.max(bounds.y, area.y);
    return width >= 240 && height >= 160;
  }) ? bounds : undefined;
}

function createWindow() {
  window = new BrowserWindow({
    width: 1120,
    height: 760,
    ...visibleBounds(preferences.bounds),
    minWidth,
    minHeight,
    show: false,
    paintWhenInitiallyHidden: true,
    focusable: !testMode,
    titleBarStyle: 'hiddenInset',
    vibrancy: 'sidebar',
    visualEffectState: 'followWindow',
    backgroundColor: nativeTheme.shouldUseDarkColors ? '#131716' : '#fbfaf7',
    webPreferences: {
      preload: join(dist, 'preload.cjs'),
      contextIsolation: true,
      sandbox: true,
      nodeIntegration: false,
      webviewTag: false,
      spellcheck: false,
      focusOnNavigation: !testMode,
      backgroundThrottling: !testMode,
    },
  });
  const content = window.webContents;
  content.session.setPermissionRequestHandler((_wc, _permission, callback) => callback(false));
  content.setWindowOpenHandler(({ url }) => {
    void openExternal(url).catch(() => {});
    return { action: 'deny' };
  });
  content.on('will-navigate', (event) => event.preventDefault());
  content.on('will-frame-navigate', (event) => event.preventDefault());
  content.on('will-redirect', (event) => event.preventDefault());
  window.on('close', (event) => {
    if (!quitting && !testMode && process.platform === 'darwin') {
      event.preventDefault();
      rememberBounds();
      window?.hide();
    }
  });
  window.on('closed', () => { window = null; });
  window.on('resize', queueBounds);
  window.on('move', queueBounds);
  if (!testMode) window.once('ready-to-show', showWindow);
  void window.loadFile(entry);
}

function queueBounds() {
  clearTimeout(saveTimer);
  saveTimer = setTimeout(rememberBounds, 200);
}

function rememberBounds() {
  clearTimeout(saveTimer);
  if (window && !window.isDestroyed() && !window.isFullScreen()) {
    try { preferences.remember(window.getNormalBounds()); } catch { /* no writable settings directory */ }
  }
}

function configureShortcut() {
  if (testMode) return;
  globalShortcut.unregister(hotkey);
  if (!preferences.values.globalShortcut) return;
  try {
    globalShortcut.register(hotkey, () => {
      if (window?.isVisible() && window.isFocused()) window.hide();
      else showWindow();
    });
  } catch {
    // A system shortcut can already use this combination.
  }
}

function send(update: DesktopUpdate) {
  if (window && !window.isDestroyed() && !window.webContents.isDestroyed()) {
    window.webContents.send('desktop:update', update);
  }
}

function publish(update: DesktopUpdate) {
  send(update);
  if (update.type !== 'event' || testMode || !preferences.values.notifications || window?.isFocused() ||
      quitting || !Notification.isSupported()) return;
  const { event, sequence } = update;
  let item: { body: string; key: string } | undefined;
  if (event.event === 'prompt') item = { body: '有一项请求需要你确认', key: 'prompt:' + event.prompt_id };
  if (event.event === 'message' && event.kind === 'task') {
    item = { body: '收到后台任务结果', key: 'event:' + sequence };
  }
  if (event.event === 'turn_finished' && event.text && !event.cancelled) {
    item = { body: '收到 Cortana 的回复', key: turnKey(event.turn) };
  }
  if (!item) return;
  const key = item.key;
  const notification = new Notification({ title: 'Cortana', body: item.body });
  notifications.add(notification);
  notification.on('click', () => {
    pendingNavigation = key;
    showWindow();
    send({ type: 'navigate', key });
    notifications.delete(notification);
  });
  notification.once('close', () => notifications.delete(notification));
  notification.once('failed', () => notifications.delete(notification));
  notification.show();
}

async function openExternal(value: unknown) {
  const url = typeof value === 'string' ? externalUrl(value) : null;
  if (!url) throw new Error('只支持 HTTP、HTTPS 和邮件链接');
  if (!testMode) await shell.openExternal(url);
}

async function notes() {
  const data = backend.state.status?.data_dir;
  if (!data) throw new Error('后端尚未提供数据目录');
  return MemoryNotes.open(data);
}

async function reveal(value: RevealItem) {
  let path: string | undefined;
  switch (value?.kind) {
    case 'config': path = backend.state.configPath; break;
    case 'data': path = backend.state.status?.data_dir; break;
    case 'memory': {
      const memory = await notes();
      path = value.path ? await memory?.resolve(value.path) : memory?.root;
      break;
    }
    case 'session': {
      const result = await backend.request('claude_sessions') as Result<'claude_sessions'>;
      path = result.sessions.find((session) => session.id === value.id)?.cwd;
      break;
    }
  }
  if (!path || !isAbsolute(path)) throw new Error('无法定位此文件或目录');
  if (!testMode) shell.showItemInFolder(path);
}

async function thumbnail(bytes: Buffer, path: string) {
  const edge = 144;
  let image = nativeImage.createFromBuffer(bytes);
  if (image.isEmpty() && process.platform === 'darwin') {
    image = await nativeImage.createThumbnailFromPath(path, { width: edge, height: edge }).catch(() => image);
  }
  if (image.isEmpty()) return null;
  const { width, height } = image.getSize();
  if (Math.max(width, height) > edge) {
    image = image.resize(width >= height ? { width: edge } : { height: edge });
  }
  return image.toDataURL();
}

function rememberAttachmentFiles(files: unknown) {
  if (!Array.isArray(files)) return;
  for (const file of files) {
    if (isAttachmentPath(file?.path)) knownAttachmentPaths.add(file.path);
  }
}

async function inspectAttachmentFiles(paths: unknown): Promise<InspectedFiles> {
  const result = await inspectFiles(paths, thumbnail);
  rememberAttachmentFiles(result.files);
  return result;
}

function configureIpc() {
  function handle<Args extends unknown[]>(channel: string, fn: (...args: Args) => unknown) {
    ipcMain.handle('desktop:' + channel, (event, ...args) => {
      const frame = event.senderFrame;
      if (event.sender !== window?.webContents || !frame || frame.parent || frame.url !== entryUrl) {
        throw new Error('无效的桌面请求来源');
      }
      return fn(...args as Args);
    });
  }

  handle('snapshot', () => {
    const navigation = pendingNavigation;
    pendingNavigation = null;
    return { backend: backend.state, preferences: preferences.values, navigation, loginItemAvailable };
  });
  // Errors thrown by ipcMain.handle lose their properties in the renderer.
  handle('request', async (method: unknown, params: unknown) => {
    try {
      const result = await backend.request(method, params);
      if (method === 'send') rememberAttachmentFiles((result as Result<'send'>)?.attachments);
      if (method === 'history') {
        const items = (result as Result<'history'>)?.items;
        if (Array.isArray(items)) {
          for (const item of items) rememberAttachmentFiles(item?.attachments);
        }
      }
      return { ok: true, result };
    } catch (error) {
      return rpcFailure(error);
    }
  });
  handle('restart', () => {
    if (!restarting && !quitting) {
      restarting = backend.stop().then(startBackend).finally(() => { restarting = null; });
    }
    return restarting;
  });
  handle('logs', () => log.tail());
  handle('preferences', (patch: unknown) => {
    const oldShortcut = preferences.values.globalShortcut;
    const values = patch && typeof patch === 'object' ? patch as Partial<Preferences> : {};
    let openAtLogin = preferences.values.openAtLogin;
    if (loginItemAvailable && !testMode && typeof values.openAtLogin === 'boolean') {
      app.setLoginItemSettings({ openAtLogin: values.openAtLogin });
      openAtLogin = app.getLoginItemSettings().openAtLogin;
    }
    const updated = preferences.update({ ...values, openAtLogin });
    nativeTheme.themeSource = updated.theme;
    if (updated.globalShortcut !== oldShortcut) configureShortcut();
    return updated;
  });
  handle('memory-list', async (query: string) => (await notes())?.list(query) ?? []);
  handle('memory-read', async (path: string) => {
    const memory = await notes();
    if (!memory) throw new Error('没有找到记忆目录');
    return memory.read(path);
  });
  handle('pick-files', async () => {
    const options = { properties: ['openFile', 'multiSelections'] } satisfies Electron.OpenDialogOptions;
    const result = window ? await dialog.showOpenDialog(window, options) : await dialog.showOpenDialog(options);
    return inspectAttachmentFiles(result.canceled ? [] : result.filePaths);
  });
  handle('inspect-files', inspectAttachmentFiles);
  handle('attachment-preview', (path: unknown) =>
    isAttachmentPath(path) && knownAttachmentPaths.has(path) ? attachmentPreview(path, thumbnail) : null);
  handle('reveal-attachment', async (path: unknown) => {
    if (!isAttachmentPath(path) || !knownAttachmentPaths.has(path)
      || !await stat(path).then((info) => info.isFile(), () => false)) {
      throw new Error('无法在访达中找到此附件。');
    }
    if (!testMode) shell.showItemInFolder(path);
  });
  handle('reveal', reveal);
  handle('open-config', async () => {
    if (testMode) return;
    const error = await shell.openPath(backend.state.configPath);
    if (error) throw new Error('无法打开配置文件，请检查此路径是否存在。');
  });
  handle('open-external', openExternal);
  handle('copy', (text: string) => {
    if (typeof text !== 'string') throw new Error('复制内容必须为文本');
    clipboard.writeText(text);
  });
}
