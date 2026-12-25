import { setTimeout as delay } from 'node:timers/promises';
import type { Dialog, FileChooser, Page, Request } from 'playwright-core';

export class AsyncMutex {
  private tail = Promise.resolve();
  private pending = 0;

  get idle() { return this.pending === 0; }

  run<T>(task: () => Promise<T>): Promise<T> {
    this.pending++;
    const result = this.tail.then(task).finally(() => { this.pending--; });
    this.tail = result.then(() => {}, () => {});
    return result;
  }
}

type ModalState = { type: 'dialog', dialog: Dialog } | { type: 'fileChooser', chooser: FileChooser };
type RequestRecord = {
  reqId: string;
  method: string;
  url: string;
  resourceType: string;
  headers: Record<string, string>;
  status?: number;
  statusText?: string;
  responseHeaders?: Record<string, string>;
  failureText?: string;
};

function append<T>(items: T[], limit: number, item: T) {
  if (items.length === limit) items.shift();
  items.push(item);
}

function safeHeaders(headers: Record<string, string>) {
  return Object.fromEntries(Object.entries(headers).filter(
    ([name]) => !/authorization|cookie|token|api-key/i.test(name),
  ));
}

export class TabEntry {
  readonly queue = new AsyncMutex();
  readonly consoleMessages: { type: string, text: string }[] = [];
  readonly pageErrors: string[] = [];
  readonly requests: RequestRecord[] = [];
  readonly downloads: { url: string, filename: string }[] = [];
  modalStates: ModalState[] = [];
  snapshotRev = 0;
  lastUrl: string;
  lastTitle = '';
  crashed = false;
  closingByUs = false;
  detached?: { url: string };
  openerTabId?: string;
  readonly openerReady: Promise<void>;
  private readingTitle?: Promise<void>;

  constructor(readonly tabId: string, readonly page: Page, byPage: WeakMap<Page, TabEntry>, readonly contextId?: string) {
    this.lastUrl = page.url();
    this.openerReady = page.opener().then(opener => {
      if (opener) this.openerTabId = byPage.get(opener)?.tabId;
    }).catch(() => { /* Opener may have disappeared. */ });

    page.on('console', msg => append(this.consoleMessages, 200, { type: msg.type(), text: msg.text() }));
    page.on('pageerror', error => append(this.pageErrors, 50, error.message));
    page.on('download', download => append(this.downloads, 50, {
      url: download.url(), filename: download.suggestedFilename(),
    }));
    page.on('dialog', dialog => this.modalStates.push({ type: 'dialog', dialog }));
    page.on('dialogclosed', dialog => {
      this.modalStates = this.modalStates.filter(m => m.type !== 'dialog' || m.dialog !== dialog);
    });
    page.on('filechooser', chooser => {
      this.modalStates = this.modalStates.filter(m => m.type !== 'fileChooser');
      this.modalStates.push({ type: 'fileChooser', chooser });
    });
    page.on('framenavigated', frame => {
      if (frame !== page.mainFrame()) return;
      this.lastUrl = frame.url();
      this.lastTitle = '';
      this.readingTitle = undefined;
      this.modalStates = this.modalStates.filter(m => m.type === 'dialog');
    });
    page.on('crash', () => { this.crashed = true; });

    let nextRequest = 1;
    const records = new WeakMap<Request, RequestRecord>();
    page.on('request', request => {
      const record = {
        reqId: `r${nextRequest++}`, method: request.method(), url: request.url(),
        resourceType: request.resourceType(), headers: safeHeaders(request.headers()),
      };
      records.set(request, record);
      append(this.requests, 200, record);
    });
    page.on('response', response => {
      const record = records.get(response.request());
      if (!record) return;
      record.status = response.status();
      record.statusText = response.statusText();
      record.responseHeaders = safeHeaders(response.headers());
    });
    page.on('requestfailed', request => {
      const record = records.get(request);
      if (record) record.failureText = request.failure()?.errorText;
    });
  }

  get dialog() {
    return this.modalStates.find(m => m.type === 'dialog')?.dialog;
  }

  async refreshTitle() {
    if (this.dialog || this.crashed || this.page.isClosed()) return;
    if (!this.readingTitle) {
      const read = this.page.title().then(title => {
        if (this.readingTitle === read) this.lastTitle = title;
      }).catch(() => {}).finally(() => {
        if (this.readingTitle === read) this.readingTitle = undefined;
      });
      this.readingTitle = read;
    }
    await Promise.race([this.readingTitle, delay(75, undefined, { ref: false })]);
  }

  // A click, wait or evaluation may be waiting for a dialog or tab close.
  // Return the modal report now so the next queued call can answer it.
  async untilDialog<T>(task: (signal: AbortSignal) => Promise<T>): Promise<T | undefined> {
    const controller = new AbortController();
    const interrupted = Promise.withResolvers<undefined>();
    const interrupt = () => {
      interrupted.resolve(undefined);
      controller.abort();
    };
    this.page.once('dialog', interrupt);
    this.page.once('close', interrupt);
    try {
      return await Promise.race([task(controller.signal), interrupted.promise]);
    } finally {
      this.page.off('dialog', interrupt);
      this.page.off('close', interrupt);
    }
  }
}
