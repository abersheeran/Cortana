// Windows. Requires a compiled MCP, a local Chrome for Testing, no internet or profiles.
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { mkdtemp, mkdir, rm, writeFile, access } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { isAbsolute, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { externalAllowed, safeDestination, tunnelPair, NetworkGate, networkKey } from '../dist/network.js';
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
const pair = (a, b, active = true, to = ['198.19.1.23']) =>
  tunnelPair(new URL(a), new URL(b), ['198.18.1.20'], to, active);
const from = 'https://website.org',
  to = 'https://cdn.website.org';
assert(pair(from, to));
assert(!pair(from, to, false));
for (const url of [
  'http://cdn.website.org',
  'https://127.0.0.1',
  'https://198.19.1.23',
  'https://intra.local',
  'https://router.lan',
  'https://intra',
  'https://cdn.website.org:8443',
])
  assert(!pair(from, url));
for (const addresses of [[], ['198.18.0.1'], ['198.18.1.20'], ['198.18.1.9', '192.168.7.4'], ['198.18.1.9', '::1']])
  assert(!pair(from, to, true, addresses));
assert(!pair('http://website.org', to));
console.log(
  'PASS synthetic DNS eligibility requires both HTTPS hosts and local tunnel, rejects IPs, private and mixed replies'
);
{
  const tickets = new Map();
  const gate = new NetworkGate('tab', tickets, () => assert.fail('unexpected timeout'), 3000);
  const results = Promise.all([
    gate.ask(from, 'READ', 'https://metrics.website.org', 'Script'),
    gate.ask(from, 'READ', to, 'Image'),
    gate.ask(from, 'READ', 'https://tiles.website.org', 'Image'),
  ]);
  const first = (await gate.start(results.then(() => ({ content: [] }))))._meta[networkKey];
  assert(!('resourceType' in first), 'Older gateways only accept the original challenge shape');
  assert.deepEqual(first.destinations, ['https://metrics.website.org']);
  const second = (await tickets.get(first.token).respond('deny'))._meta[networkKey];
  assert.deepEqual(second.destinations, [to, 'https://tiles.website.org']);
  await tickets.get(second.token).respond('allow');
  assert.deepEqual(await results, [false, true, true]);
  assert.equal(tickets.size, 0);
  console.log('PASS analytics script can be denied separately from batched image origins');
}
{
  const tickets = new Map();
  const gate = new NetworkGate('tab', tickets, () => assert.fail('unexpected timeout'), 3000, true);
  const decision = gate.ask(from, 'READ', to, 'Script');
  const request = (await gate.start(decision.then(() => ({ content: [] }))))._meta[networkKey];
  assert.equal(request.resourceType, 'Script');
  await tickets.get(request.token).respond('allow');
  assert.equal(await decision, true);
  console.log('PASS resource types negotiated with updated gateways only');
}
const chrome = process.env.TEST_CHROME;
assert(chrome && isAbsolute(chrome), 'Set TEST_CHROME to the absolute path of Chrome for Testing');
await access(chrome);
const profile = await mkdtemp(join(tmpdir(), 'cortana-compat-'));
const data = join(profile, 'User Data');
await mkdir(data);
await writeFile(join(profile, 'dedicated.flag'), 'cortana-hidden-v1');
const listen = async handler => {
  const server = createServer(handler);
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  return [server, 'http://127.0.0.1:' + server.address().port];
};
let writes = 0;
let foreign = 0;
const [cdn, other] = await listen((req, res) => {
  foreign++;
  res.end('unreadable');
});
const [site, origin] = await listen(async (req, res) => {
  if (req.method !== 'GET') {
    writes++;
    res.writeHead(405);
    res.end();
    return;
  }
  const method = req.url.slice(1);
  if (
    method === 'go' ||
    method === 'second' ||
    method === 'offsite' ||
    method === 'cycle' ||
    method === 'credentials'
  ) {
    const location = {
      go: '/second',
      second: '/article',
      offsite: other + '/forbidden',
      cycle: '/cycle',
      credentials: origin.replace('://', '://user@') + '/forbidden',
    }[method];
    res.writeHead(method === 'go' ? 308 : 302, { Location: location });
    return res.end();
  }
  if (method === 'article' || method === 'attachment' || method === 'forbidden') {
    if (method === 'forbidden') foreign++;
    res.writeHead(200, {
      'Content-Type': 'text/html; charset=utf-8',
      'Content-Disposition':
        method === 'attachment' ? 'attachment; filename="test.html"' : 'inline; filename="article.html"',
    });
    const workers =
      '<script>for(const path of ["/worker.js",URL.createObjectURL(new Blob(["postMessage(1)"],{type:"text/javascript"}))]){const worker=new Worker(path);worker.onmessage=()=>fetch("/forbidden");worker.onerror=e=>e.preventDefault()}</script>';
    return res.end(
      workers +
        '<title>fixture</title><p id="status">Waiting</p>' +
        '<iframe src="' +
        other +
        '/frame"></iframe><iframe src="/forbidden"></iframe>' +
        '<script>window.focus();window.open("/forbidden");document.querySelector("#status").textContent=innerWidth+"x"+innerHeight+" focus="+document.hasFocus()</script>' +
        '<div>' +
        'A'.repeat(7500) +
        'END_MARKER</div>' +
        Array.from({ length: 160 }, (_, i) => '<button>Button ' + i + '</button>').join('')
    );
  }
  foreign++;
  res.writeHead(404);
  res.end();
});
const transport = new StdioClientTransport({
  command: process.execPath,
  args: [fileURLToPath(new URL('../dist/cli.js', import.meta.url)), '--shared-background'],
  env: { CORTANA_SHARED_PROFILE_DIR: profile, PLAYWRIGHT_MCP_EXECUTABLE_PATH: chrome },
  stderr: 'pipe',
});
transport.stderr.resume();
const client = new Client({ name: 'compatibility-fixture', version: '1' });
const key = 'cortana.local/network';
const call = (name, args, meta) =>
  client.callTool(
    { name: 'browser_' + name, arguments: args, ...(meta ? { _meta: { [key]: meta } } : {}) },
    undefined,
    { timeout: 16000 }
  );
const close = async q => assert(!(await call('tabs', { action: 'close', tabId: q.tab })).isError);
try {
  await client.connect(transport);
  const article = await call('tabs', { action: 'new', url: origin + '/go' }, { start: true });
  const text = article.content[0]?.text || '';
  assert(!article.isError && !article._meta, text.slice(0, 180));
  assert(text.includes('Page URL: ' + origin + '/article'));
  assert(text.includes('1280x800 focus=false'), text.slice(0, 300));
  assert(text.includes('next textOffset=6000') && text.includes('next refOffset=120'));
  assert(!text.includes('END_MARKER') && !text.includes('Button 159'));
  const tabId = text.match(/Tab ID: (\w+)/)[1];
  const part = (await call('snapshot', { tabId, textOffset: 6000, refOffset: 120 }, { start: true })).content[0].text;
  assert(part.includes('END_MARKER') && part.includes('Button 159'));
  assert.equal(foreign, 0);
  console.log(
    'PASS bounded same-origin GET redirects, inline HTML, 1280x800 no focus, iframe and worker requests blocked, snapshot pagination'
  );
  for (const path of ['/cycle', '/credentials', '/offsite', '/attachment']) {
    const denied = await call('tabs', { action: 'new', url: origin + path }, { start: true });
    assert.equal(denied.isError, true, path);
  }
  assert.equal(foreign, 0);
  assert(!(await call('snapshot', { tabId })).isError);
  await close({ tab: tabId });
  console.log('PASS blocked redirect loop, credentials, foreign redirect and attachment without losing sibling');
  assert.equal(writes, 0);
} finally {
  await client.close().catch(() => {});
  await transport.close().catch(() => {});
  for (const s of [site, cdn]) {
    s.closeAllConnections();
    s.close();
  }
  await rm(profile, { recursive: true, force: true, maxRetries: 12, retryDelay: 250 });
}
