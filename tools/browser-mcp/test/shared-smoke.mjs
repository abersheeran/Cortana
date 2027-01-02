// Run from tools/browser-mcp after building. No existing browser or CDP address is accepted.
// The test creates its own headless Chrome for Testing profile and loopback site.
import { fileURLToPath } from 'node:url';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { access, readFile, mkdtemp, rm } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import { tmpdir } from 'node:os';
import { setTimeout as pause } from 'node:timers/promises';
const exe = process.env.TEST_CHROME;
assert(exe && isAbsolute(exe), 'Set TEST_CHROME to the absolute path of Chrome for Testing');
await access(exe);
const dir = await mkdtemp(join(tmpdir(), 'cortana-isolated-'));
const proc = spawn(
  exe,
  [
    '--headless=new',
    '--user-data-dir=' + dir,
    '--remote-debugging-port=0',
    '--remote-debugging-address=127.0.0.1',
    '--disable-background-networking',
    '--disable-component-update',
    '--disable-extensions',
    '--disable-sync',
    '--no-first-run',
    '--no-default-browser-check',
    '--disable-default-apps',
    '--disable-domain-reliability',
    '--disable-breakpad',
    '--disable-crash-reporter',
    '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1',
    '--proxy-server=http://127.0.0.1:1',
    '--proxy-bypass-list=127.0.0.1',
    'about:blank',
  ],
  {
    windowsHide: true,
    stdio: 'ignore',
    env: Object.fromEntries(
      Object.entries(process.env).filter(([k]) =>
        /^(Path|TEMP|TMP|SystemRoot|WINDIR|LOCALAPPDATA|USERPROFILE|PROGRAMDATA|SystemDrive)$/i.test(k)
      )
    ),
  }
);
const exited = new Promise(r => proc.on('exit', r));
let c;
try {
  let info;
  for (let i = 0; i < 110 && !info; ++i) {
    try {
      info = await readFile(join(dir, 'DevToolsActivePort'), 'utf8');
    } catch {
      await pause(100);
    }
  }
  const [port, path] = info.trim().split(/\r?\n/),
    wsUrl = 'ws://127.0.0.1:' + port + path;
  const ws = new WebSocket(wsUrl);
  await new Promise((ok, bad) => {
    ws.onopen = ok;
    ws.onerror = bad;
  });
  let n = 0;
  const pending = new Map();
  c = (method, params = {}, sessionId) =>
    new Promise((r, j) => {
      const id = ++n;
      pending.set(id, [r, j]);
      ws.send(JSON.stringify({ id, method, params, sessionId }));
    });
  ws.onmessage = ({ data }) => {
    const m = JSON.parse(data);
    if (m.id) {
      const [r, j] = pending.get(m.id);
      pending.delete(m.id);
      if (m.error) j(m.error);
      else r(m.result);
    }
  };

  const { createServer } = await import('node:http');
  const { Client } = await import('@modelcontextprotocol/sdk/client/index.js');
  const { StdioClientTransport } = await import('@modelcontextprotocol/sdk/client/stdio.js');
  const ticket = crypto.randomUUID();
  let authenticated = 0,
    escaped = 0,
    waiting = false;
  const held = Promise.withResolvers();
  const server = createServer((req, res) => {
    if (req.url === '/hold') {
      waiting = true;
      held.resolve();
      return;
    }
    if (req.url === '/fail') {
      res.writeHead(503);
      res.end();
      return;
    }
    if (req.url === '/evil') escaped++;
    const ok = req.headers.cookie === 'fixture=' + ticket;
    if (ok) authenticated++;
    res.writeHead(ok ? 200 : 401, { 'Content-Type': 'text/html; charset=utf-8' });
    if (req.url === '/one' || req.url === '/two') {
      res.end(
        '<p>' +
          (req.url === '/one' ? 'FIRST_ONLY' : 'SECOND_ONLY') +
          '</p><input autofocus><a target="_blank" href="/evil">popup</a><script>window.focus();window.open("/evil");alert("modal")</script>'
      );
      return;
    }
    res.end(
      ok
        ? '<title>Private fixture</title><p>AUTHENTICATED</p><script>window.open("/evil");window.focus();alert("no")</script><input id="query" aria-label="Search"><details><summary>open</summary><p>DETAIL_OK</p></details><a href="/next">link</a>'
        : 'denied'
    );
  });
  await new Promise(r => server.listen(0, '127.0.0.1', r));
  const site = 'http://127.0.0.1:' + server.address().port;
  const transport = new StdioClientTransport({
    command: process.execPath,
    args: [fileURLToPath(new URL('../dist/cli.js', import.meta.url)), '--shared-background'],
    env: { CORTANA_SHARED_CDP_WS: wsUrl },
    stderr: 'pipe',
  });
  const client = new Client({ name: 'isolated-mcp-smoke', version: '1' });
  try {
    const targets = async () => (await c('Target.getTargets')).targetInfos;
    const original = (await targets()).find(x => x.type === 'page');
    const attach = async targetId => (await c('Target.attachToTarget', { targetId, flatten: true })).sessionId;
    const origSession = await attach(original.targetId);
    const inspect = async (s, expression) =>
      (await c('Runtime.evaluate', { expression, returnByValue: true }, s)).result.value;
    const state = () => inspect(origSession, '[document.visibilityState,document.hasFocus(),location.href]');
    const before = await state();
    await c('Storage.setCookies', { cookies: [{ name: 'fixture', value: ticket, url: site + '/', httpOnly: true }] });
    // Optional real Rust gateway leg. Its browser address always comes from this
    // process's temporary profile. The application and installed servers stay out.
    if (process.argv[2] === '--rust') {
      const bin = process.argv[3];
      assert(bin && /cortana_mcp-[a-f0-9]+(?:\.exe)?$/i.test(bin));
      const spawned = [];
      const record = e => {
        const m = JSON.parse(e.data);
        if (m.method === 'Target.targetCreated') spawned.push(m.params.targetInfo);
      };
      ws.addEventListener('message', record);
      await c('Target.setDiscoverTargets', { discover: true });
      await inspect(
        origSession,
        'window.changes=[];for(const k of ["focus","blur","visibilitychange","pointermove","keydown"])window.addEventListener(k,()=>changes.push(k),true);true'
      );
      const rust = spawn(
        bin,
        ['--ignored', '--exact', 'gateway::multi_tests::shared_hidden_stdio_gateway', '--nocapture'],
        {
          cwd: dir,
          windowsHide: true,
          stdio: ['pipe', 'pipe', 'pipe'],
          timeout: 25000,
          env: {
            ...Object.fromEntries(
              Object.entries(process.env).filter(([k]) =>
                /^(Path|SystemRoot|WINDIR|SystemDrive|COMSPEC|PATHEXT)$/i.test(k)
              )
            ),
            TEMP: dir,
            TMP: dir,
            USERPROFILE: dir,
            HOME: dir,
            FIXTURE_BROWSER_WS: wsUrl,
            FIXTURE_SITE: site + '/',
            FIXTURE_NODE: process.execPath,
            FIXTURE_CLI: fileURLToPath(new URL('../dist/cli.js', import.meta.url)),
          },
        }
      );
      let log = '',
        verification;
      async function checkDOM() {
        const owned = (await targets()).filter(t => t.type === 'other');
        assert.equal(owned.length, 1);
        assert.equal(owned[0].url, site + '/');
        const session = await attach(owned[0].targetId);
        try {
          const values = await inspect(
            session,
            '[document.querySelector("input").value,document.querySelector("details").open,document.hasFocus()]'
          );
          assert.deepEqual(values, ['rust-dom-proof', true, false]);
          console.log('PASS independent DOM readback of text, click and focus');
        } finally {
          await c('Target.detachFromTarget', { sessionId: session });
        }
      }
      for (const stream of [rust.stdout, rust.stderr])
        stream.on('data', d => {
          log += d;
          if (!verification && log.includes('CHECK inspect now')) {
            verification = checkDOM().then(
              () => rust.stdin.end('verified\n'),
              err => {
                console.error(err);
                rust.stdin.end('failed\n');
              }
            );
          }
        });
      const code = await new Promise((resolve, reject) => {
        rust.once('error', reject);
        rust.once('close', resolve);
      });
      console.log(log.replaceAll(wsUrl, '[local endpoint]').replaceAll(ticket, '[fixture]'));
      assert.equal(code, 0);
      assert(verification);
      await verification;
      assert.match(log, /1 passed; 0 failed/);
      assert.equal(authenticated, 1);
      assert.equal(escaped, 0);
      assert.equal(spawned.filter(t => t.type === 'other').length, 1);
      assert(!spawned.some(t => t.type === 'page' && t.targetId !== original.targetId));
      assert.deepEqual(await state(), before);
      assert.deepEqual(await inspect(origSession, 'window.changes'), []);
      assert(!(await targets()).some(t => t.type === 'other'));
      ws.removeEventListener('message', record);
      console.log('PASS Rust gateway -> stdio MCP -> hidden Chromium; cookie, original focus and cleanup verified');
    } else {
      await client.connect(transport);
      const tools = (await client.listTools()).tools;
      console.log('tools', tools.map(x => x.name).join(','));
      assert.equal(tools.find(x => x.name === 'browser_tabs').inputSchema.properties.hiddenOnly.const, true);
      const call = async (name, args) =>
        client.callTool({ name: 'browser_' + name, arguments: args }, undefined, { timeout: 7500 });
      const ok = async (name, args) => {
        const res = await call(name, args);
        const t = res.content[0].text;
        assert(!res.isError, t);
        return t;
      };
      assert.match(await ok('tabs', { action: 'list' }), /No open tabs/);
      const blank = await ok('tabs', { action: 'new', background: true });
      const tabId = blank.match(/- Tab ID: (\w+)/)[1];
      const all = await targets();
      const hidden = all.find(x => x.type === 'other' && x.url.startsWith('about:blank#'));
      assert(hidden);
      assert.equal(all.filter(x => x.type === 'page').length, 1);
      assert.deepEqual(await state(), before);
      console.log('PASS hidden creation; original tab unchanged');
      const page = await ok('navigate', { tabId, url: site + '/' });
      assert.match(page, /AUTHENTICATED/);
      assert.equal(authenticated, 1);
      console.log('PASS shared HttpOnly cookie (local server verified)');
      const ref = (t, role) => {
        const l = t.split('\n').find(x => x.startsWith('- ' + role + ' '));
        assert(l, t);
        return l.match(/ref=(e\d+)/)[1];
      };
      const snap = await ok('snapshot', { tabId });
      const typed = await ok('type', { tabId, ref: ref(snap, 'textbox'), text: 'cortana-smoke' });
      const clicked = await ok('click', { tabId, ref: ref(typed, 'button') });
      assert.match(clicked, /DETAIL_OK/);
      const observer = await attach(hidden.targetId);
      const value = await inspect(
        observer,
        '[document.querySelector("input").value,document.querySelector("details").open,document.hasFocus()]'
      );
      assert.deepEqual(value, ['cortana-smoke', true, false]);
      await c('Target.detachFromTarget', { sessionId: observer });
      assert.deepEqual(await state(), before);
      assert.equal((await targets()).filter(t => t.type === 'page').length, 1);
      console.log('PASS snapshot, text, click and focus, popup suppressed');
      for (const [name, args] of [
        ['tabs', { action: 'focus', tabId }],
        ['snapshot', { tabId: 'tforeign' }],
        ['evaluate', { tabId, expression: '1' }],
      ]) {
        const failed = await call(name, args).then(
          r => r.isError,
          () => true
        );
        assert(failed);
      }
      console.log('PASS refused focus, foreign ID and evaluate');
      await ok('tabs', { action: 'close', tabId });
      await pause(160);
      assert(!(await targets()).some(x => x.targetId === hidden.targetId));
      assert.deepEqual(await state(), before);
      console.log('PASS cleanup and original tab preserved');

      // Observe the full interval, including transient focus changes and transient popups.
      const unexpected = [];
      const listener = e => {
        const event = JSON.parse(e.data);
        if (
          event.method === 'Target.targetCreated' &&
          event.params.targetInfo.type === 'page' &&
          event.params.targetInfo.targetId !== original.targetId
        )
          unexpected.push('new window/tab');
      };
      ws.addEventListener('message', listener);
      await c('Target.setDiscoverTargets', { discover: true });
      await inspect(
        origSession,
        'window.events=[]; for (const k of ["focus","blur","visibilitychange","keydown","pointermove","mousedown"]) window.addEventListener(k,()=>events.push(k),true);true'
      );
      const fresh = async url =>
        (await ok('tabs', { action: 'new', background: true, url })).match(/- Tab ID: (\w+)/)[1];
      const clean = async count => {
        for (let i = 0; i < 60; ++i) {
          const a = await targets();
          if (a.filter(t => t.type === 'other').length === count) return;
          await pause(50);
        }
        assert.fail('unexpected hidden target count, wanted ' + count);
      };
      const guard = async () => {
        assert.deepEqual(await state(), before);
        assert.deepEqual(await inspect(origSession, 'window.events'), []);
        assert.deepEqual(unexpected, []);
        assert.equal(escaped, 0);
      };
      const [one, two] = await Promise.all([fresh(site + '/one'), fresh(site + '/two')]);
      assert.notEqual(one, two);
      await clean(2);
      const [first, second] = await Promise.all([ok('snapshot', { tabId: one }), ok('snapshot', { tabId: two })]);
      assert.match(first, /FIRST_ONLY/);
      assert.match(second, /SECOND_ONLY/);
      const blocked = await call('click', { tabId: one, ref: ref(first, 'link') });
      assert.equal(blocked.isError, true);
      await clean(1);
      assert.match(await ok('snapshot', { tabId: two }), /SECOND_ONLY/);
      await guard();
      console.log(
        'PASS concurrent targets, target=_blank refused, sibling preserved, no popup or focus/input events'
      );
      const refused = await call('tabs', { action: 'new', url: site + '/fail' });
      assert.equal(refused.isError, true);
      await clean(1);
      console.log('PASS failed creation closed only its hidden target');
      const cancel = new AbortController();
      const inflight = client
        .callTool({ name: 'browser_tabs', arguments: { action: 'new', url: site + '/hold' } }, undefined, {
          signal: cancel.signal,
          timeout: 6000,
        })
        .then(
          () => false,
          () => true
        );
      await Promise.race([
        held.promise,
        pause(3500).then(() => {
          if (!waiting) throw Error('no pending navigation');
        }),
      ]);
      const during = await ok('tabs', { action: 'list' });
      assert.equal(during.split('\n').filter(row => row.startsWith('- t')).length, 1);
      assert(during.includes(two));
      console.log('PASS pending target not published before its creation receipt');
      cancel.abort();
      assert(await inflight);
      await clean(1);
      assert.match(await ok('snapshot', { tabId: two }), /SECOND_ONLY/);
      await guard();
      console.log('PASS cancelled in-flight navigation released target and preserved sibling');
      // A failed mutation of an existing tab also releases just that target.
      const stale = await fresh(site + '/one');
      const old = await ok('snapshot', { tabId: stale });
      await ok('snapshot', { tabId: stale });
      const bad = await call('type', { tabId: stale, ref: ref(old, 'textbox'), text: 'must-not-write' });
      assert.equal(bad.isError, true);
      assert(bad.content[0].text.includes('- Tab ' + stale + ' was closed:'));
      await clean(1);
      assert.match(await ok('snapshot', { tabId: two }), /SECOND_ONLY/);
      await guard();
      console.log('PASS stale reference stopped without touching sibling');
      await client.close();
      await clean(0);
      await guard();
      console.log('PASS clean stdio disconnect');
      const crashTransport = new StdioClientTransport({
        command: process.execPath,
        args: [fileURLToPath(new URL('../dist/cli.js', import.meta.url)), '--shared-background'],
        env: { CORTANA_SHARED_CDP_WS: wsUrl },
        stderr: 'pipe',
      });
      const crashClient = new Client({ name: 'crash-test', version: '1' });
      try {
        await crashClient.connect(crashTransport);
        const result = await crashClient.callTool({
          name: 'browser_tabs',
          arguments: { action: 'new', url: site + '/one' },
        });
        assert(!result.isError);
        await clean(1);
        const pid = crashTransport.pid;
        assert(Number.isInteger(pid) && pid > 1);
        process.kill(pid, 'SIGKILL'); // Only this test's dedicated MCP child.
        await clean(0);
        await guard();
        console.log('PASS lost MCP process, session-bound cleanup, original target and focus unchanged');
      } finally {
        await crashClient.close();
        await crashTransport.close();
      }
      ws.removeEventListener('message', listener);
    }
  } finally {
    await client.close();
    await transport.close();
    server.closeAllConnections();
    server.close();
  }
} finally {
  if (c) await Promise.race([c('Browser.close').catch(() => {}), pause(1200)]);
  await Promise.race([exited, pause(3500)]);
  if (proc.exitCode === null) {
    proc.kill();
    await exited;
  }
  await rm(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 250 });
}
