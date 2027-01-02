// Test event order separately from the full Chrome process reboot cases.
// An unexpected browser write, tab access or focus API has no implementation.
import { after, test } from 'node:test';
import { copyFile, mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import assert from 'node:assert/strict';
import { setImmediate as tick } from 'node:timers/promises';
import { pathToFileURL } from 'node:url';
import { join } from 'node:path';
// The Windows runner checks the actual assembled fixture. The default Node
// suite can run the same worker with mock browser APIs on any platform.
const root = process.env.DAILY_TEST_ROOT;
const extension = root ? join(root, 'chrome-bridge', 'extension') : await mkdtemp(join(tmpdir(), 'cortana-worker-'));
if (!root) {
  after(() => rm(extension, { recursive: true, force: true }));
  for (const file of ['worker.js', 'protect.js', 'dom.js']) {
    const src = file === 'worker.js' ? '../../chrome/' : '../../dist/';
    await copyFile(new URL(src + file, import.meta.url), join(extension, file));
  }
}
const worker = pathToFileURL(join(extension, 'worker.js'));
let index = 0;
function signal() {
  const events = [];
  return { addListener: f => events.push(f), emit: (...args) => events.forEach(f => f(...args)) };
}
const normal = (id, focused = false) => ({ id, focused, type: 'normal', incognito: false });
async function setup(saved, initial) {
  let wins = initial,
    stored = saved;
  const calls = [],
    reads = [];
  const popup = 'chrome-extension://test/popup.html';
  const chrome = (globalThis.chrome = {
    action: { setBadgeText: () => {}, setBadgeBackgroundColor: () => {} },
    tabs: { onDetached: signal(), onRemoved: signal(), onUpdated: signal(), onReplaced: signal() },
    debugger: { onDetach: signal(), onEvent: signal() },
    storage: {
      local: {
        get: async key => {
          assert.equal(key, 'autoConnect');
          return { autoConnect: stored };
        },
        set: async v => {
          assert.deepEqual(v, { autoConnect: true });
          stored = true;
        },
        remove: async key => {
          assert.equal(key, 'autoConnect');
          stored = false;
        },
      },
    },
    windows: {
      onCreated: signal(),
      onRemoved: signal(),
      getAll: async opts => {
        reads.push(opts);
        return wins;
      },
      get: async (id, opts) => {
        reads.push(opts);
        return wins.find(w => w.id === id);
      },
    },
    runtime: {
      id: 'test',
      getURL: () => popup,
      onMessage: signal(),
      onStartup: signal(),
      onInstalled: signal(),
      connectNative: host => {
        const p = {
          host,
          onMessage: signal(),
          onDisconnect: signal(),
          disconnect() {
            this.closed = true;
          },
        };
        calls.push(p);
        return p;
      },
    },
  });
  await import(worker.href + '?lifecycle=' + ++index);
  const rpc = (op, id = 1) =>
    new Promise(resolve => chrome.runtime.onMessage.emit({ op, windowId: id }, { id: 'test', url: popup }, resolve));
  return {
    chrome,
    calls,
    reads,
    rpc,
    saved: () => stored,
    setWindows: v => {
      wins = v;
    },
  };
}
test('startup alone restores one focused normal window without tab enumeration or focus writes', async () => {
  const x = await setup(true, [{ ...normal(10, true), incognito: true }, normal(11), normal(12, true)]);
  x.chrome.runtime.onStartup.emit();
  x.chrome.runtime.onInstalled.emit();
  await tick();
  assert.equal(x.calls.length, 1);
  x.calls[0].onMessage.emit({ bridge: 'ready' });
  await tick();
  assert((await x.rpc('status', 12)).here);
  assert(!(await x.rpc('status', 11)).here);
  assert(x.reads.every(o => o.populate === false));
  x.chrome.windows.onRemoved.emit(12);
  assert(x.saved());
  assert(x.calls[0].closed);
  x.setWindows([normal(11), normal(13)]);
  x.chrome.windows.onCreated.emit(normal(13));
  await tick();
  assert.equal(x.calls.length, 1);
});
test('no new grant on install, startup, incognito or popup creation', async () => {
  const x = await setup(false, [normal(1)]);
  x.chrome.runtime.onInstalled.emit();
  x.chrome.runtime.onStartup.emit();
  x.chrome.windows.onCreated.emit(normal(1));
  await tick();
  assert.equal(x.calls.length, 0);
  const y = await setup(true, []);
  y.chrome.runtime.onStartup.emit();
  await tick();
  y.chrome.windows.onCreated.emit({ ...normal(1), incognito: true });
  y.chrome.windows.onCreated.emit({ ...normal(2), type: 'popup' });
  await tick();
  assert.equal(y.calls.length, 0);
  y.setWindows([normal(3)]);
  y.chrome.windows.onCreated.emit(normal(3));
  await tick();
  assert.equal(y.calls.length, 1);
});
test('a delayed burst of restored windows selects one normal window, excluding incognito', async () => {
  const x = await setup(true, []);
  x.chrome.runtime.onStartup.emit();
  await tick();
  const a = normal(2),
    b = normal(3, true);
  x.setWindows([a, b]);
  x.chrome.windows.onCreated.emit(a);
  x.chrome.windows.onCreated.emit(b);
  await tick();
  assert.equal(x.calls.length, 1);
  assert((await x.rpc('status', b.id)).here);
});
test('stop while restoring invalidates a pending lookup and a late ready message', async () => {
  const x = await setup(true, [normal(1)]);
  const wait = Promise.withResolvers();
  x.chrome.windows.getAll = () => wait.promise;
  x.chrome.runtime.onStartup.emit();
  await tick();
  await x.rpc('disable');
  wait.resolve([normal(1)]);
  await tick();
  assert.equal(x.calls.length, 0);
  assert(!x.saved());
  await x.rpc('enable');
  assert.equal(x.calls.length, 1);
  await x.rpc('disable');
  x.calls[0].onMessage.emit({ bridge: 'ready' });
  x.chrome.runtime.onStartup.emit();
  x.chrome.windows.onCreated.emit(normal(1));
  await tick();
  assert.equal(x.calls.length, 1);
  assert(!x.saved());
  assert(!(await x.rpc('status')).busy);
});
test('native host failure never starts an automatic retry loop; forgetting while idle persists', async () => {
  const x = await setup(true, [normal(1)]);
  x.chrome.runtime.onStartup.emit();
  await tick();
  x.calls[0].onDisconnect.emit();
  await tick();
  assert.equal(x.calls.length, 1);
  assert((await x.rpc('status')).autoConnect);
  await x.rpc('disable');
  assert(!x.saved());
  assert(!(await x.rpc('status')).autoConnect);
});
