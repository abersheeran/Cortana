import type { Browser, BrowserType } from 'playwright-core';
import type { Options } from './cli.js';
import { TabManager } from './tabManager.js';

export class BrowserSession {
  private browser?: Browser;
  private tabs?: TabManager;
  private connectingPromise?: Promise<TabManager>;
  private nextId = 1;
  private stopping = false;
  readonly supportsIsolatedContexts: boolean;
  readonly #token?: string;

  constructor(private options: Options, private chromium: BrowserType, token?: string) {
    this.supportsIsolatedContexts = !options.extension;
    this.#token = token;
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

  private async connect(): Promise<TabManager> {
    const browser = await this.open();
    try {
      const context = this.options.headless ? await browser.newContext() : browser.contexts()[0];
      if (!context || context.isClosed() || !browser.isConnected())
        throw new Error('No connected browser context.');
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
      this.tabs = tabs;
      browser.once('disconnected', () => {
        tabs.disconnect();
        if (this.browser === browser) {
          this.tabs = undefined;
          this.browser = undefined;
        }
      });
      return tabs;
    } catch (error) {
      await browser.close();
      throw error;
    }
  }

  async close() {
    this.stopping = true;
    await this.connectingPromise?.catch(() => {});
    await this.tabs?.disconnect();
    await this.browser?.close();
  }
}
