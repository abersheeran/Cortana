// Run with node test/shared-dynamic.mjs after compiling the browser MCP.
// Only a disposable profile, two loopback fixtures and a headless Chrome for Testing.
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { createServer } from 'node:http';
import { access, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { isAbsolute, join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';

assert.equal(process.platform, 'win32');
const chrome = process.env.TEST_CHROME;
assert(chrome && isAbsolute(chrome), 'Set TEST_CHROME to the absolute path of Chrome for Testing');
await access(chrome);
const profile = await mkdtemp(join(tmpdir(), 'cortana-test-js-'));
const data = join(profile, 'User Data');
await mkdir(data);
await writeFile(join(profile, 'dedicated.flag'), 'cortana-hidden-v1');
const session = randomUUID();
const errors = [];
const held = Promise.withResolvers();
const listen = async handler => {
  const server = createServer(handler);
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  return [server, 'http://127.0.0.1:' + server.address().port];
};
const [foreign, other] = await listen((req, res) => {
  errors.push('foreign');
  res.end();
});
let writes = 0,
  renders = 0,
  effects = 0;
const [site, origin] = await listen((req, res) => {
  if (req.method !== 'GET') {
    writes++;
    res.writeHead(405);
    return res.end();
  }
  const html = (body, extra = {}) => {
    res.writeHead(200, { 'Content-Type': 'text/html;charset=utf-8', 'Cache-Control': 'no-store', ...extra });
    res.end(body);
  };
  switch (req.url) {
    case '/':
      return html(
        '<main>loading</main><script>window.boot=true</script><script type="module" src="/bundle.js"></script>',
        { 'Set-Cookie': 'proof=' + session + '; HttpOnly; SameSite=Lax; Path=/' }
      );
    case '/bundle.js':
      res.writeHead(200, { 'Content-Type': 'text/javascript' });
      return res.end(
        [
          "if(!window.boot) throw Error('inline script missing');",
          "window.open('/popup');window.focus();alert('not allowed');window.print();",
          "fetch('/write',{method:'POST',body:'blocked'}).catch(()=>{});",
          "fetch('" + other + "/foreign').catch(()=>{});",
          "fetch('/bounce').catch(()=>{});",
          "const xhr=new XMLHttpRequest();xhr.open('GET','/data');",
          'xhr.onload=()=>{',
          "document.querySelector('main').innerHTML=xhr.responseText;",
          "let value; const input=document.querySelector('input');input.focus();",
          "input.addEventListener('input',e=>value=e.target.value);",
          "document.querySelector('button').onclick=async()=>{",
          "window.focus();window.open('/popup');if(value!=='abc')return;",
          "const msg=await fetch('/result').then(r=>r.text());",
          "history.pushState({},'', '/home#answer');",
          "document.querySelector('output').textContent=msg;",
          "setTimeout(()=>document.querySelector('output').append(' LATE_OK'),1100);",
          '};};xhr.send();',
        ].join('\n')
      );
    case '/data':
      assert.equal(req.headers.cookie, 'proof=' + session);
      renders++;
      return setTimeout(
        () =>
          html(
            '<input aria-label="query"><button>Compute</button><output></output><a target="_blank" href="/popup">new</a>'
          ),
        600
      );
    case '/result':
      assert.equal(req.headers.cookie, 'proof=' + session);
      effects++;
      return setTimeout(() => res.end('RESULT_OK'), 400);
    case '/bounce':
      res.writeHead(302, { Location: other + '/redirected' });
      return res.end();
    case '/route':
      return html(
        '<a href="/client">Router</a><p>start</p><script>document.querySelector("a").onclick=e=>{e.preventDefault(); history.pushState({}, "", "/client"); document.querySelector("p").textContent="ROUTED";}; window.onhashchange=()=>document.querySelector("p").textContent="HASH_OK";</script>'
      );
    case '/press':
      return html(`
        <button>Complete</button><button>Cancel</button><button>Remove</button>
        <button>Reinsert</button><button>Disable</button><button>Handle</button>
        <a href="/wrong">Retarget</a><output></output>
        <script>
          let events = [];
          for (const name of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) {
            document.addEventListener(name, event => {
              const el = event.target, label = el.textContent;
              if (name === 'pointerdown') events = [];
              if (label === 'Handle' && name === 'click' && event.detail === 0) {
                events.push('site');
              } else if (event.button !== 0 || event.detail !== (name.startsWith('pointer') ? 0 : 1)
                  || event.buttons !== Number(name.endsWith('down')) || !event.composed || !event.cancelable
                  || event.isTrusted || !(event.clientX > 0 && event.clientY > 0)
                  || (event instanceof PointerEvent && (event.pointerType !== 'mouse' || !event.isPrimary))) {
                events.push('BAD_EVENT');
              }
              events.push(name);
              document.querySelector('output').textContent = 'trace=' + events.join('/') + ';';
              if (label === 'Cancel' && name === 'pointerdown') event.preventDefault();
              if (label === 'Remove' && name === 'mousedown') el.remove();
              if (label === 'Reinsert' && name === 'mousedown') document.body.append(el);
              if (label === 'Disable' && name === 'pointerup') el.disabled = true;
              if (label === 'Retarget' && name === 'mouseup') el.target = '_blank';
              if (label === 'Handle' && name === 'mousedown') el.click();
            });
          }
        </script>`);
    case '/stale':
      return html(
        '<button onclick="fetch(\'/wrong\')">Safe</button><script>setTimeout(()=>document.querySelector("button").textContent="Changed",1600)</script>'
      );
    case '/locked':
      return html('<p>locked</p><script>document.body.textContent="unexpected"</script>', {
        'Content-Security-Policy': "script-src 'none'",
      });
    case '/trap':
      return html('<button onclick="location.href=\'/wrong\'">Go</button>');
    case '/hold':
      held.resolve();
      return;
    case '/favicon.ico':
      res.writeHead(204);
      return res.end();
    default:
      errors.push(req.url);
      res.writeHead(400);
      return res.end();
  }
});

const transport = new StdioClientTransport({
  command: process.execPath,
  args: [fileURLToPath(new URL('../dist/cli.js', import.meta.url)), '--shared-background'],
  env: { CORTANA_SHARED_PROFILE_DIR: profile, PLAYWRIGHT_MCP_EXECUTABLE_PATH: chrome },
  stderr: 'pipe',
});
transport.stderr.resume();
const client = new Client({ name: 'dynamic-regression', version: '1' });
const call = (name, args, signal) =>
  client.callTool({ name: 'browser_' + name, arguments: args }, undefined, { signal, timeout: 16000 });
const ok = async (name, args) => {
  const r = await call(name, args);
  const text = r.content[0].text;
  assert(!r.isError, text);
  return text;
};
const id = text => text.match(/Tab ID: (\w+)/)[1];
const ref = (text, role) =>
  text
    .split('\n')
    .find(line => line.startsWith('- ' + role + ' '))
    ?.match(/ref=(e\d+)/)?.[1];
const wait = async check => {
  for (let i = 0; i < 100; i++) {
    if (await check()) return;
    await delay(50);
  }
  assert.fail('timed out waiting for browser state');
};
let ws;
try {
  await client.connect(transport);
  const tabId = id(await ok('tabs', { action: 'new' }));
  const [port, path] = (await readFile(join(data, 'DevToolsActivePort'), 'utf8')).trim().split(/\r?\n/);
  ws = new WebSocket('ws://127.0.0.1:' + port + path);
  await new Promise((ok, bad) => {
    ws.onopen = ok;
    ws.onerror = bad;
  });
  let next = 0;
  const pending = new Map();
  const cmd = (method, params = {}, sessionId) =>
    new Promise((ok, bad) => {
      const n = ++next;
      pending.set(n, [ok, bad]);
      ws.send(JSON.stringify({ id: n, method, params, sessionId }));
    });
  const list = async () => (await cmd('Target.getTargets')).targetInfos;
  let original;
  const pages = new Set();
  ws.onmessage = ({ data }) => {
    const m = JSON.parse(data);
    if (m.id) {
      const [ok, bad] = pending.get(m.id);
      pending.delete(m.id);
      if (m.error) bad(m.error);
      else ok(m.result);
    }
    if (m.method === 'Target.targetCreated' && m.params.targetInfo.type === 'page')
      pages.add(m.params.targetInfo.targetId);
  };
  original = (await list()).find(t => t.type === 'page');
  assert.equal(original.url, 'about:blank');
  await cmd('Target.setDiscoverTargets', { discover: true });
  const observer = (await cmd('Target.attachToTarget', { targetId: original.targetId, flatten: true })).sessionId;
  const inspect = async expression =>
    (await cmd('Runtime.evaluate', { expression, returnByValue: true }, observer)).result.value;
  await inspect(
    'window.events=[]; for(const k of ["focus","blur","visibilitychange","pointermove","mousedown","keydown"]) window.addEventListener(k,()=>events.push(k),true);true'
  );
  const before = await inspect('[location.href,document.visibilityState,document.hasFocus()]');
  const count = async n => wait(async () => (await list()).filter(t => t.type === 'other').length === n);
  let view = await ok('navigate', { tabId, url: origin + '/' });
  assert.match(view, /headless JS/);
  assert(ref(view, 'textbox') && ref(view, 'button'), view);
  assert.equal(renders, 1);
  console.log('PASS inline and same-origin module, authenticated delayed XHR');
  view = await ok('type', { tabId, ref: ref(view, 'textbox'), text: 'abc' });
  view = await ok('click', { tabId, ref: ref(view, 'button') });
  assert.match(view, /RESULT_OK/);
  assert.match(view, /home#answer/);
  view = await ok('snapshot', { tabId, waitForText: 'LATE_OK' });
  assert.match(view, /LATE_OK/);
  assert.equal(effects, 1);
  console.log('PASS input, button, fetch, SPA and delayed text without repeating the action');
  const route = await ok('tabs', { action: 'new', url: origin + '/route' });
  const routed = await ok('click', { tabId: id(route), ref: ref(route, 'link') });
  assert.match(routed, /ROUTED/);
  assert.match(routed, /client/);
  const hash = await ok('navigate', { tabId: id(route), url: origin + '/client#panel' });
  assert.match(hash, /HASH_OK/);
  await ok('tabs', { action: 'close', tabId: id(route) });
  console.log('PASS SPA anchor and fragment navigation without a duplicate request');
  let press = await ok('tabs', { action: 'new', url: origin + '/press' });
  const buttonTab = id(press);
  for (const [label, expected] of [
    ['Complete', 'pointerdown/mousedown/pointerup/mouseup/click'],
    ['Cancel', 'pointerdown'],
    ['Remove', 'pointerdown/mousedown'],
    ['Reinsert', 'pointerdown/mousedown'],
    ['Disable', 'pointerdown/mousedown/pointerup'],
    ['Retarget', 'pointerdown/mousedown/pointerup/mouseup'],
    ['Handle', 'pointerdown/mousedown/site/click'],
  ]) {
    const row = press.split('\n').find(s => s.includes('"' + label + '" [ref='));
    assert(row, press);
    press = await ok('click', { tabId: buttonTab, ref: row.match(/ref=(e\d+)/)[1] });
    assert(press.includes('trace=' + expected + ';'), press);
    assert.equal(press.includes('No further click dispatched'), label !== 'Complete');
  }
  await ok('tabs', { action: 'close', tabId: buttonTab });
  console.log('PASS press order and cancellation, removal, reattachment, disable, retarget and nested click');
  const [stale, locked] = await Promise.all(
    ['/stale', '/locked'].map(path => ok('tabs', { action: 'new', url: origin + path }))
  );
  assert.match(stale, /Safe/);
  assert(!locked.includes('unexpected') && locked.includes('locked'));
  console.log('PASS existing server script restrictions retained');
  await delay(1800);
  assert((await call('click', { tabId: id(stale), ref: ref(stale, 'button') })).isError);
  await count(2);
  assert((await call('click', { tabId, ref: ref(view, 'link') })).isError);
  await count(1);
  assert.match(await ok('snapshot', { tabId: id(locked) }), /locked/);
  assert.equal(writes, 0);
  assert.deepEqual(errors, []);
  console.log(
    'PASS changed button rejected, popup link blocked, sibling preserved, no POST or cross-origin requests'
  );
  const trap = await ok('tabs', { action: 'new', url: origin + '/trap' });
  assert((await call('click', { tabId: id(trap), ref: ref(trap, 'button') })).isError);
  await count(1);
  const abort = new AbortController();
  const operation = call('tabs', { action: 'new', url: origin + '/hold' }, abort.signal).then(
    () => false,
    () => true
  );
  await Promise.race([held.promise, delay(4000)]);
  await count(2);
  abort.abort();
  assert(await operation);
  await count(1);
  console.log('PASS unauthorized page navigation denied, cancellation released only the new target');
  await ok('tabs', { action: 'close', tabId: id(locked) });
  await count(0);
  assert.deepEqual(await inspect('[location.href,document.visibilityState,document.hasFocus()]'), before);
  assert.deepEqual(await inspect('window.events'), []);
  assert.deepEqual([...pages], [original.targetId]);
  assert.deepEqual(errors, []);
  console.log('PASS no new visible page or original-tab focus/input events; all hidden targets cleaned');
} finally {
  ws?.close();
  await client.close();
  await transport.close();
  for (const s of [site, foreign]) {
    s.closeAllConnections();
    s.close();
  }
  await delay(300);
  await rm(profile, { recursive: true, force: true, maxRetries: 6, retryDelay: 200 });
}
