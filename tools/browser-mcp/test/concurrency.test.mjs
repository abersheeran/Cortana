import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { existsSync, readdirSync } from 'node:fs';
import { mkdir, mkdtemp, readFile, rm } from 'node:fs/promises';
import { createServer } from 'node:http';
import { homedir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { cli, withClient } from './client.mjs';

function cachedChromium() {
  const cache = process.env.PLAYWRIGHT_BROWSERS_PATH || (process.platform === 'darwin'
    ? join(homedir(), 'Library/Caches/ms-playwright')
    : process.platform === 'win32'
      ? join(process.env.LOCALAPPDATA, 'ms-playwright')
      : join(process.env.XDG_CACHE_HOME ?? join(homedir(), '.cache'), 'ms-playwright'));
  const builds = readdirSync(cache).filter(name => /^chromium(_headless_shell)?-\d+$/.test(name))
    .sort((a, b) => Number(b.includes('headless_shell')) - Number(a.includes('headless_shell'))
      || b.localeCompare(a, 'en', { numeric: true }));
  for (const build of builds) {
    for (const path of [
      'chrome-headless-shell-mac-arm64/chrome-headless-shell',
      'chrome-headless-shell-mac-x64/chrome-headless-shell',
      'chrome-headless-shell-linux64/chrome-headless-shell',
      'chrome-headless-shell-win64/chrome-headless-shell.exe',
      'chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing',
      'chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing',
      'chrome-linux64/chrome', 'chrome-linux/chrome', 'chrome-win64/chrome.exe',
    ]) {
      const candidate = join(cache, build, path);
      if (existsSync(candidate)) return candidate;
    }
  }
  throw new Error('No cached Chromium executable found.');
}

function fixture(path) {
  return `<!doctype html>
    <title>Fixture ${path}</title><link rel="icon" href="data:,">
    <main>
      <h1>Page ${path}</h1>
      <button onclick="window.child = window.open('/popup', '_blank')">Open child</button>
      <button onclick="window.child.close()">Close child</button>
      <button onclick="this.textContent = 'Clicked'">Run</button>
      <label>Message <input></label>
      <button onclick="this.textContent = confirm('Continue?') ? 'Accepted' : 'Rejected'">Confirm</button>
      <button onclick="this.textContent = prompt('Name?')">Prompt</button>
    </main>`;
}

function ref(text, role, name) {
  const row = text.split('\n').find(line => line.includes(`- ${role} "${name}"`));
  const id = row?.match(/\[ref=([^\]]+)\]/)?.[1];
  assert.ok(id, `Missing ${role} ${name} reference in ${text}`);
  return id;
}

function errorText(result) {
  assert.equal(result.isError, true);
  return result.content.find(c => c.type === 'text').text;
}

test('isolated Chromium over MCP stdio: parallel tabs, FIFO, opener, modals, refs and detach', { timeout: 45000 }, async t => {
  const binary = cachedChromium();
  t.diagnostic('Chromium: ' + binary);
  const stage = fileURLToPath(new URL('../.stage/', import.meta.url));
  await mkdir(stage, { recursive: true });
  const dir = await mkdtemp(join(stage, 'chromium-'));
  const slow = Promise.withResolvers();
  const requested = Promise.withResolvers();
  const http = createServer(async (request, response) => {
    if (request.url === '/slow') {
      requested.resolve();
      await slow.promise;
    }
    response.writeHead(200, { 'Content-Type': 'text/html', 'Cache-Control': 'no-store' });
    response.end(fixture(request.url));
  });
  try {
    await new Promise((resolve, reject) => {
      http.once('error', reject);
      http.listen(0, '127.0.0.1', resolve);
    });
    const base = `http://127.0.0.1:${http.address().port}`;
    await withClient(['--executable-path', binary, '--output-dir', dir, '--timeout-action', '5000'],
      async ({ call, ok }) => {
        const list = () => ok('tabs', { action: 'list' });
        const empty = '### Open tabs\nNo open tabs.';
        assert.deepEqual(await Promise.all([list(), list()]), [empty, empty]);
        const first = await ok('tabs', { action: 'new', url: base + '/first' });
        assert.match(first, /### Page\n- Tab ID: t1\n/);
        const click = (tabId, text, name) => ok('click', { tabId, target: ref(text, 'button', name) });
        const snapshot = tabId => ok('snapshot', { tabId });
        await click('t1', first, 'Open child');
        let tabs = await list();
        for (let i = 0; i < 40 && !tabs.includes('- t2:'); i++) {
          await delay(25);
          tabs = await list();
        }
        assert.match(tabs, /- t2: .*\) \[opener: t1\]/);

        const start = performance.now();
        const elapsed = () => Math.round(performance.now() - start);
        const [waitMs, otherMs] = await Promise.all([
          ok('wait_for', { tabId: 't1', time: 1.5 }).then(elapsed),
          (async () => {
            assert.match(await list(), /- t1:/);
            await ok('navigate', { tabId: 't2', url: base + '/second' });
            const before = await snapshot('t2');
            const clicked = await click('t2', before, 'Run');
            assert.match(clicked, /button "Clicked"/);
            const typed = await ok('type', { tabId: 't2', ref: ref(clicked, 'textbox', 'Message'), text: 'parallel' });
            assert.match(typed, /textbox "Message".*parallel/);
            return elapsed();
          })(),
        ]);
        t.diagnostic(`parallel t2=${otherMs}ms t1=${waitMs}ms`);
        assert.ok(waitMs >= 1450 && otherMs < 1250 && otherMs + 250 < waitMs);

        const order = [];
        const serialStart = performance.now();
        const record = n => value => { order.push(n); return value; };
        const [, , after] = await Promise.all([
          ok('wait_for', { tabId: 't1', time: 0.35 }).then(record(1)),
          ok('type', { tabId: 't1', target: ref(first, 'textbox', 'Message'), text: 'FIFO' }).then(record(2)),
          snapshot('t1').then(record(3)),
        ]);
        assert.ok(performance.now() - serialStart >= 330);
        assert.deepEqual(order, [1, 2, 3]);
        assert.match(after, /textbox "Message".*FIFO/);

        const id = ref(after, 'button', 'Confirm');
        const targeted = await ok('snapshot', { tabId: 't1', target: id, depth: 3, filename: 'partial.yaml' });
        const yaml = targeted.match(/### Snapshot r\d+\n```yaml\n([\s\S]*?)\n```/)[1];
        assert.match(yaml, /^- button "Confirm"(?: \[[^\]]+\])* \[ref=[^\]]+\]/);
        assert.ok(yaml.includes('[ref=' + id + ']') && !yaml.includes('Open child'));
        assert.equal(await readFile(join(dir, 'partial.yaml'), 'utf8'), yaml);
        const mismatch = await call('click', { tabId: 't1', target: id, ref: 'other' });
        assert.match(errorText(mismatch), /target and ref must match/);
        const screenshot = await call('take_screenshot', { tabId: 't2' });
        const image = screenshot.content.find(c => c.type === 'image');
        assert.equal(image.mimeType, 'image/png');
        assert.equal(Buffer.from(image.data, 'base64').subarray(1, 4).toString(), 'PNG');
        assert.ok(screenshot.content.some(c => c.type === 'text'));
        assert.match(await ok('network_requests', { tabId: 't1' }), /r1 GET .*\/first/);
        assert.match(await ok('network_request', { tabId: 't1', requestId: 'r1' }), /"status": 200/);

        // Open an independent tab (separate browsing context group from t1's same-origin window.open child t2)
        // to verify a synchronous JS dialog on t1 does not block independent parallel tabs.
        const independent = await ok('tabs', { action: 'new', url: base + '/independent' });
        assert.match(independent, /### Page\n- Tab ID: t3\n/);
        const modalStart = performance.now();
        const dialog = await ok('click', { tabId: 't1', ref: id });
        assert.match(dialog, /### Modal state\n- \[JavaScript confirm\]: Continue\?/);
        assert.doesNotMatch(dialog, /### Snapshot/);
        const [blocked, child, other] = await Promise.all([
          call('press_key', { tabId: 't1', key: 'Enter' }),
          ok('network_requests', { tabId: 't2' }),
          snapshot('t3'),
        ]);
        assert.match(errorText(blocked), /### Modal state/);
        assert.match(child, /GET .*\/second/);
        assert.match(other, /Page \/independent/);
        assert.ok(performance.now() - modalStart < 1500);
        const accepted = await ok('handle_dialog', { tabId: 't1', accept: true });
        assert.match(accepted, /button "Accepted"/);
        assert.doesNotMatch(accepted, /### Modal state/);
        assert.match(await click('t1', accepted, 'Prompt'), /JavaScript prompt/);
        const named = await ok('handle_dialog', { tabId: 't1', accept: true, promptText: 'Test name' });
        assert.match(named, /button "Test name"/);

        // Closing a tab that currently has an open JS dialog must still succeed cleanly.
        const dialogOnIndependent = await ok('click', { tabId: 't3', ref: ref(other, 'button', 'Confirm') });
        assert.match(dialogOnIndependent, /### Modal state\n- \[JavaScript confirm\]: Continue\?/);
        const afterCloseDialogTab = await ok('tabs', { action: 'close', tabId: 't3' });
        assert.doesNotMatch(afterCloseDialogTab, /- t3:/);

        const waiting = call('wait_for', { tabId: 't2', text: 'never-present' });
        await delay(60);
        await click('t1', named, 'Close child');
        const detached = errorText(await waiting);
        assert.ok(detached.includes(`### Events\n- Tab t2 was closed: ${base}/second\n- Chrome may have detached the debugger.`));
        const missing = errorText(await call('snapshot', { tabId: 't2' }));
        assert.ok(missing.includes(`Tab t2 was closed/detached: ${base}/second. Chrome may have detached the debugger.`));
        assert.match(await snapshot('t1'), /Test name/);
        assert.doesNotMatch(await list(), /- t2:/);

        // Failed navigation on browser_tabs(action="new") must still report Tab ID and Open tabs for ownership tracking.
        const failedNav = await call('tabs', { action: 'new', url: 'http://127.0.0.1:1/unreachable' });
        const failedText = errorText(failedNav);
        assert.match(failedText, /### Page\n- Tab ID: t4\n/);
        assert.match(failedText, /### Open tabs\n[\s\S]*- t4:/);
        await ok('tabs', { action: 'close', tabId: 't4' });

        // Hold the first navigation at the HTTP server. A second new must still finish.
        const pending = call('tabs', { action: 'new', url: base + '/slow' });
        try {
          await Promise.race([requested.promise, delay(2500, null, { ref: false }).then(() => assert.fail('Navigation did not start'))]);
          const quick = await Promise.race([
            ok('tabs', { action: 'new', url: base + '/quick' }),
            delay(2500, null, { ref: false }).then(() => assert.fail('createLock held during navigation')),
          ]);
          assert.match(quick, /Tab ID: t6/);
        } finally {
          slow.resolve();
        }
        assert.match((await pending).content[0].text, /Tab ID: t5/);
        for (const tabId of ['t1', 't5', 't6']) await ok('tabs', { action: 'close', tabId });
        assert.match(errorText(await call('snapshot', { tabId: 't1' })), /Unknown tab/);
        assert.equal(await list(), empty);
        assert.equal(await list(), empty);
      }, { TMPDIR: dir });
  } finally {
    slow.resolve();
    if (http.listening) {
      http.closeAllConnections();
      await new Promise(resolve => http.close(resolve));
    }
    await rm(dir, { recursive: true, force: true });
  }
});

test('same-origin isolated contexts separate cookies, storage and pointer gestures', async () => {
  const http = createServer((_, response) => {
    response.setHeader('Content-Type', 'text/html');
    response.end(`<script>
      window.events = [];
      for (const kind of ['click','mousemove','mousedown','mouseup'])
        addEventListener(kind, event => events.push([kind, event.clientX, event.buttons]));
    </script>`);
  });
  try {
    await new Promise((resolve, reject) => http.once('error', reject).listen(0, '127.0.0.1', resolve));
    const url = 'http://127.0.0.1:' + http.address().port;
    await withClient(['--executable-path', cachedChromium()], async ({ ok }) => {
      const lanes = await Promise.all(['red', 'blue'].map(async (isolatedContext, i) => {
        const page = await ok('tabs', { action: 'new', url, isolatedContext });
        const tabId = page.match(/Tab ID: (t\d+)/)[1];
        const x = 30 + 100 * i;
        await ok('hover', { tabId, x, y: 10, steps: 8 });
        await ok('click', { tabId, x, y: 10 });
        await ok('drag', { tabId, startX: x, startY: 10, endX: x + 50, endY: 80, steps: 20 });
        await ok('evaluate', { tabId, function: `() => { localStorage.lane = "${isolatedContext}"; document.cookie = "lane=${isolatedContext}"; }` });
        return { tabId, x, isolatedContext };
      }));
      for (const { tabId, x, isolatedContext } of lanes) {
        const result = await ok('evaluate', { tabId, function: `() => localStorage.lane === "${isolatedContext}" &&
          document.cookie === "lane=${isolatedContext}" && events.some(([k,x]) => k === "click" && x === ${x}) &&
          events.some(([k,x,b]) => k === "mousemove" && b === 1 && x > ${x})` });
        assert.match(result, /\ntrue\n/);
        await ok('tabs', { action: 'close', tabId });
      }
    });
  } finally { http.close(); }
});

function processesMatching(needle) {
  if (process.platform === 'win32') return [];
  const out = execFileSync('ps', ['-axo', 'pid=,command='], { encoding: 'utf8' });
  return out.split('\n').map(line => line.trim()).filter(line => line.includes(needle));
}

test('headless stdio teardown survives repeated SIGTERM and leaves no orphan browser process', { timeout: 25000 }, async () => {
  const stage = fileURLToPath(new URL('../.stage/', import.meta.url));
  await mkdir(stage, { recursive: true });
  const dir = await mkdtemp(join(stage, 'teardown-'));
  const home = join(dir, 'home');
  const tmp = join(dir, 'tmp');
  await Promise.all([mkdir(home, { recursive: true }), mkdir(tmp, { recursive: true })]);
  const child = spawn(process.execPath, [cli, '--headless', '--executable-path', cachedChromium()], {
    stdio: ['pipe', 'pipe', 'pipe'],
    env: { ...process.env, HOME: home, TMPDIR: tmp, TMP: tmp, TEMP: tmp },
  });
  let buf = '';
  const replies = new Map();
  child.stdout.setEncoding('utf8').on('data', chunk => {
    buf += chunk;
    for (;;) {
      const idx = buf.indexOf('\n');
      if (idx < 0) break;
      const line = buf.slice(0, idx).trim();
      buf = buf.slice(idx + 1);
      if (!line) continue;
      const msg = JSON.parse(line);
      if (msg.id != null && replies.has(msg.id)) {
        replies.get(msg.id)(msg);
        replies.delete(msg.id);
      }
    }
  });
  child.stderr.resume();
  const rpc = (id, method, params) => new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`RPC timeout: ${method}`)), 10000);
    replies.set(id, msg => { clearTimeout(timer); resolve(msg); });
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
  });
  try {
    await rpc(1, 'initialize', { protocolVersion: '2024-11-05', capabilities: {}, clientInfo: { name: 't', version: '1' } });
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }) + '\n');
    const created = await rpc(2, 'tools/call', { name: 'browser_tabs', arguments: { action: 'new', url: 'about:blank' } });
    assert.ok(!created.error && !created.result?.isError);
    if (process.platform !== 'win32') {
      assert.ok(processesMatching(tmp).length > 0, 'expected headless browser running with isolated TMPDIR');
    }
    const exit = new Promise(resolve => child.once('exit', (code, signal) => resolve({ code, signal })));
    child.stdin.end();
    if (process.platform !== 'win32') {
      child.kill('SIGTERM');
      await delay(10);
      child.kill('SIGTERM');
    }
    const result = await Promise.race([
      exit,
      delay(6000).then(() => { throw new Error('browser-mcp did not exit promptly'); }),
    ]);
    assert.equal(result.signal, null, `expected graceful exit, got signal ${result.signal}`);
    assert.equal(result.code, 0, `expected exit code 0, got ${result.code}`);
    await delay(150);
    assert.deepEqual(processesMatching(tmp), [], 'expected zero orphaned browser processes after teardown');
  } finally {
    if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL');
    await rm(dir, { recursive: true, force: true });
  }
});
