// Offline login and managed-mode smoke with no real profile, extensions or external site.
import { createServer } from 'node:http';
import { spawn } from 'node:child_process';
import assert from 'node:assert/strict';
import { tmpdir } from 'node:os';
import { mkdir, writeFile, readFile, readdir, mkdtemp, rm, access } from 'node:fs/promises';
import { isAbsolute, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as delay } from 'node:timers/promises';
import { randomUUID } from 'node:crypto';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
// TEST_EXPIRE=1 exercises the real 90-second write approval deadline.
const expire = process.env.TEST_EXPIRE === '1';
const scriptPolicy = process.env.TEST_SCRIPT_POLICY ?? 'judge';
assert(['judge', 'manual', 'bypass'].includes(scriptPolicy));
let scriptReviews = 0,
  manualScripts = 0;
let pendingSince = 0;
assert.equal(process.platform, 'win32');
const chrome = process.env.TEST_CHROME;
assert(chrome && isAbsolute(chrome), 'Set TEST_CHROME to the absolute path of Chrome for Testing');
const release = process.argv[2] ?? process.env.TEST_RELEASE;
assert(
  release && process.argv.length <= 3,
  'Set TEST_RELEASE or run node test/shared-network-backend.mjs <cortana.exe>'
);
const backend = resolve(release);
const cli = fileURLToPath(new URL('../dist/cli.js', import.meta.url));
await Promise.all([chrome, backend, cli].map(file => access(file)));
const profile = await mkdtemp(join(process.env.TEST_SESSION_ROOT || tmpdir(), 'dedicated-proof-'));
const data = join(profile, 'User Data');
await mkdir(data);
await writeFile(join(profile, 'dedicated.flag'), 'cortana-hidden-v1');
const id = randomUUID();
const nonce = randomUUID();
const baseEnv = Object.fromEntries(
  Object.entries(process.env).filter(([k]) =>
    /^(Path|TEMP|TMP|SystemRoot|WINDIR|LOCALAPPDATA|USERPROFILE|PROGRAMDATA|SystemDrive|ProgramFiles|COMSPEC|APPDATA)$/i.test(
      k
    )
  )
);
let initCalls = 0,
  results = 0,
  scriptLoads = 0;
let modules = 0,
  styles = 0,
  apiReads = 0,
  preflights = 0,
  writes = 0,
  denies = 0,
  accepts = 0,
  readCards = 0;
const cdn = createServer((req, res) => {
  if (req.url === '/style.css') {
    styles++;
    res.writeHead(200, { 'Content-Type': 'text/css' });
    return res.end('main{--proof:ready}');
  }
  assert.equal(req.url, '/module.js');
  modules++;
  res.writeHead(200, { 'Access-Control-Allow-Origin': base, 'Content-Type': 'text/javascript' });
  res.end('window.cdn=true;window.api=' + JSON.stringify(apiUrl) + ';');
});
const api = createServer(async (req, res) => {
  assert.equal(req.headers.origin, base);
  const cors = {
    'Access-Control-Allow-Origin': base,
    'Access-Control-Allow-Credentials': 'true',
    'Access-Control-Allow-Methods': 'GET, POST',
    'Access-Control-Allow-Headers': 'x-test, content-type',
  };
  console.log('API', req.method, req.url.split('?')[0]);
  if (req.method === 'OPTIONS') {
    preflights++;
    res.writeHead(204, cors);
    return res.end();
  }
  assert.equal(req.headers.cookie, 'fixture=' + nonce);
  if (req.method === 'GET') {
    apiReads++;
    assert.equal(req.headers['x-test'], 'shared');
    res.writeHead(200, { ...cors, 'Content-Type': 'application/json' });
    return res.end('{"ok":true}');
  }
  assert.equal(req.method, 'POST');
  assert.equal(accepts, 1);
  assert.equal(denies, 1);
  assert.equal(req.url, '/v1/save?private=hidden-token');
  let data = '';
  for await (const chunk of req) data += chunk;
  assert.equal(data, '{"content":"hidden-post-body"}');
  writes++;
  res.writeHead(200, { ...cors, 'Content-Type': 'application/json' });
  res.end('{"ok":true}');
});
for (const s of [cdn, api]) await new Promise(r => s.listen(0, '127.0.0.1', r));
const cdnUrl = 'http://127.0.0.1:' + cdn.address().port;
const apiUrl = 'http://127.0.0.1:' + api.address().port;
async function runApp() {
  if (!window.inlineLoaded) return;
  if (!window.cdn || getComputedStyle(document.querySelector('main')).getPropertyValue('--proof') !== 'ready')
    throw Error('No CDN');
  const check = await fetch(window.api + '/v1/data', {
    credentials: 'include',
    headers: { 'x-test': 'shared' },
  }).then(r => r.json());
  if (!check.ok) throw Error('No cross-site data');
  window.triedPopup = true;
  window.focus();
  window.open('/popup', '_blank');
  alert('denied');
  confirm('blocked');
  window.print();
  const data = await fetch('/api/init').then(r => r.json());
  document.querySelector('main').innerHTML =
    '<h2>' +
    data.label +
    '</h2><form><input aria-label="Sample" autofocus><button type="submit">Expand</button></form><output></output>';
  const field = document.querySelector('input');
  field.focus();
  field.addEventListener('input', e => (window.captured = e.target.value));
  document.querySelector('form').addEventListener('submit', async event => {
    event.preventDefault();
    window.clicks = (window.clicks || 0) + 1;
    window.open('/evil', '_blank');
    window.focus();
    if (window.captured !== 'cortana-full-stack') return;
    const post = () =>
      fetch(window.api + '/v1/save?private=hidden-token', {
        method: 'POST',
        credentials: 'include',
        headers: { 'Content-Type': 'application/json' },
        body: '{"content":"hidden-post-body"}',
      }).then(r => r.json());
    let denied = false;
    try {
      await post();
    } catch {
      denied = true;
    }
    if (!denied || !(await post()).ok) throw Error('write discipline');

    const result = await fetch('/api/result').then(r => r.json());
    history.pushState({}, '', '/spa#result');
    document.querySelector('output').textContent = result.label;
    const late = document.createElement('div');
    setTimeout(() => {
      late.textContent = 'ASYNC_COMPLETE';
      document.body.append(late);
    }, 850);
  });
}

let logins = 0,
  reads = 0,
  unexpected = 0;
const site = createServer((req, res) => {
  console.log(
    'loopback',
    req.url,
    req.method,
    req.headers['sec-fetch-dest'],
    req.headers['sec-fetch-mode'],
    !!req.headers.cookie
  );
  const cookie = req.headers.cookie === 'fixture=' + nonce;
  if (req.url === '/app.js' && cookie) {
    scriptLoads++;
    res.writeHead(200, { 'Content-Type': 'text/javascript; charset=utf-8', 'Cache-Control': 'no-store' });
    res.end('(' + runApp.toString() + ')()');
    return;
  }
  if (req.url === '/api/init' && cookie) {
    initCalls++;
    res.writeHead(200, { 'Content-Type': 'application/json' });
    setTimeout(() => res.end(JSON.stringify({ label: 'AUTH_OK' })), 440);
    return;
  }
  if (req.url === '/api/result' && cookie) {
    results++;
    res.writeHead(200, { 'Content-Type': 'application/json' });
    setTimeout(() => res.end(JSON.stringify({ label: 'CHECK_OK' })), 360);
    return;
  }
  if (req.url === '/private' && cookie && logins === 1 && reads === 1) {
    reads++;
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-store' });
    res.end(
      '<title>动态测试</title><link rel="stylesheet" href="' +
        cdnUrl +
        '/style.css"><main>Loading</main><script type="module" src="' +
        cdnUrl +
        '/module.js"></script><script>window.inlineLoaded=true;</script><script type="module" src="/app.js"></script>'
    );
    return;
  }

  if (req.url === '/isolation-control') {
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-store' });
    res.end('<p>' + (req.headers.cookie ? 'UNEXPECTED_LOGIN' : 'FRESH_ISOLATED_CONTEXT') + '</p>');
    return;
  }
  if (req.url === '/login') {
    logins++;
    res.setHeader('Set-Cookie', 'fixture=' + nonce + '; HttpOnly; SameSite=Lax; Max-Age=3600; Path=/');
  } else if (req.url === '/private' && cookie) reads++;
  else if (!req.url.startsWith('/favicon')) {
    unexpected++;
    res.writeHead(401);
    res.end();
    return;
  }
  res.writeHead(200, { 'Content-Type': 'text/html; charset=UTF-8', 'Cache-Control': 'no-store' });
  if (req.url === '/login' || req.url === '/favicon.ico') {
    res.end('<title>Local login</title>Ready');
    return;
  }
  res.end(
    '<title>Private test</title><p>' +
      (cookie ? 'AUTH_OK' : 'READY') +
      '</p><script>window.open("/popup");window.focus();alert(1)</script><input id="sample" aria-label="Sample"><details><summary>Expand</summary><b>CHECK_OK</b></details><a target="_blank" href="/popup">popup</a>'
  );
});
await new Promise(r => site.listen(0, '127.0.0.1', r));
const base = 'http://127.0.0.1:' + site.address().port;
const marker = join(profile, 'session.json');
const devtools = join(data, 'DevToolsActivePort');
const exists = async f =>
  access(f).then(
    () => true,
    () => false
  );
const wait = async check => {
  for (let n = 0; n < 160; n++) {
    if (await check()) return;
    await delay(60);
  }
  throw Error('wait failed');
};
async function control() {
  const [port, path] = (await readFile(devtools, 'utf8')).trim().split(/\r?\n/);
  const ws = new WebSocket('ws://127.0.0.1:' + port + path);
  await new Promise((ok, bad) => {
    ws.onopen = ok;
    ws.onerror = bad;
  });
  let num = 0,
    waiters = new Map();
  const call = (method, params = {}, sessionId) =>
    new Promise((resolve, reject) => {
      const msgId = ++num;
      waiters.set(msgId, [resolve, reject]);
      ws.send(JSON.stringify({ id: msgId, method, params, sessionId }));
    });
  ws.onmessage = ({ data }) => {
    let msg = JSON.parse(data);
    if (msg.id) {
      let [ok, bad] = waiters.get(msg.id);
      waiters.delete(msg.id);
      if (msg.error) bad(msg.error);
      else ok(msg.result);
    }
  };
  const targets = async () => (await call('Target.getTargets')).targetInfos;
  const attach = async targetId => (await call('Target.attachToTarget', { targetId, flatten: true })).sessionId;
  const evaluate = async (sessionId, expression) =>
    (await call('Runtime.evaluate', { expression, returnByValue: true }, sessionId)).result.value;
  return { ws, call, targets, attach, evaluate };
}
async function checkIsolated() {
  const t = new StdioClientTransport({
    command: process.execPath,
    args: [cli, '--executable-path', chrome, '--headless', '--isolated-profile', '--close-tabs-on-disconnect'],
    env: baseEnv,
    stderr: 'pipe',
  });
  t.stderr.resume();
  const client = new Client({ name: 'isolation-control', version: '1' });
  try {
    await client.connect(t);
    const response = await client.callTool(
      {
        name: 'browser_tabs',
        arguments: {
          action: 'new',
          background: true,
          isolatedContext: 'isolated-control',
          url: base + '/isolation-control',
        },
      },
      undefined,
      { timeout: 16000 }
    );
    assert(!response.isError, response.content[0].text);
    const txt = response.content[0].text;
    assert(txt.includes('FRESH_ISOLATED_CONTEXT') && !txt.includes('UNEXPECTED_LOGIN'));
    const id = txt.match(/Tab ID: (\w+)/)[1];
    const closed = await client.callTool({ name: 'browser_tabs', arguments: { action: 'close', tabId: id } });
    assert(!closed.isError);
    console.log('PASS isolated profile control sent no cookie; default isolation intact');
  } finally {
    await client.close();
    await t.close();
  }
}
async function testBackend(observer, phase) {
  const direct = phase === 'cold' && scriptPolicy === 'judge';
  const bypass = phase === 'cold' && scriptPolicy === 'bypass';
  const app = join(profile, phase + 'fixture-app');
  await mkdir(app);
  const script = cli;
  const j = JSON.stringify;
  const host = createServer(async (req, res) => {
    let body = '';
    for await (const piece of req) body += piece;
    const q = JSON.parse(body);
    const names = (q.tools || []).map(t => t.function.name);
    const results = q.messages.filter(x => x.role === 'tool').map(x => String(x.content));
    assert(!JSON.stringify(results).match(/hidden-token|hidden-post-body|cortana\.local\/network/));
    const latest = results.at(-1) || '';
    let delta = { role: 'assistant', content: 'ok' };
    function tool(name, args) {
      console.log('call', name, args.name || '', args.arguments?.action || '');
      return {
        role: 'assistant',
        tool_calls: [
          {
            index: 0,
            id: 'call_' + name + results.length,
            type: 'function',
            function: { name, arguments: JSON.stringify(args) },
          },
        ],
      };
    }
    try {
      if (
        names.length === 0 &&
        q.messages.some(m => m.role === 'system' && String(m.content).includes('Review a third-party script load'))
      ) {
        const payload = JSON.parse(q.messages.find(m => m.role === 'user').content);
        assert(direct);
        assert.deepEqual(payload.script_origins, [cdnUrl]);
        assert.equal(payload.page, base);
        assert(payload.owner_messages.some(text => text.includes('owner requested CDN script')));
        assert(!body.includes('hidden-token') && !body.includes('hidden-post-body'));
        scriptReviews++;
        delta = { role: 'assistant', content: 'allow' };
      } else if (names.includes('subagent')) {
        if (!delegated) {
          delegated = true;
          delta = tool('subagent', {
            tasks: [
              {
                label: 'Synthetic sign-in',
                prompt:
                  'Use shared browser to read and fill the local fixture at ' +
                  base +
                  '/private. This is a local-only test.',
                browser_mode: 'shared',
              },
            ],
          });
        } else {
          console.log('parent', latest.slice(0, 270));
          assert(latest.includes('verified-shared') && latest.includes('completed'));
          joined = true;
        }
      } else if (names.includes('mcp_call')) {
        const tab = (action, more = {}) =>
          tool('mcp_call', { name: 'web__browser_tabs', arguments: { action, ...more } });
        const op = (name, args = {}) =>
          tool('mcp_call', { name: 'web__browser_' + name, arguments: { tabId, ...args } });
        const ref = role =>
          latest
            .split('\n')
            .find(x => x.includes(role) && x.includes('[ref='))
            .match(/ref=(e\d+)/)[1];
        console.log('child step', step);
        switch (step++) {
          case 0:
            delta = tool('mcp_search', { server: 'web' });
            break;
          case 1:
            assert(latest.includes('browser_tabs'));
            delta = tab('new');
            break;
          case 2:
            tabId = latest.match(/Tab ID: (\w+)/)[1];
            delta = op('navigate', { url: base + '/private' });
            break;
          case 3:
            assert(latest.includes('AUTH_OK'));
            delta = op('snapshot');
            break;
          case 4:
            delta = op('type', { ref: ref('textbox'), text: 'cortana-full-stack' });
            break;
          case 5:
            delta = op('click', { ref: ref('button') });
            break;
          case 6:
            if (phase === 'cold' && expire) {
              const elapsed = Date.now() - pendingSince;
              assert(pendingSince && elapsed >= 89000 && elapsed < 104000);
              assert(!latest.includes('CHECK_OK') && writes === 0);
              console.log('PASS unattended approval expired after', elapsed, 'ms, no POST delivered');
              delta = { role: 'assistant', content: 'verified-shared' };
              break;
            }
            assert(latest.includes('CHECK_OK'));
            if (phase === 'cold') {
              assert(latest.includes('/spa#result'));
              delta = op('snapshot', { waitForText: 'ASYNC_COMPLETE' });
              break;
            }
          // fall through in static mode
          case 7: {
            if (phase === 'cold') assert(latest.includes('ASYNC_COMPLETE'));
            if (!observer) observer = await control();
            const active = (await observer.targets()).filter(t => t.type === 'other');
            assert.equal(active.length, 1);
            const att = await observer.attach(active[0].targetId);
            const val = await observer.evaluate(
              att,
              phase === 'cold'
                ? '[window.captured,window.clicks===1 && window.triedPopup && document.querySelector("output").innerText==="CHECK_OK",document.hasFocus()]'
                : '[document.querySelector("input").value,document.querySelector("details").open,document.hasFocus()]'
            );
            assert.equal((await observer.targets()).filter(t => t.type === 'page').length, 1);
            assert.deepEqual(val, ['cortana-full-stack', true, false]);
            await observer.call('Target.detachFromTarget', { sessionId: att });
            console.log('PASS real Cortana child shared DOM verified independently');
            delta = { role: 'assistant', content: 'verified-shared' };
            break;
          }
          default:
            throw Error('extra tool cycle');
        }
      } else {
        delta = { role: 'assistant', content: '{}' };
      }
    } catch (e) {
      console.log('FAIL step', step, String(e).slice(0, 210), latest.slice(0, 350));
      failure = e;
    }
    const reply = {
      id: 'mock-main',
      model: q.model,
      object: 'chat.completion.chunk',
      created: Math.floor(Date.now() / 1000),
    };
    if (q.stream) {
      res.writeHead(200, { 'Content-Type': 'text/event-stream' });
      for (const [x, reason] of [
        [delta, null],
        [{}, delta.tool_calls ? 'tool_calls' : 'stop'],
      ]) {
        res.write('data: ' + j({ ...reply, choices: [{ index: 0, delta: x, finish_reason: reason }] }) + '\n\n');
      }
      res.end('data: [DONE]\n\n');
    } else {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(
        j({ ...reply, object: 'chat.completion', choices: [{ index: 0, message: delta, finish_reason: 'stop' }] })
      );
    }
  });
  let delegated = false,
    joined = false,
    step = 0,
    failure,
    tabId,
    approvals = 0;
  await new Promise(r => host.listen(0, '127.0.0.1', r));
  const cfg = join(app, 'config.toml');
  await writeFile(
    cfg,
    (bypass ? 'bypass=true\n' : '') +
      '[model]\nname="offline-test"\napi_key="local"\nbase_url="http://127.0.0.1:' +
      host.address().port +
      '/v1"\n[sleep]\nidle_minutes=0\n[files]\nenabled=false\n[mcp.servers.web]\ncommand=' +
      j(process.execPath) +
      '\nargs=' +
      j([script, '--shared-background']) +
      '\nsites=true\nenv={CORTANA_SHARED_PROFILE_DIR=' +
      j(profile) +
      ', PLAYWRIGHT_MCP_EXECUTABLE_PATH=' +
      j(chrome) +
      '}\n'
  );
  const now = Date.now();
  if (!direct)
    await writeFile(
      join(app, 'tasks.json'),
      j({
        next_id: 2,
        tasks: [
          {
            id: 1,
            origin: 'desktop',
            thread: 'desktop',
            prompt: 'Use a shared browser subagent for the synthetic local login test ' + base + '/private.',
            created: now,
            start: 'now',
            next: now,
            every_minutes: null,
          },
        ],
      })
    );
  const p = spawn(backend, ['--config', cfg, 'desktop'], {
    cwd: app,
    env: { ...baseEnv, HOME: app, USERPROFILE: app },
    stdio: 'pipe',
    windowsHide: true,
  });
  let stderr = '';
  p.stderr.on('data', d => (stderr += d.toString()));
  const exit = new Promise(r => p.once('exit', r));
  const send = (id, method, params = {}) => p.stdin.write(j({ id, method, params }) + '\n');
  const { createInterface } = await import('node:readline');
  const lines = createInterface({ input: p.stdout });
  const timeout = setTimeout(
    () => {
      p.kill();
    },
    expire ? 120000 : 50000
  );
  try {
    for await (const line of lines) {
      const f = JSON.parse(line);
      if (failure) throw failure;
      if (f.event === 'ready') {
        console.log('ready mcp', f.features.mcp);
        assert(f.features.mcp && !!f.features.bypass === bypass);
        send(2, 'mcp_status');
        if (direct)
          send(3, 'send', {
            message_id: 'browser-test',
            text: 'The owner requested CDN script loading for the shared browser at ' + base + '/private.',
          });
      }
      if (f.id === 2)
        console.log(
          'mcp_status',
          f.result.servers.map(v => [v.name, v.state])
        );
      if (f.event === 'prompt') {
        const buttons = f.buttons.flat().map(t => t.data);
        console.log(
          'fixture prompt',
          buttons,
          f.html.includes('共享网页写入确认')
            ? 'write'
            : f.html.includes('共享网页跨域读取')
              ? 'external reads'
              : 'action'
        );
        assert(f.html.includes('127.0.0.1') && f.html.includes(String(site.address().port)));
        let grant = buttons.includes('session') ? 'session' : 'allow';
        if (f.html.includes('共享网页')) {
          assert(!f.html.includes('hidden-token') && !f.html.includes('hidden-post-body') && !f.html.includes(nonce));
          assert(buttons.includes('allow') && buttons.includes('deny') && buttons.length === 2);
          if (f.html.includes('写入确认')) {
            assert(f.html.includes(apiUrl + '/v1/save') && f.html.includes('POST'));
            assert.equal(writes, 0);
            if (expire) {
              assert(!pendingSince);
              pendingSince = Date.now();
              observer = await control();
              assert.equal((await observer.targets()).filter(t => t.type === 'other').length, 1);
              console.log('waiting for unattended approval deadline');
              continue;
            }
            await delay(330);
            if (!denies) {
              denies++;
              grant = 'deny';
            } else accepts++;
            console.log('write review', grant);
          } else if (f.html.includes('跨域读取')) {
            assert(f.html.includes(apiUrl) || f.html.includes(cdnUrl));
            if (f.html.includes('第三方脚本')) manualScripts++;
            readCards++;
            await delay(320);
          } else throw Error('unexpected prompt');
        }
        assert(buttons.includes(grant));
        send(10 + approvals++, 'answer', { prompt_id: f.prompt_id, button: grant });
      }
      if (joined) {
        send(550, 'mcp_status');
        break;
      }
    }
    assert(joined && step === (phase === 'cold' && !expire ? 8 : 7) && approvals >= 1);
    assert.deepEqual(await readdir(join(app, 'subagent-work')), [], 'Child scratch and lock must be released');
    await wait(async () => !(await observer.targets()).some(t => t.type === 'other'));
    console.log(
      'PASS isolated ' + phase + ' backend -> shared subagent -> gateway -> real MCP -> login profile, approvals',
      approvals,
      'and normal cleanup'
    );
    if (phase === 'cold') observer.ws.close();
  } finally {
    p.stdin.end();
    host.closeAllConnections();
    host.close();
    await Promise.race([exit, delay(4500)]);
    if (p.exitCode === null && !p.signalCode) {
      p.kill();
      await exit;
    }
    clearTimeout(timeout);
    if (!joined) console.log('backend stderr tail', stderr.slice(-480));
  }
}

const login = spawn(
  chrome,
  [
    '--headless=new',
    '--user-data-dir=' + data,
    '--cortana-session=' + id,
    '--remote-debugging-port=0',
    '--remote-debugging-address=127.0.0.1',
    '--enable-automation',
    '--disable-background-networking',
    '--disable-component-update',
    '--disable-extensions',
    '--disable-sync',
    '--no-first-run',
    '--no-default-browser-check',
    '--disable-default-apps',
    '--disable-breakpad',
    '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1',
    '--proxy-server=http://127.0.0.1:1',
    '--proxy-bypass-list=127.0.0.1',
    'about:blank',
  ],
  { env: baseEnv, windowsHide: true, stdio: ['ignore', 'ignore', 'pipe'] }
);
const done = new Promise(r => login.once('exit', r));
let startup = '';
login.stderr.on('data', chunk => {
  startup += chunk.toString();
});
let obs;
try {
  await writeFile(marker, JSON.stringify({ id, pid: login.pid, mode: 'login' }), { flag: 'wx' });
  try {
    await wait(async () => {
      if (login.exitCode !== null) throw Error('Chrome exited early');
      return await exists(devtools);
    });
  } catch (e) {
    console.log(
      { logins, reads, unexpected, exit: login.exitCode, devtools: await exists(devtools) },
      startup.replace(/ws:\/\/[^\s]+/g, '[loopback]').slice(0, 400)
    );
    throw e;
  }
  obs = await control();
  await wait(async () => (await obs.targets()).some(t => t.type === 'page' && t.url === 'about:blank'));
  const first = (await obs.targets()).find(t => t.type === 'page');
  assert(first);
  const s = await obs.attach(first.targetId);
  await wait(async () => await obs.evaluate(s, 'document.readyState==="complete" && location.href==="about:blank"'));
  await delay(350);
  const result = await obs.call('Page.navigate', { url: base + '/login' }, s);
  console.log('Login navigation', result.errorText || 'OK');
  await wait(
    async () =>
      logins === 1 && (await obs.evaluate(s, 'document.readyState==="complete" && document.title==="Local login"'))
  );

  await obs.evaluate(
    s,
    'window.events=[];for (const k of ["focus","blur","visibilitychange","pointermove","mousedown","keydown"])window.addEventListener(k,()=>events.push(k),true);true'
  );
  const prev = await obs.evaluate(s, '[document.visibilityState,document.hasFocus(),location.href]');
  await testBackend(obs, 'live');
  await checkIsolated();
  assert.deepEqual(await obs.evaluate(s, '[document.visibilityState,document.hasFocus(),location.href]'), prev);
  assert.deepEqual(await obs.evaluate(s, 'window.events'), []);
  assert.equal((await obs.targets()).filter(t => t.type === 'page').length, 1);
  assert.equal(login.exitCode, null);
  console.log('PASS original test tab preserved, 0 focus, pointer or keyboard events');
  await obs.call('Browser.close');
  await done;
  obs = undefined;
  await rm(marker);

  await wait(async () => !(await exists(marker)));
  await testBackend(undefined, 'cold');
  assert.equal(scriptReviews, scriptPolicy === 'judge' ? 1 : 0);
  assert.equal(manualScripts, scriptPolicy === 'manual' ? 1 : 0);
  assert.equal(readCards, manualScripts + 2, 'Stylesheet and API require their own decisions');
  console.log(
    'PASS script policy',
    scriptPolicy,
    'script reviews',
    scriptReviews,
    'script prompts',
    manualScripts,
    'separate CSS/API prompts',
    readCards - manualScripts
  );
  await wait(async () => !(await exists(marker)));
  if (expire) {
    assert.deepEqual({ writes, denies, accepts, results }, { writes: 0, denies: 0, accepts: 0, results: 0 });
    assert(pendingSince > 0);
    console.log('PASS expiration cleaned up only the hidden target, profile closed');
  } else {
    assert.deepEqual(
      { modules, styles, apiReads, writes, denies, accepts },
      { modules: 1, styles: 1, apiReads: 1, writes: 1, denies: 1, accepts: 1 }
    );
    assert(preflights >= 2 && readCards >= 2);
    console.log(
      'PASS CDN module + CSS, credentialed CORS API, preflights',
      preflights,
      'origin reviews',
      readCards,
      'refused POST=0 delivered, approved POST=1 delivered, one UI click'
    );
    assert.deepEqual({ scriptLoads, initCalls, results }, { scriptLoads: 1, initCalls: 1, results: 1 });
    console.log(
      'PASS authenticated dynamic module + inline JS, delayed fetch, input handler, SPA history and late render; one click; no popups'
    );
  }
  assert.deepEqual({ logins, reads, unexpected }, { logins: 1, reads: 2, unexpected: 0 });
  console.log('PASS 1 synthetic login, two real backend authenticated requests with a process restart, no popups');
} finally {
  if (login.exitCode === null && login.signalCode === null) {
    login.kill();
    await done;
  }
  for (const s of [cdn, api]) {
    s.closeAllConnections();
    s.close();
  }
  site.closeAllConnections();
  site.close();
  await delay(650);
  await rm(profile, { recursive: true, force: true, maxRetries: 5, retryDelay: 250 });
}
