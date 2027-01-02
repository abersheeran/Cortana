// Windows. Requires a compiled MCP, a local Chrome for Testing, no internet or profiles.
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { mkdtemp, mkdir, readFile, rm, writeFile, access } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { isAbsolute, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as delay } from 'node:timers/promises';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { externalAllowed, safeDestination } from '../dist/network.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';

assert.equal(process.platform, 'win32');
for (const url of [
  'http://third.example/js',
  'https://127.0.0.1/api',
  'https://192.168.31.1/api',
  'https://[::1]/api',
  'https://10.0.0.1/api',
  'https://localhost/api',
  'https://service.internal/api',
]) {
  assert.equal(await externalAllowed('https://app.example', new URL(url)), false);
}
assert.equal(
  safeDestination(new URL('https://api.example/v1/save/24384?key=x#info')),
  'https://api.example/v1/save/_'
);
console.log('PASS private destinations, insecure origins and redaction controls');
const chrome = process.env.TEST_CHROME;
assert(chrome && isAbsolute(chrome), 'Set TEST_CHROME to the absolute path of Chrome for Testing');
await access(chrome);
const profile = await mkdtemp(join(tmpdir(), 'cortana-network-'));
const data = join(profile, 'User Data');
await mkdir(data);
await writeFile(join(profile, 'dedicated.flag'), 'cortana-hidden-v1');
const listen = async handler => {
  const server = createServer(handler);
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  return [server, 'http://127.0.0.1:' + server.address().port];
};
const writes = [];
let foreign = 0;
const [cdn, other] = await listen((req, res) => {
  foreign++;
  res.end('unreadable');
});
const [site, origin] = await listen(async (req, res) => {
  if (req.method !== 'GET') {
    let body = '';
    for await (const data of req) body += data;
    writes.push([req.method, body]);
    res.end('SUCCESS');
    return;
  }
  const method = req.url.slice(1);
  const script =
    method === 'retry'
      ? 'const post=()=>fetch("/v1/save",{method:"POST",body:"retry"});post().catch(post).catch(failed);'
      : method === 'stale'
        ? 'setTimeout(()=>history.pushState({},"","/other"),170);fetch("/v1/save",{method:"POST",body:"value"}).then(r=>r.text()).then(done,failed);'
        : method === 'cors'
          ? 'fetch("' + other + '/data").then(r=>r.text()).then(done,failed);'
          : method === 'PATCH'
            ? 'const x=new XMLHttpRequest();x.open("PATCH","/v1/save?secret=token");x.onload=()=>done(x.responseText);x.onerror=failed;x.send("value");'
            : 'fetch("/v1/save?secret=token",{method:"' +
              method +
              '",body:"value"}).then(r=>r.text()).then(done,failed);';
  res.writeHead(200, { 'Content-Type': 'text/html;charset=utf-8' });
  res.end(
    '<p>pending</p><script>const done=t=>document.querySelector("p").textContent=t;const failed=()=>done("BLOCKED");' +
      script +
      '</script>'
  );
});
const transport = new StdioClientTransport({
  command: process.execPath,
  args: [fileURLToPath(new URL('../dist/cli.js', import.meta.url)), '--shared-background'],
  env: { CORTANA_SHARED_PROFILE_DIR: profile, PLAYWRIGHT_MCP_EXECUTABLE_PATH: chrome },
  stderr: 'pipe',
});
transport.stderr.resume();
const client = new Client({ name: 'private-gateway-fixture', version: '1' });
const key = 'cortana.local/network';
const call = (name, args, meta) =>
  client.callTool(
    { name: 'browser_' + name, arguments: args, ...(meta ? { _meta: { [key]: meta } } : {}) },
    undefined,
    { timeout: 16000 }
  );
const ask = async method => {
  const r = await call('tabs', { action: 'new', url: origin + '/' + method }, { start: true });
  assert(!r.isError, JSON.stringify(r));
  const q = r._meta?.[key];
  assert(q);
  assert.equal(q.method, method === 'cors' ? 'READ' : ['stale', 'retry'].includes(method) ? 'POST' : method);
  assert.equal(q.page, origin);
  assert(!JSON.stringify(r).includes('secret=') && !JSON.stringify(r).includes('value'));
  return q;
};
const reply = (q, answer) => call('tabs', { action: 'list' }, { token: q.token, tab: q.tab, answer });
const close = async q => assert(!(await call('tabs', { action: 'close', tabId: q.tab })).isError);
let socket;
try {
  await client.connect(transport);
  const [a, b] = await Promise.all([ask('POST'), ask('PATCH')]);
  assert.notEqual(a.tab, b.tab);
  assert((await reply({ ...a, tab: b.tab }, 'allow')).isError);
  assert((await call('tabs', { action: 'list', _meta: { [key]: { token: a.token, answer: 'allow' } } })).isError);
  assert((await call('tabs', { action: 'list', token: a.token, answer: 'allow' })).isError);
  await delay(230);
  assert.deepEqual(writes, []);
  assert.match((await reply(a, 'deny')).content[0].text, /BLOCKED/);
  assert((await reply(a, 'allow')).isError);
  assert.match((await reply(b, 'allow')).content[0].text, /SUCCESS/);
  assert((await reply(b, 'allow')).isError);
  await close(a);
  await close(b);
  assert.deepEqual(writes, [['PATCH', 'value']]);
  console.log('PASS concurrent tabs, forged and stale decisions rejected, denied POST, single XHR PATCH');
  for (const method of ['PUT', 'DELETE']) {
    const q = await ask(method);
    assert.match((await reply(q, 'allow')).content[0].text, /SUCCESS/);
    await close(q);
  }
  assert.deepEqual(writes, [
    ['PATCH', 'value'],
    ['PUT', 'value'],
    ['DELETE', 'value'],
  ]);
  console.log('PASS PUT and DELETE each authorized once');
  for (const answer of ['deny', 'allow']) {
    const q = await ask('cors');
    assert.match((await reply(q, answer)).content[0].text, /BLOCKED/);
    assert.equal(foreign, answer === 'allow' ? 1 : 0);
    await close(q);
  }
  console.log('PASS denied third party got zero requests, approved cross-origin call still subject to CORS');
  const stale = await ask('stale');
  await delay(350);
  assert.match((await reply(stale, 'allow')).content[0].text, /BLOCKED/);
  await close(stale);
  assert.equal(writes.length, 3);
  console.log('PASS same-origin SPA route change invalidates a pending POST');
  const q = await ask('POST');
  assert((await reply(q, 'cancel')).isError);
  assert((await reply(q, 'allow')).isError);
  await delay(300);
  assert.equal(writes.length, 3);
  console.log('PASS cancellation invalidates the decision and sends no bytes');
  const retry = await ask('retry');
  assert((await reply(retry, 'cancel')).isError);
  await delay(400);
  assert.equal(writes.length, 3, 'retry must not escape cancellation during target shutdown');
  console.log('PASS no native POST or renderer retry during cancellation');
  await ask('POST');
  const [port, path] = (await readFile(join(data, 'DevToolsActivePort'), 'utf8')).trim().split(/\r?\n/);
  socket = new WebSocket('ws://127.0.0.1:' + port + path);
  await new Promise((ok, bad) => {
    socket.onopen = ok;
    socket.onerror = bad;
  });
  assert(transport.pid);
  process.kill(transport.pid, 'SIGKILL');
  await delay(900);
  assert.equal(writes.length, 3, 'MCP disconnected during authorization');
  console.log('PASS abrupt MCP exit did not release a write');
} finally {
  if (socket?.readyState === WebSocket.OPEN) {
    socket.send(JSON.stringify({ id: 1, method: 'Browser.close' }));
    await delay(650);
    socket.close();
  }
  await client.close().catch(() => {});
  await transport.close().catch(() => {});
  for (const s of [site, cdn]) {
    s.closeAllConnections();
    s.close();
  }
  await rm(profile, { recursive: true, force: true, maxRetries: 12, retryDelay: 250 });
}
