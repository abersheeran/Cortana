import { app, BrowserWindow, clipboard, dialog, globalShortcut, ipcMain, nativeImage, nativeTheme, Notification, powerMonitor, protocol, screen, shell } from 'electron';
import type { MessageBoxOptions, Rectangle } from 'electron';
import { mkdirSync, writeFileSync } from 'node:fs';
import { stat } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { homedir } from 'node:os';
import { dirname, isAbsolute, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { Backend } from './main/backend.js';
import { editConfiguration } from './main/configuration.js';
import { batchUpdates } from './main/updates.js';
import { attachmentPreview, inspectFiles, isAttachmentPath } from './main/attachments.js';
import { FilePreviewService } from './main/files.js';
import { MemoryNotes } from './main/memory.js';
import { appPath, macPermissions, permissionAction } from './main/permissions.js';
import { dragPermissionApp, permissionIcon, showPermissionPanel } from './main/permission-drag.js';
import { PreferenceStore, windowMinimum } from './main/preferences.js';
import { backendEnvironment, DiagnosticLog } from './main/system.js';
import { externalUrl, isActiveChannel, shouldConfirmQuit, type DesktopUpdate, type InspectedFiles, type PermissionAction, type Preferences, type RevealItem } from './shared/desktop.js';
import { rpcFailure, turnKey, type Params, type Result } from './shared/protocol.js';

const testMode = process.env.CORTANA_DESKTOP_E2E === '1';
const userData = process.env.CORTANA_DESKTOP_USER_DATA;
const binOverride = process.env.CORTANA_BIN;
const configOverride = process.env.CORTANA_CONFIG ? resolve(process.env.CORTANA_CONFIG) : undefined;
const dist = dirname(fileURLToPath(import.meta.url));
const entry = join(dist, 'renderer/index.html');
const entryUrl = pathToFileURL(entry).href;
const windows = process.platform === 'win32';
const hotkey = windows ? 'Control+Alt+Space' : 'Control+Option+Space';
const loginItemAvailable = app.isPackaged && process.platform === 'darwin';
const updateId = process.env.CORTANA_DESKTOP_UPDATE;
let rendererConnected = false;
let updateReported = false;

let window: BrowserWindow | null = null;
let backend: Backend;
let files: FilePreviewService;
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

protocol.registerSchemesAsPrivileged([{
  scheme: 'cortana-preview',
  privileges: {
    standard: true, secure: true, supportFetchAPI: false, bypassCSP: false, allowServiceWorkers: false, corsEnabled: false,
  },
}]);
app.setName('Cortana');
if (windows) app.setAppUserModelId('dev.abersheeran.cortana');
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
  files = new FilePreviewService(backendCwd());
  protocol.handle('cortana-preview', (request) => files.respond(request));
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

function backendCwd() {
  return testMode && configOverride ? dirname(configOverride) : app.getPath('home');
}

function backendBinary() {
  const name = windows ? 'cortana.exe' : 'cortana';
  return binOverride
    ? (/[\\/]/.test(binOverride) ? resolve(binOverride) : binOverride)
    : app.isPackaged
      ? join(process.resourcesPath, 'bin', name)
      : resolve(dist, '../../target/desktop/release', name);
}

async function startBackend() {
  const env = await environment;
  if (quitting) return;
  if (!configOverride && env.HOME) backend.state.configPath = join(env.HOME, '.cortana/config.toml');
  backend.start(backendBinary(), configOverride, backendCwd(), env);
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

function applyWindowMaterial(win: BrowserWindow) {
  if (process.platform !== 'darwin') return;
  try {
    const install: (handle: Buffer) => boolean = createRequire(import.meta.url)('./main/glass.node');
    if (install(win.getNativeWindowHandle())) return;
  } catch {
    log.add('原生玻璃材质不可用，使用系统侧栏材质');
  }
  win.setVibrancy('sidebar');
}

function createWindow() {
  window = new BrowserWindow({
    width: 1120,
    height: 760,
    ...visibleBounds(preferences.bounds),
    ...windowMinimum,
    show: false,
    paintWhenInitiallyHidden: true,
    focusable: !testMode,
    titleBarStyle: windows ? 'default' : 'hiddenInset',
    autoHideMenuBar: windows,
    // Chromium must create a translucent widget before AppKit installs the glass.
    // A clear background alone lets the previous frame bleed into transparent areas.
    transparent: process.platform === 'darwin',
    backgroundColor: windows ? (nativeTheme.shouldUseDarkColors ? '#152021' : '#f7f8f6') : '#00000000',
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
  if (windows) {
    window.removeMenu();
    window.on('session-end', quitWithoutConfirmation);
  }
  applyWindowMaterial(window);
  const content = window.webContents;
  content.session.setPermissionRequestHandler((_wc, _permission, callback) => callback(false));
  content.setWindowOpenHandler(({ url }) => {
    void openExternal(url).catch(() => {});
    return { action: 'deny' };
  });
  content.on('will-navigate', (event) => event.preventDefault());
  content.on('will-frame-navigate', (details) => {
    if (details.isMainFrame || !files.canNavigate(details.url, details.initiator?.url)) details.preventDefault();
  });
  content.on('will-redirect', (event) => event.preventDefault());
  // Keyboard events in an opaque iframe cannot bubble to the workspace.
  content.on('before-input-event', (event, input) => {
    if (input.type === 'keyDown' && input.key === 'Escape' && !input.isComposing && !input.isAutoRepeat &&
        content.focusedFrame?.url.startsWith('cortana-preview:')) {
      event.preventDefault();
      send({ type: 'preview-escape' });
    }
  });
  window.on('close', (event) => {
    if (!quitting && !testMode && windows) {
      event.preventDefault();
      app.quit();
    } else if (!quitting && !testMode && process.platform === 'darwin') {
      event.preventDefault();
      rememberBounds();
      window?.hide();
    }
  });
  window.on('closed', () => {
    files.closeAll();
    window = null;
  });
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

const send = batchUpdates((updates) => {
  if (window && !window.isDestroyed() && !window.webContents.isDestroyed()) {
    window.webContents.send('desktop:update', updates);
  }
});

// A running process alone doesn't mean the new renderer and backend can talk.
function reportUpdateReady() {
  if (updateReported || !rendererConnected || backend.state.phase !== 'ready' || !app.isPackaged ||
      testMode || !updateId || !/^[a-f0-9]{32}$/.test(updateId)) return;
  updateReported = true;
  try {
    writeFileSync(join(dirname(appPath), '.ready-' + updateId), `${process.pid} ${backend.state.pid}`, {
      flag: 'wx', mode: 0o600,
    });
  } catch {
    log.add('无法向本地更新程序报告启动状态。');
  }
}

function publish(update: DesktopUpdate) {
  if (update.type === 'backend') reportUpdateReady();
  if (update.type === 'event') files.observe(update.event);
  if (update.type === 'backend' && update.state.phase !== 'ready') files.clearTurns();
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
      try {
        const result = await backend.request('code_sessions') as Result<'code_sessions'>;
        path = result.sessions.find((s) => s.id === value.id && (value.agent === undefined || s.agent === value.agent))?.cwd;
      } catch (error) {
        // Older v4 hosts only know Claude sessions. Never resolve a Codex ID there.
        if (backend.state.status?.features.code_agent || (value.agent !== undefined && value.agent !== 'claude_code')) throw error;
        const legacy = await backend.request('claude_sessions') as Result<'claude_sessions'>;
        path = legacy.sessions.find((s) => s.id === value.id)?.cwd;
      }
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

function rememberAttachmentFiles(attachments: unknown) {
  if (!Array.isArray(attachments)) return;
  for (const file of attachments) {
    if (!isAttachmentPath(file?.path)) continue;
    knownAttachmentPaths.add(file.path);
    files.rememberAttachment(file.path);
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
    rendererConnected = true;
    reportUpdateReady();
    const navigation = pendingNavigation;
    pendingNavigation = null;
    return { backend: backend.state, preferences: preferences.values, navigation, loginItemAvailable };
  });
  // Errors thrown by ipcMain.handle lose their properties in the renderer.
  handle('request', async (method: unknown, params: unknown) => {
    try {
      const result = await backend.request(method, params);
      if (method === 'send') {
        files.rememberText((params as Params<'send'>)?.text);
        rememberAttachmentFiles((result as Result<'send'>)?.attachments);
      }
      if (method === 'history') {
        const items = (result as Result<'history'>)?.items;
        if (Array.isArray(items)) {
          files.rememberHistory(items);
          for (const item of items) rememberAttachmentFiles(item?.attachments);
        }
      }
      if (method === 'transcript_read') {
        for (const entry of (result as Result<'transcript_read'>)?.entries ?? []) files.rememberText(entry.text);
      }
      if (method === 'task_trace') files.rememberTaskTargets((result as Result<'task_trace'>)?.trace?.steps);
      if (method === 'tasks') {
        for (const task of (result as Result<'tasks'>)?.tasks ?? []) files.rememberTaskTargets(task.active_run?.steps);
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
  handle('configuration', async (request: unknown) => {
    const env = await environment;
    const path = configOverride ?? join(env.HOME || homedir(), '.cortana/config.toml');
    return editConfiguration(backendBinary(), path, backendCwd(), env, request);
  });
  handle('logs', () => log.tail());
  async function permissionHost() {
    if (testMode || process.platform !== 'darwin') throw new Error('当前环境不支持 macOS 系统权限。');
    return { env: await environment, cwd: backendCwd(), peekaboo: backend.state.status?.features.peekaboo };
  }
  handle('mac-permissions', async () => {
    const host = await permissionHost();
    const [status, icon] = await Promise.all([macPermissions(host), permissionIcon()]);
    if (icon) status.app.icon = icon;
    return status;
  });
  handle('drag-permission-app', () => {
    if (testMode || !window || process.platform !== 'darwin') throw new Error('无法拖动应用。');
    dragPermissionApp(window.webContents);
  });
  handle('permission-action', async (input: PermissionAction) => {
    const owner = window;
    await permissionAction(await permissionHost(), input);
    if (input.action === 'settings' && input.showDrag === true && owner && owner === window && owner.isVisible()) {
      showPermissionPanel(owner, dist);
    }
  });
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
  handle('pick-directory', async () => {
    if (!window) return null;
    const result = await dialog.showOpenDialog(window, { properties: ['openDirectory', 'createDirectory'], buttonLabel: '选择目录' });
    return result.canceled ? null : result.filePaths[0] ?? null;
  });
  handle('pick-files', async () => {
    const options = { properties: ['openFile', 'multiSelections'] } satisfies Electron.OpenDialogOptions;
    const result = window ? await dialog.showOpenDialog(window, options) : await dialog.showOpenDialog(options);
    return inspectAttachmentFiles(result.canceled ? [] : result.filePaths);
  });
  handle('inspect-files', inspectAttachmentFiles);
  handle('preview-file', (target: unknown, basePath?: string) => files.preview(target, basePath));
  handle('close-file-preview', (token: string) => files.close(token));
  handle('open-local-file', async (target: unknown) => {
    const path = await files.existingPath(target);
    if (testMode) return;
    const error = await shell.openPath(path);
    if (error) throw new Error('无法用默认应用打开此文件。');
  });
  handle('reveal-local-file', async (target: unknown) => {
    const path = await files.existingPath(target);
    if (!testMode) shell.showItemInFolder(path);
  });
  handle('attachment-preview', (path: unknown) =>
    isAttachmentPath(path) && knownAttachmentPaths.has(path) ? attachmentPreview(path, thumbnail) : null);
  handle('reveal-attachment', async (path: unknown) => {
    if (!isAttachmentPath(path) || !knownAttachmentPaths.has(path)
      || !await stat(path).then((info) => info.isFile(), () => false)) {
      throw new Error(windows ? '无法在文件资源管理器中找到此附件。' : '无法在访达中找到此附件。');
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
