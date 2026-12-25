import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { EventEmitter } from 'node:events';
import { mkdir, mkdtemp, readFile, rm } from 'node:fs/promises';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { InMemoryTransport } from '@modelcontextprotocol/sdk/inMemory.js';
import { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { setImmediate, setTimeout as delay } from 'node:timers/promises';
import { BrowserSession } from '../dist/browser.js';
import { parseOptions, redact } from '../dist/cli.js';
import { openTabs, pageReport } from '../dist/format.js';
import { locator, reference, snapshot } from '../dist/snapshot.js';
import { TabManager } from '../dist/tabManager.js';
import { registerTools } from '../dist/tools.js';
import { cli, withClient } from './client.mjs';

test('CLI defaults, environment, overrides and isolated headless mode', () => {
  const defaults = parseOptions(['--extension'], {});
  assert.equal(defaults.browser, 'msedge');
  assert.equal(defaults.profile, 'Default');
  assert.equal(defaults.tabGroupTitle, 'Cortana');
  assert.equal(defaults.background, true);
  assert.equal(defaults.resumeSession, true);
  assert.equal(defaults.closeTabsOnDisconnect, false);
  assert.equal(defaults.actionTimeout, 15000);
  assert.equal(defaults.navigationTimeout, 30000);
  for (const value of ['1', 'true', 'YES', 'True'])
    assert.ok(parseOptions([], { PLAYWRIGHT_MCP_EXTENSION: value }).extension);
  const env = {
    PLAYWRIGHT_MCP_EXTENSION: 'yes', PLAYWRIGHT_MCP_BROWSER: 'chrome',
    PLAYWRIGHT_MCP_PROFILE: 'Profile 2', PLAYWRIGHT_MCP_EXECUTABLE_PATH: '/example',
  };
  const options = parseOptions([], env);
  assert.equal(options.browser, 'chrome');
  assert.equal(options.profile, 'Profile 2');
  assert.equal(options.executablePath, '/example');
  const overrides = parseOptions([
    '--browser', 'chromium', '--profile=Other', '--executable-path', '/test',
    '--tab-group-title', 'Group', '--tab-group-color', 'green',
    '--no-background', '--no-resume-session', '--close-tabs-on-disconnect',
    '--timeout-action', '55', '--timeout-navigation=88', '--output-dir', 'out',
  ], env);
  assert.deepEqual(overrides, {
    ...options, browser: 'chromium', profile: 'Other', executablePath: '/test',
    tabGroupTitle: 'Group', tabGroupColor: 'green', background: false, resumeSession: false,
    closeTabsOnDisconnect: true, actionTimeout: 55, navigationTimeout: 88, outputDir: 'out',
  });
  assert.equal(parseOptions(['--extension', '--headless'], env).extension, false);
  assert.throws(() => parseOptions(['--timeout-action=NaN'], {}));
  assert.throws(() => parseOptions(['--token='], {}));
  const help = spawnSync(process.execPath, [cli, '--help'], { encoding: 'utf8', env: {} });
  assert.equal(help.status, 0);
  assert.match(help.stdout, /--extension.*--headless/);
  assert.equal(help.stderr, '');
});

test('error sanitizer redacts repeated and URL-encoded values using a random marker', () => {
  const marker = randomUUID() + '+/=?';
  const error = new Error([marker, encodeURIComponent(marker), marker].join(' '));
  assert.ok(redact(error.message, marker) === '[redacted] [redacted] [redacted]');
  assert.equal(redact('ordinary error'), 'ordinary error');
});

class Page extends EventEmitter {
  constructor(url = 'about:blank', opener = null) {
    super();
    this.location = url;
    this.parent = opener;
  }
  url() { return this.location; }
  async title() { return 'Example'; }
  async opener() { await setImmediate(); return this.parent; }
  isClosed() { return Boolean(this.closed); }
  async close() { this.closed = true; this.emit('close'); }
}

class Context extends EventEmitter {
  constructor(...pages) { super(); this.existing = pages; }
  pages() { return this.existing; }
  isClosed() { return false; }
  setDefaultTimeout() {}
  setDefaultNavigationTimeout() {}
  async newPage() {
    const page = new Page();
    this.emit('page', page);
    return page;
  }
}

function manager(...pages) {
  let next = 0;
  return new TabManager(new Context(...pages), () => 't' + ++next);
}

test('Markdown sections, escaped title, opener, crash and modal state', async () => {
  const parent = new Page('https://mail.google.com/');
  const page = new Page('https://example.com/path', parent);
  const tabs = manager(parent, page);
  const entries = await tabs.list();
  const [first, second] = entries;
  first.lastTitle = 'Gmail';
  second.lastTitle = 'Example [A]\r\nDomain';
  const list = '### Open tabs\n- t1: [Gmail](https://mail.google.com/)\n' +
    '- t2: [Example \\[A\\] Domain](https://example.com/path) [opener: t1]';
  assert.equal(openTabs(entries), list);
  page.emit('console', { type: () => 'warning', text: () => 'example' });
  const snap = { rev: 3, yaml: '- button "Submit" [ref=e12] [cursor=pointer]' };
  const header = '### Page\n- Tab ID: t2\n- Page URL: https://example.com/path\n' +
    '- Page Title: Example [A] Domain\n- Console: 0 errors, 1 warnings\n\n';
  assert.equal(pageReport(second, entries, snap), header + '### Snapshot r3\n```yaml\n' + snap.yaml + '\n```\n\n' + list);
  const dialog = { type: () => 'confirm', message: () => 'Are you sure?' };
  page.emit('dialog', dialog);
  assert.equal(pageReport(second, entries, snap), header +
    '### Modal state\n- [JavaScript confirm]: Are you sure? (handle with browser_handle_dialog)\n\n' + list);
  page.emit('dialogclosed', dialog);
  page.emit('crash');
  assert.equal(openTabs(entries), list + ' [crashed]');
  assert.equal(openTabs([]), '### Open tabs\nNo open tabs.');
});

test('target/ref validation and targeted AI snapshots', async () => {
  assert.throws(() => reference({ target: 'e1', ref: 'e2' }), /target and ref must match/);
  assert.throws(() => locator({}, {}), /target or ref/);
  const page = new Page();
  page.getByRef = ref => ({
    async ariaSnapshot(options) {
      assert.equal(ref, 'e12');
      assert.equal(options.mode, 'ai');
      assert.equal(options.depth, 3);
      return '- button "Submit" [ref=e12]';
    },
  });
  const [tab] = await manager(page).list();
  const signal = new AbortController().signal;
  const snap = await snapshot(tab, signal, { target: 'e12', ref: 'e12', depth: 3 });
  assert.equal(snap.rev, 1);
  assert.match(snap.yaml, /\[ref=e12\]/);
  assert.equal((await snapshot(tab, signal, { ref: 'e12', depth: 3 })).rev, 2);
});

test('MCP tools/list exposes exactly 23 tools and requires tabId on each page tool', async () => {
  await withClient([], async ({ client, call }) => {
    const { tools } = await client.listTools();
    const byName = new Map(tools.map(tool => [tool.name, tool]));
    const readOnly = ['snapshot', 'take_screenshot', 'console_messages', 'network_requests',
      'network_request', 'wait_for', 'find'];
    const expected = ['tabs', 'navigate', 'navigate_back', 'click', 'type', 'fill_form', 'select_option',
      'hover', 'drag', 'press_key', 'handle_dialog', 'file_upload', 'drop', 'evaluate',
      'resize', 'emulate_media', ...readOnly].map(name => 'browser_' + name);
    assert.deepEqual([...byName.keys()].sort(), expected.sort());
    assert.ok(!byName.has('browser_close') && !byName.has('browser_run_code_unsafe'));
    const tabs = byName.get('browser_tabs').inputSchema;
    assert.deepEqual(tabs.properties.action.enum, ['list', 'new', 'close', 'focus']);
    assert.deepEqual(tabs.required, ['action']);
    for (const { name, inputSchema, annotations } of tools) {
      assert.equal(annotations?.openWorldHint, true, name);
      if (name === 'browser_tabs') continue;
      assert.ok(inputSchema.required.includes('tabId'), name);
      assert.equal(inputSchema.properties.tabId.type, 'string');
      assert.equal(annotations.readOnlyHint, readOnly.includes(name.slice(8)), name);
    }
    for (const action of ['select', 'close', 'focus'])
      assert.equal((await call('tabs', { action })).isError, true);
    assert.equal((await call('snapshot', {})).isError, true);
  });
});

test('mock extension connects lazily once, reconnects without reusing IDs and distinguishes global disconnect', async () => {
  const options = parseOptions(['--extension', '--profile', 'Profile 1', '--executable-path', '/mock',
    '--tab-group-color', 'blue', '--close-tabs-on-disconnect'], {});
  const browsers = [];
  const session = new BrowserSession(options, {
    async connectOverCDP(url, config) {
      assert.equal(url, 'extension://msedge/Profile%201?executablePath=%2Fmock');
      assert.deepEqual(config, {
        timeout: 30000, noDefaults: true,
        headers: {
          'x-playwright-extension-client-name': 'cortana-browser-mcp',
          'x-playwright-extension-tab-group-title': 'Cortana',
          'x-playwright-extension-resume-session': 'true',
          'x-playwright-extension-background': 'true',
          'x-playwright-extension-tab-group-color': 'blue',
          'x-playwright-extension-close-tabs-on-disconnect': 'true',
        },
      });
      const browser = new EventEmitter();
      const page = new Page();
      const context = new Context(page);
      browser.contexts = () => [context];
      browser.isConnected = () => true;
      browser.close = async () => {
        await page.close();
        context.emit('close');
        browser.emit('disconnected');
      };
      browsers.push(browser);
      return browser;
    },
  });
  assert.equal(browsers.length, 0);
  const [a, b] = await Promise.all([session.getTabs(), session.getTabs()]);
  assert.equal(a, b);
  assert.equal(browsers.length, 1);
  await assert.rejects(a.run('t1', () => browsers[0].close()), /Browser disconnected/);
  assert.deepEqual(await a.list(), []);
  const next = await session.getTabs();
  assert.equal((await next.list())[0].tabId, 't2');
  assert.equal(browsers.length, 2);
  await session.close();
  assert.deepEqual(await next.list(), []);
});

test('per-tab queues isolate waits, release on error, and distinguish owner and external closes', async () => {
  const tabs = manager(new Page(), new Page('https://example.com/'));
  const gate = Promise.withResolvers();
  const order = [];
  const first = tabs.run('t1', async () => { await gate.promise; order.push(1); throw new Error('test'); });
  const second = tabs.run('t1', async () => order.push(2));
  await tabs.run('t2', async () => order.push(3));
  assert.equal((await tabs.list(true)).length, 2);
  assert.deepEqual(order, [3]);
  gate.resolve();
  await assert.rejects(first, /test/);
  await second;
  assert.deepEqual(order, [3, 1, 2]);
  await assert.rejects(tabs.run('t2', tab => tab.page.close()), /Chrome may have detached the debugger/);
  await assert.rejects(tabs.run('t2', async () => {}), /closed\/detached: https:\/\/example.com\//);
  await tabs.run('t1', tab => tabs.close(tab));
  await assert.rejects(tabs.run('t1', async () => {}), /Unknown tab/);
  assert.equal((await tabs.create(true)).tabId, 't3');
});

test('bounded event histories, network status and modal interruption are tab-local', async () => {
  const page = new Page();
  const [tab, other] = await manager(page, new Page()).list();
  for (let i = 0; i < 210; i++) {
    page.emit('console', { type: () => 'log', text: () => String(i) });
    page.emit('pageerror', new Error(String(i)));
    page.emit('download', { url: () => 'about:blank', suggestedFilename: () => String(i) });
    const request = {
      method: () => 'GET', url: () => 'about:blank', resourceType: () => 'document', headers: () => ({}),
    };
    page.emit('request', request);
    page.emit('response', { request: () => request, status: () => 200, statusText: () => 'OK', headers: () => ({}) });
  }
  assert.equal(tab.consoleMessages.length, 200);
  assert.equal(tab.pageErrors.length, 50);
  assert.equal(tab.downloads.length, 50);
  assert.equal(tab.requests.length, 200);
  assert.equal(tab.requests[0].reqId, 'r11');
  assert.equal(tab.requests.at(-1).status, 200);
  assert.equal(other.requests.length, 0);
  const dialog = { type: () => 'prompt', message: () => 'Name' };
  const pending = tab.untilDialog(async signal => {
    await setImmediate();
    page.emit('dialog', dialog);
    await delay(5000, undefined, { signal });
  });
  assert.equal(await pending, undefined);
  assert.equal(tab.dialog, dialog);
  assert.equal(other.dialog, undefined);
  assert.equal(page.listenerCount('dialog'), 1);
});

test('in-memory MCP handles dialogs, external detach and output files without affecting siblings', async t => {
  const parent = new Page('https://example.test/');
  const child = new Page('https://example.test/child', parent);
  const tabs = manager(parent, child);
  const stage = fileURLToPath(new URL('../.stage/', import.meta.url));
  await mkdir(stage, { recursive: true });
  const dir = await mkdtemp(join(stage, 'protocol-'));
  t.after(() => rm(dir, { recursive: true, force: true }));

  const dialog = {
    message: () => 'Proceed?', type: () => 'confirm',
    accept: async () => parent.emit('dialogclosed', dialog),
    dismiss: () => assert.fail('Unexpected dismissal'),
  };
  parent.getByRef = () => ({
    click: async () => {
      parent.emit('dialog', dialog);
      await new Promise(resolve => parent.once('dialogclosed', resolve));
    },
  });
  const yaml = '- button "OK" [ref=e1]';
  parent.ariaSnapshot = child.ariaSnapshot = async () => yaml;
  child.screenshot = async () => Buffer.from('image');
  const server = new McpServer({ name: 'offline', version: '1' });
  registerTools(server, { getTabs: async () => tabs }, dir, redact);
  const client = new Client({ name: 'offline', version: '1' });
  const [left, right] = InMemoryTransport.createLinkedPair();
  t.after(async () => { await client.close(); await server.close(); });
  await server.connect(right);
  await client.connect(left);
  const call = (name, args) => client.callTool(
    { name: 'browser_' + name, arguments: args }, undefined, { timeout: 1500 },
  );
  const text = result => result.content[0].text;
  const modal = await call('click', { tabId: 't1', target: 'e1' });
  assert.match(text(modal), /### Modal state\n- \[JavaScript confirm\]: Proceed\?/);
  assert.doesNotMatch(text(modal), /### Snapshot/);
  for (const [name, args] of [['tabs', { action: 'focus' }], ['press_key', { key: 'Enter' }]]) {
    const result = await call(name, { tabId: 't1', ...args });
    assert.equal(result.isError, true);
    assert.match(text(result), /### Modal state/);
    assert.equal(parent.isClosed(), false);
  }
  const snap = await call('snapshot', { tabId: 't2', filename: 'page.yaml' });
  assert.match(text(snap), /### Snapshot r1/);
  assert.match(text(snap), /\[opener: t1\]/);
  assert.equal(await readFile(join(dir, 'page.yaml'), 'utf8'), yaml);
  for (const filename of ['page.yaml', '../escape']) {
    assert.equal((await call('snapshot', { tabId: 't2', filename })).isError, true);
  }
  const shot = await call('take_screenshot', { tabId: 't2' });
  assert.equal(shot.content[1].type, 'image');
  assert.equal(shot.content[1].mimeType, 'image/png');
  assert.equal(Buffer.from(shot.content[1].data, 'base64').toString(), 'image');
  const accepted = await call('handle_dialog', { tabId: 't1', accept: true });
  assert.match(text(accepted), /### Snapshot r1/);
  assert.doesNotMatch(text(accepted), /### Modal state/);
  const pending = call('wait_for', { tabId: 't2', time: 5 });
  await setImmediate();
  const list = await call('tabs', { action: 'list' });
  assert.match(text(list), /- t2:/);
  await child.close();
  const detached = await pending;
  assert.equal(detached.isError, true);
  assert.equal(text(detached), '### Events\n- Tab t2 was closed: https://example.test/child\n- Chrome may have detached the debugger.');
  assert.match(text(await call('snapshot', { tabId: 't2' })), /Tab t2 was closed\/detached: .*Chrome may have detached the debugger\./);
  assert.match(text(await call('snapshot', { tabId: 't1' })), /### Snapshot r2/);
  parent.emit('dialog', dialog);
  const closed = await call('tabs', { action: 'close', tabId: 't1' });
  assert.equal(text(closed), '### Open tabs\nNo open tabs.');
  assert.match(text(await call('snapshot', { tabId: 't1' })), /Unknown tab/);
});

test('creation lock covers registration only and idle listing has a title deadline', async () => {
  const tabs = manager();
  const first = await tabs.create(true);
  const gate = Promise.withResolvers();
  const busy = tabs.run(first.tabId, async () => gate.promise);
  const second = await tabs.create(true);
  assert.equal(second.tabId, 't2');
  let readBusy = false;
  first.page.title = async () => { readBusy = true; };
  second.page.title = () => gate.promise;
  const timer = setTimeout(() => gate.resolve('timeout'), 500);
  try {
    const entries = await tabs.list(true);
    assert.equal(entries.length, 2);
    assert.equal(readBusy, false);
    assert.equal(second.lastTitle, '');
  } finally {
    clearTimeout(timer);
    gate.resolve('done');
    await busy;
  }
});

test('isolated contexts share only within a lane and are retired on last close', async () => {
  const created = [];
  let id = 0;
  const tabs = new TabManager(new Context(), () => 't' + ++id, async () => {
    const context = new Context();
    context.close = async () => { context.closed = true; context.emit('close'); };
    created.push(context);
    return context;
  });
  const [a, b, c] = await Promise.all(['a', 'b', 'a'].map(id => tabs.create(true, id)));
  assert.equal(created.length, 2);
  assert.deepEqual([a.contextId, b.contextId, c.contextId], ['a', 'b', 'a']);
  await tabs.close(a);
  assert.ok(!created[0].closed);
  await tabs.close(c);
  assert.ok(created[0].closed && !created[1].closed);
  await tabs.disconnect();
  assert.ok(created[1].closed);
  await assert.rejects(manager().create(true, 'a'), /unavailable/);
});

test('Edge requires isolated headless launch and the extension wrapper is always forbidden', async () => {
  assert.throws(() => parseOptions(['--extension', '--isolated-profile'], {}));
  const chromium = { launch: async options => { assert.equal(options.headless, true); throw Error('mock launch'); } };
  for (const [path, flags, expected] of [
    ['Microsoft Edge', [], /isolated Chromium/],
    ['Microsoft Edge', ['--isolated-profile'], /mock launch/],
    ['edge-browser-window', ['--isolated-profile'], /isolated Chromium/],
  ]) {
    const session = new BrowserSession(parseOptions(['--headless', '--executable-path', path, ...flags], {}), chromium);
    await assert.rejects(session.getTabs(), expected);
  }
  for (const flag of ['--extension', '--headless']) {
    const browser = new BrowserSession(parseOptions([flag], {}), {});
    let schema;
    registerTools({ registerTool(name, spec) { if (name === 'browser_tabs') schema = spec.inputSchema; } }, browser, '', redact);
    assert.equal(Boolean(schema.isolatedContext), flag === '--headless');
  }
});

test('coordinate gestures use only the specified page and always release the button', async () => {
  const page = new Page();
  page.ariaSnapshot = async () => '';
  const calls = [];
  page.mouse = Object.fromEntries(['click', 'move', 'down', 'up'].map(name =>
    [name, async (...args) => { calls.push([name, ...args]); if (args[0] === 99) throw Error('lost'); }]));
  const tabs = manager(new Page(), page);
  const handlers = {};
  registerTools({ registerTool(name, _, handler) { handlers[name] = handler; } }, { getTabs: async () => tabs }, '', redact);
  await handlers.browser_hover({ tabId: 't2', x: 0, y: 1 });
  await handlers.browser_click({ tabId: 't2', x: 5, y: 3 });
  const result = await handlers.browser_drag({ tabId: 't2', startX: 3, startY: 4, endX: 99, endY: 5 });
  assert.ok(result.isError);
  assert.deepEqual(calls, [['move', 0, 1, { steps: 5 }], ['click', 5, 3, { button: undefined, clickCount: 1 }],
    ['move', 3, 4], ['down'], ['move', 99, 5, { steps: 12 }], ['up']]);
});

function mockHeadlessBrowser({ hangClose = false } = {}) {
  const browser = new EventEmitter();
  const proc = Object.assign(new EventEmitter(), { pid: 999999, exitCode: null, signalCode: null });
  let connected = true;
  let kills = 0;
  let closeResolve;
  browser.newContext = async () => new Context();
  browser.isConnected = () => connected;
  browser._connection = {
    toImpl: () => ({
      options: {
        browserProcess: {
          process: proc,
          kill: async () => {
            kills++;
            proc.exitCode = 0;
            proc.emit('exit', 0, 'SIGKILL');
            closeResolve?.();
          },
        },
      },
    }),
  };
  browser.close = async () => {
    connected = false;
    browser.emit('disconnected');
    if (hangClose) {
      await new Promise(resolve => { closeResolve = resolve; });
      return;
    }
    proc.exitCode = 0;
    proc.emit('exit', 0, null);
  };
  return { browser, getKills: () => kills };
}

test('headless close escalates to browserProcess.kill when browser.close hangs after CDP disconnect', async () => {
  const mock = mockHeadlessBrowser({ hangClose: true });
  const session = new BrowserSession(
    parseOptions(['--headless'], {}),
    { launch: async () => mock.browser },
    undefined,
    { closeGraceMs: 250, postDisconnectGraceMs: 25 },
  );
  await session.getTabs();
  const started = performance.now();
  await Promise.all([session.close(), session.close()]);
  assert.equal(mock.getKills(), 1);
  assert.ok(performance.now() - started < 1000);
});

test('headless close reaps browser launched while shutdown races with connect', async () => {
  const gate = Promise.withResolvers();
  const mock = mockHeadlessBrowser({ hangClose: true });
  const session = new BrowserSession(
    parseOptions(['--headless'], {}),
    { launch: async () => { await gate.promise; return mock.browser; } },
    undefined,
    { closeGraceMs: 250, postDisconnectGraceMs: 25 },
  );
  const connecting = session.getTabs();
  const closing = session.close();
  gate.resolve();
  await assert.rejects(connecting, /stopping/);
  await closing;
  assert.equal(mock.getKills(), 1);
});

test('extension mode never inspects browser process handles or kills external browsers', async () => {
  let kills = 0;
  let cdpInspected = false;
  const browser = new EventEmitter();
  const context = new Context(new Page());
  browser.contexts = () => [context];
  browser.isConnected = () => true;
  browser.newBrowserCDPSession = async () => { cdpInspected = true; throw new Error('must not inspect'); };
  browser._connection = {
    toImpl: () => ({
      options: {
        browserProcess: {
          process: { pid: process.pid + 100000, exitCode: null, signalCode: null, once() {} },
          kill: async () => { kills++; },
        },
      },
    }),
  };
  browser.close = async () => { browser.emit('disconnected'); };
  const session = new BrowserSession(
    parseOptions(['--extension'], {}),
    { connectOverCDP: async () => browser },
    undefined,
    { closeGraceMs: 20, postDisconnectGraceMs: 10 },
  );
  await session.getTabs();
  session.forceKillSync();
  await session.close();
  assert.equal(cdpInspected, false);
  assert.equal(kills, 0);
});
