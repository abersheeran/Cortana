import { spawnSync, type ChildProcess } from 'node:child_process';
import type { Browser, BrowserType } from 'playwright-core';
import type { Options } from './cli.js';
import { TabManager } from './tabManager.js';

const HEADLESS_CLOSE_GRACE_MS = 1000;
const HEADLESS_POST_DISCONNECT_GRACE_MS = 250;
const HEADLESS_POST_KILL_DRAIN_MS = 500;

type PlaywrightBrowserProcess = {
  process?: ChildProcess;
  kill?: () => Promise<void>;
};

type LaunchedBrowserHandle = {
  pid?: number;
  exited: boolean;
  kill?: () => Promise<void>;
};

export type BrowserTiming = {
  closeGraceMs?: number;
  postDisconnectGraceMs?: number;
};

function isValidChildPid(pid: unknown): pid is number {
  return typeof pid === 'number' && Number.isInteger(pid) && pid > 1 && pid !== process.pid;
}

function killProcessTree(pid: number) {
  if (!isValidChildPid(pid)) return;
  if (process.platform === 'win32') {
    spawnSync('taskkill', ['/PID', String(pid), '/T', '/F'], { stdio: 'ignore' });
    return;
  }
  try {
    // Playwright launches headless Chromium/Edge with detached: true on Unix, making pid its pgid.
    process.kill(-pid, 'SIGKILL');
    return;
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== 'ESRCH') return;
  }
  try {
    process.kill(pid, 'SIGKILL');
  } catch {
    // Process already exited.
  }
}

export class BrowserSession {
  private browser?: Browser;
  private launched?: LaunchedBrowserHandle;
  private tabs?: TabManager;
  private connectingPromise?: Promise<TabManager>;
  private closePromise?: Promise<void>;
  private nextId = 1;
  private stopping = false;
  private readonly closeGraceMs: number;
  private readonly postDisconnectGraceMs: number;
  readonly supportsIsolatedContexts: boolean;
  readonly #token?: string;

  constructor(private options: Options, private chromium: BrowserType, token?: string, timing?: BrowserTiming) {
    this.supportsIsolatedContexts = !options.extension;
    this.#token = token;
    this.closeGraceMs = timing?.closeGraceMs ?? HEADLESS_CLOSE_GRACE_MS;
    this.postDisconnectGraceMs = timing?.postDisconnectGraceMs ?? HEADLESS_POST_DISCONNECT_GRACE_MS;
  }

  async getTabs(): Promise<TabManager> {
    if (this.stopping) throw new Error('Browser session is stopping.');
    if (this.tabs) return this.tabs;
    this.connectingPromise ??= this.connect().finally(() => { this.connectingPromise = undefined; });
    return this.connectingPromise;
  }

  private async open(): Promise<Browser> {
    const { headless, executablePath, browser, profile, tabGroupTitle, tabGroupColor,
      resumeSession, background, closeTabsOnDisconnect, navigationTimeout } = this.options;
    if (headless) {
      if (executablePath && (/edge-browser-window/i.test(executablePath) ||
          (!this.options.isolatedProfile && /msedge|microsoft edge/i.test(executablePath))))
        throw new Error('Headless mode requires an isolated Chromium executable.');
      // Reap any previously launched headless process that lingered after CDP disconnect before launching a new one.
      await this.reapLaunched(this.launched);
      this.launched = undefined;
      return this.chromium.launch({
        headless: true, executablePath, handleSIGINT: false, handleSIGTERM: false,
      });
    }
    if (!this.options.extension) throw new Error('Extension mode is disabled.');
    const url = new URL(`extension://${browser}/${encodeURIComponent(profile)}`);
    if (executablePath) url.searchParams.set('executablePath', executablePath);
    return this.chromium.connectOverCDP(url.toString(), {
      headers: {
        ...(this.#token ? { 'x-playwright-extension-token': this.#token } : {}),
        'x-playwright-extension-client-name': 'cortana-browser-mcp',
        'x-playwright-extension-tab-group-title': tabGroupTitle,
        'x-playwright-extension-resume-session': String(resumeSession),
        'x-playwright-extension-background': String(background),
        ...(tabGroupColor ? { 'x-playwright-extension-tab-group-color': tabGroupColor } : {}),
        ...(closeTabsOnDisconnect ? { 'x-playwright-extension-close-tabs-on-disconnect': 'true' } : {}),
      },
      timeout: navigationTimeout,
      noDefaults: true,
    });
  }

  private async captureLaunchedBrowser(browser: Browser): Promise<LaunchedBrowserHandle> {
    // Only ever inspect or track OS processes for headless browsers launched by this session.
    const impl = (browser as unknown as {
      _connection?: { toImpl?: (target: unknown) => { options?: { browserProcess?: PlaywrightBrowserProcess } } };
    })._connection?.toImpl?.(browser);
    const bp = impl?.options?.browserProcess;
    if (bp) {
      const proc = bp.process;
      const pid = isValidChildPid(proc?.pid) ? proc.pid : undefined;
      const handle: LaunchedBrowserHandle = {
        pid,
        exited: proc ? proc.exitCode !== null || proc.signalCode !== null : false,
        kill: typeof bp.kill === 'function' ? () => bp.kill!() : undefined,
      };
      proc?.once('exit', () => { handle.exited = true; });
      return handle;
    }
    // Public-API fallback via the browser's own CDP pipe if internal process handles change.
    if (typeof browser.newBrowserCDPSession === 'function') {
      try {
        const cdp = await browser.newBrowserCDPSession();
        try {
          const info = await cdp.send('SystemInfo.getProcessInfo') as {
            processInfo?: Array<{ type?: string, id?: number }>;
          };
          const pid = info.processInfo?.find(entry => entry.type === 'browser')?.id;
          if (isValidChildPid(pid)) return { pid, exited: false };
        } finally {
          await cdp.detach().catch(() => {});
        }
      } catch {
        // Ignore CDP probe failures on synthetic mocks or browsers without SystemInfo.
      }
    }
    return { exited: false };
  }

  private async reapLaunched(handle?: LaunchedBrowserHandle) {
    if (!this.options.headless || !handle || handle.exited) return;
    handle.exited = true;
    if (handle.kill) {
      await handle.kill().catch(() => {
        if (handle.pid) killProcessTree(handle.pid);
      });
      return;
    }
    if (handle.pid) killProcessTree(handle.pid);
  }

  private async teardownBrowser(browser?: Browser, handle?: LaunchedBrowserHandle) {
    if (!this.options.headless) {
      await browser?.close().catch(() => {});
      return;
    }
    if (!browser) {
      await this.reapLaunched(handle);
      return;
    }
    let settled = false;
    let closeTimer: ReturnType<typeof setTimeout> | undefined;
    let disconnectTimer: ReturnType<typeof setTimeout> | undefined;
    let resolveRace!: (outcome: 'closed' | 'timeout') => void;
    const race = new Promise<'closed' | 'timeout'>(resolve => { resolveRace = resolve; });
    const finish = (outcome: 'closed' | 'timeout') => {
      if (settled) return;
      settled = true;
      if (closeTimer) clearTimeout(closeTimer);
      if (disconnectTimer) clearTimeout(disconnectTimer);
      resolveRace(outcome);
    };
    const onDisconnected = () => {
      if (settled || disconnectTimer) return;
      disconnectTimer = setTimeout(() => finish('timeout'), this.postDisconnectGraceMs);
      disconnectTimer.unref();
    };
    closeTimer = setTimeout(() => finish('timeout'), this.closeGraceMs);
    closeTimer.unref();
    if (!browser.isConnected()) onDisconnected();
    else browser.once('disconnected', onDisconnected);

    const closeTask = browser.close().catch(() => {}).finally(() => finish('closed'));
    const outcome = await race;
    browser.off('disconnected', onDisconnected);

    if (outcome === 'closed') {
      if (handle) handle.exited = true;
      return;
    }
    // Edge on macOS can hang indefinitely after closing its CDP pipe in headless mode.
    // Force-kill ONLY the headless browser process group spawned by this session.
    await this.reapLaunched(handle);
    let drainTimer: ReturnType<typeof setTimeout> | undefined;
    await Promise.race([
      closeTask,
      new Promise<void>(resolve => {
        drainTimer = setTimeout(resolve, HEADLESS_POST_KILL_DRAIN_MS);
        drainTimer.unref();
      }),
    ]);
    if (drainTimer) clearTimeout(drainTimer);
  }

  private async connect(): Promise<TabManager> {
    if (this.stopping) throw new Error('Browser session is stopping.');
    const browser = await this.open();
    const handle = this.options.headless ? await this.captureLaunchedBrowser(browser) : undefined;
    if (this.stopping) {
      await this.teardownBrowser(browser, handle);
      throw new Error('Browser session is stopping.');
    }
    try {
      const context = this.options.headless ? await browser.newContext() : browser.contexts()[0];
      if (!context || context.isClosed() || !browser.isConnected() || this.stopping)
        throw new Error(this.stopping ? 'Browser session is stopping.' : 'No connected browser context.');
      context.setDefaultTimeout(this.options.actionTimeout);
      context.setDefaultNavigationTimeout(this.options.navigationTimeout);
      const createContext = async () => {
        const extra = await browser.newContext();
        extra.setDefaultTimeout(this.options.actionTimeout);
        extra.setDefaultNavigationTimeout(this.options.navigationTimeout);
        return extra;
      };
      const tabs = new TabManager(context, () => `t${this.nextId++}`,
        this.supportsIsolatedContexts ? createContext : undefined);
      this.browser = browser;
      this.launched = handle;
      this.tabs = tabs;
      browser.once('disconnected', () => {
        tabs.disconnect();
        if (this.browser === browser) {
          this.tabs = undefined;
          this.browser = undefined;
          if (!this.options.headless || !handle || handle.exited) {
            this.launched = undefined;
          }
        }
      });
      return tabs;
    } catch (error) {
      await this.teardownBrowser(browser, handle);
      throw error;
    }
  }

  forceKillSync() {
    if (!this.options.headless) return;
    const handle = this.launched;
    if (!handle || handle.exited) return;
    handle.exited = true;
    if (handle.pid) killProcessTree(handle.pid);
  }

  async close() {
    this.stopping = true;
    this.closePromise ??= (async () => {
      await this.connectingPromise?.catch(() => {});
      const tabs = this.tabs;
      const browser = this.browser;
      const launched = this.launched;
      this.tabs = undefined;
      this.browser = undefined;
      await tabs?.disconnect().catch(() => {});
      await this.teardownBrowser(browser, launched);
      if (this.launched === launched) this.launched = undefined;
    })();
    return this.closePromise;
  }
}
