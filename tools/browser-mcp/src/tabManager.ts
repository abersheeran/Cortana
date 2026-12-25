import { setImmediate } from 'node:timers/promises';
import type { BrowserContext, Page } from 'playwright-core';
import { AsyncMutex, TabEntry } from './tabState.js';

type Detach = { tabId: string, url: string, at: number };

export class DetachedError extends Error {
  constructor(readonly tabId: string, readonly url: string, readonly inFlight: boolean) {
    super(`Tab ${tabId} was closed/detached: ${url}. Chrome may have detached the debugger.`);
  }
}

export class TabManager {
  private readonly tabs = new Map<string, TabEntry>();
  private byPage = new WeakMap<Page, TabEntry>();
  private readonly detachedTabs = new Map<string, Detach>();
  private readonly createLock = new AsyncMutex();
  private isDisconnecting = false;

  private readonly contexts = new Map<string, BrowserContext>();

  constructor(private context: BrowserContext, private allocateId: () => string,
              private createContext?: () => Promise<BrowserContext>) {
    context.on('page', this.register);
    context.once('close', () => this.disconnect());
    for (const page of context.pages()) this.register(page);
  }

  async disconnect() {
    this.isDisconnecting = true;
    this.context.off('page', this.register);
    this.tabs.clear();
    this.byPage = new WeakMap();
    this.detachedTabs.clear();
    const contexts = [...this.contexts.values()];
    this.contexts.clear();
    await Promise.allSettled(contexts.map(ctx => ctx.close()));
  }

  // Closing and creating the last page of a context must be ordered.
  private async retire(id: string) {
    if ([...this.tabs.values()].some(tab => tab.contextId === id)) return;
    const ctx = this.contexts.get(id);
    if (!ctx) return;
    this.contexts.delete(id);
    await ctx.close();
  }

  private register = (page: Page, contextId?: string): TabEntry => {
    const known = this.byPage.get(page);
    if (known) return known;
    const entry = new TabEntry(this.allocateId(), page, this.byPage, contextId);
    this.byPage.set(page, entry);
    this.tabs.set(entry.tabId, entry);
    const closed = () => {
      const { tabId, lastUrl: url } = entry;
      this.tabs.delete(tabId);
      if (contextId && !entry.closingByUs && !this.isDisconnecting)
        void this.createLock.run(() => this.retire(contextId)).catch(() => {});
      if (entry.closingByUs || this.isDisconnecting) return;
      entry.detached = { url };
      this.detachedTabs.set(tabId, { tabId, url, at: Date.now() });
      if (this.detachedTabs.size > 100)
        this.detachedTabs.delete(this.detachedTabs.keys().next().value!);
    };
    if (page.isClosed()) closed();
    else page.once('close', closed);
    return entry;
  };

  async list(refresh = false): Promise<TabEntry[]> {
    const entries = [...this.tabs.values()];
    await Promise.all(entries.map(async entry => {
      await entry.openerReady;
      if (refresh && entry.queue.idle) await entry.refreshTitle();
    }));
    return entries.filter(entry => this.tabs.has(entry.tabId));
  }

  async create(background: boolean, id?: string) {
    if (id === 'default') id = undefined;
    return this.createLock.run(async () => {
      if (this.isDisconnecting) throw new Error('Browser disconnected.');
      let context = id ? this.contexts.get(id) : this.context;
      if (!context) {
        if (!id || !this.createContext) throw new Error('Isolated contexts unavailable.');
        context = await this.createContext();
        if (this.isDisconnecting) {
          await context.close();
          throw new Error('Browser disconnected.');
        }
        this.contexts.set(id, context);
        context.on('page', page => this.register(page, id));
        context.once('close', () => {
          if (this.contexts.get(id) === context) this.contexts.delete(id);
        });
      }
      try {
        const page = await context.newPage({ background });
        if (this.isDisconnecting) throw new Error('Browser disconnected.');
        return this.register(page, id);
      } catch (error) {
        if (id) await this.retire(id);
        throw error;
      }
    });
  }

  private lookup(tabId: string) {
    if (this.isDisconnecting) throw new Error('Browser disconnected.');
    const entry = this.tabs.get(tabId);
    if (entry) return entry;
    const detached = this.detachedTabs.get(tabId);
    if (detached) throw new DetachedError(tabId, detached.url, false);
    throw new Error(`Unknown tab: ${tabId}`);
  }

  async run<T>(tabId: string, task: (tab: TabEntry) => Promise<T>): Promise<T> {
    const entry = this.lookup(tabId);
    return entry.queue.run(async () => {
      this.lookup(tabId);
      let failed = false;
      try {
        return await task(entry);
      } catch (error) {
        failed = true;
        throw error;
      } finally {
        // Playwright can deliver page close slightly after CDP rejection or before context close / disconnected.
        if (failed || entry.detached || entry.page.isClosed()) await setImmediate();
        if (this.isDisconnecting) throw new Error('Browser disconnected.');
        if (entry.detached) throw new DetachedError(tabId, entry.detached.url, true);
      }
    });
  }

  async close(entry: TabEntry) {
    entry.closingByUs = true;
    try {
      // Explicit tab teardown closes the target without answering a pending
      // prompt on the owner's behalf. Only browser_handle_dialog may answer it.
      await entry.page.close({ runBeforeUnload: false });
      const id = entry.contextId;
      if (id) await this.createLock.run(() => this.retire(id));
    } catch (error) {
      entry.closingByUs = false;
      throw error;
    }
  }
}
