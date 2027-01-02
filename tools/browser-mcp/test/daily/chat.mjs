// All three servers, the model, site and socket, are local to this disposable fixture.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdir, mkdtemp, readdir, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';
import { bundle, fixture, path, wait } from './raw.mjs';

// Use the ws server already bundled in the pinned Playwright dependency.
const { wsServer: SocketServer } = createRequire(import.meta.url)('playwright-core/lib/utilsBundle');
const socket = new SocketServer({ host: '127.0.0.1', port: 0, path: '/updates' });
await once(socket, 'listening');
const message = '你好，离线测试 <b>plain text</b> 🎮';
const deliveries = [];
let connections = 0,
  loads = 0,
  approved = false,
  peer;
socket.on('connection', client => {
  connections++;
  peer = client;
  client.on('message', data => {
    deliveries.push({ text: data.toString(), approved });
    client.send('DELIVERED');
  });
  client.send('CHAT_READY');
});

// A pre-existing, stateful chat app. The frame and beforeunload handler would
// prevent a protected reload. The send control appears only after an input event.
function chatApp(port) {
  const state = (window.probe = { clicks: 0, edits: [], events: [], presses: [], unloads: 0 });
  const editor = document.querySelector('[contenteditable]');
  for (const kind of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) {
    document.addEventListener(
      kind,
      event => {
        state.presses.push([event.target.textContent, event.type, event.buttons, event.isTrusted]);
      },
      true
    );
  }
  // A delegated press opens the conversation. A click alone does nothing.
  document.addEventListener('mousedown', event => {
    if (!event.target.closest('a') || event.button !== 0 || event.buttons !== 1) return;
    event.preventDefault();
    document.querySelector('h1').textContent = 'Local chat · Saved conversation';
    window.focus();
    editor.focus();
    window.open('/unexpected-popup', '_blank');
  });
  const ws = new WebSocket('ws://127.0.0.1:' + port + '/updates');
  ws.onmessage = event => (document.querySelector('output').textContent = event.data);
  window.addEventListener('beforeunload', () => state.unloads++);
  editor.addEventListener('beforeinput', event => state.edits.push([event.type, editor.innerText]));
  editor.addEventListener('input', event => {
    state.edits.push([event.type, editor.innerText]);
    window.focus();
    editor.focus();
    window.open('/unexpected-popup', '_blank');
    window.alert('blocked');
    const button = document.createElement('button');
    button.type = 'button';
    button.setAttribute('aria-label', 'Send');
    button.textContent = 'Send';
    button.onclick = () => {
      state.clicks++;
      window.focus();
      editor.focus();
      window.open('/unexpected-popup', '_blank');
      ws.send(editor.innerText);
    };
    document.querySelector('footer').replaceChildren(button);
  });
}

const site = (req, res, auth) => {
  if (!auth || req.method !== 'GET' || req.url !== '/chat') {
    res.writeHead(404);
    return res.end();
  }
  loads++;
  res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-store' });
  res.end(`<!doctype html><title>Local chat</title><header><h1>Local chat</h1></header>
    <a href="#saved">Saved</a><input type="search" aria-label="Search"><output></output>
    <div contenteditable="true" role="textbox" aria-label="Message" style="min-height:32px"></div><footer></footer>
    <iframe srcdoc="<button>FRAME_ONLY</button>"></iframe>
    <script>(${chatApp.toString()})(${socket.address().port})</script>`);
};

const response = content => ({ role: 'assistant', content });
const tool = (name, args, id) => ({
  role: 'assistant',
  tool_calls: [{ index: 0, id, type: 'function', function: { name, arguments: JSON.stringify(args) } }],
});

async function runBackend(f, readChat, checkTabs) {
  const profile = await mkdtemp(join(path, 'temp', 'chat-test-'));
  const app = join(profile, 'app');
  const task = 'Use the explicitly shared tab at ' + f.origin + ' to test the local chat fixture.';
  const turns = ['Edit the draft, then ask to send.', 'I now want the saved draft sent. Ask again.'];
  let turn = 0,
    delegated = false,
    step = 0,
    failure,
    tabId;
  const cards = [];
  function model(q) {
    const names = (q.tools ?? []).map(t => t.function.name);
    const latest = String(q.messages.filter(x => x.role === 'tool').at(-1)?.content ?? '');
    assert.doesNotMatch(latest, /FRAME_ONLY|SIBLING_ONLY|cortana\.local\/network/);
    if (names.includes('subagent')) {
      if (!delegated) {
        delegated = true;
        return tool(
          'subagent',
          {
            tasks: [{ label: 'Local chat', prompt: task + ' ' + turns[turn], browser_mode: 'shared' }],
          },
          'child_' + turn
        );
      }
      assert.match(latest, /completed/);
      const expected = turn === 0 ? 'send-declined' : 'chat-tested';
      assert(latest.includes(expected), latest);
      return response(expected);
    }
    if (!names.includes('mcp_call')) return response('{}');
    const op = (name, args = {}) =>
      tool('mcp_call', { name: 'web__browser_' + name, arguments: { tabId, ...args } }, 'chat_' + turn + '_' + step);
    const ref = label => {
      const row = latest.split('\n').find(line => line.includes(label) && line.includes('[ref='));
      assert(row, 'Missing ' + label + ' reference at step ' + step + ' in ' + latest.slice(0, 300));
      return row.match(/\[ref=(e\d+)\]/)[1];
    };
    console.log('Chat turn', turn, 'step', step);
    switch (step++) {
      case 0:
        return tool('mcp_search', { server: 'web' }, 'search_' + turn);
      case 1:
        assert.match(latest, /browser_tabs/);
        return op('tabs', { action: 'new', profile: 'chrome', existing: true, url: f.origin });
      case 2:
        assert.match(latest, /CHAT_READY/);
        tabId = latest.match(/Tab ID: (\w+)/)[1];
        return op('snapshot');
      case 3:
        assert.notEqual(ref('Search'), ref('Message'));
        if (turn === 1) return op('click', { ref: ref('Send') });
        assert.doesNotMatch(latest, /Saved conversation/);
        return op('click', { ref: ref('Saved') });
      case 4:
        if (turn === 1) {
          assert.doesNotMatch(latest, /LiveActionDenied|Unavailable/);
          return response('chat-tested');
        }
        assert.match(latest, /Saved conversation/);
        assert.match(latest, /No further click dispatched/);
        return op('type', { ref: ref('Message'), text: message });
      case 5:
        return op('click', { ref: ref('Send') });
      case 6:
        assert.match(latest, /LiveActionDenied/);
        assert.deepEqual(deliveries, []);
        return response('send-declined');
      default:
        assert.fail('Unexpected chat action');
    }
  }
  const host = createServer(async (req, res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    const q = JSON.parse(body);
    let delta;
    try {
      delta = model(q);
    } catch (error) {
      failure ??= error;
      delta = response('fixture failed');
    }
    const info = { id: 'fixture', model: q.model, created: Math.floor(Date.now() / 1000) };
    const finish_reason = delta.tool_calls ? 'tool_calls' : 'stop';
    if (q.stream) {
      res.writeHead(200, { 'Content-Type': 'text/event-stream' });
      for (const choice of [
        { delta, finish_reason: null },
        { delta: {}, finish_reason },
      ]) {
        const frame = { ...info, object: 'chat.completion.chunk', choices: [{ index: 0, ...choice }] };
        res.write('data: ' + JSON.stringify(frame) + '\n\n');
      }
      res.end('data: [DONE]\n\n');
    } else {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(
        JSON.stringify({ ...info, object: 'chat.completion', choices: [{ index: 0, message: delta, finish_reason }] })
      );
    }
  });
  let backend, timer, exit;
  try {
    await mkdir(app);
    host.listen(0, '127.0.0.1');
    await once(host, 'listening');
    const cfg = join(app, 'config.toml');
    const j = JSON.stringify;
    await writeFile(
      cfg,
      `bypass=true
[model]
name="offline-test"
api_key="local"
base_url="http://127.0.0.1:${host.address().port}/v1"
[sleep]
idle_minutes=0
[files]
enabled=false
[mcp.servers.web]
command=${j(process.execPath)}
args=${j([join(bundle, 'dist', 'cli.js'), '--shared-background'])}
sites=true
env={CORTANA_SHARED_PROFILE_DIR=${j(profile)}, PLAYWRIGHT_MCP_EXECUTABLE_PATH=${j(process.env.TEST_CHROME)}}
`
    );
    const env = Object.fromEntries(
      Object.entries(process.env).filter(([k]) =>
        /^(Path|TEMP|TMP|SystemRoot|WINDIR|LOCALAPPDATA|PROGRAMDATA|SystemDrive|ProgramFiles|COMSPEC|APPDATA)$/i.test(
          k
        )
      )
    );
    backend = spawn(process.env.TEST_RELEASE, ['--config', cfg, 'desktop'], {
      cwd: app,
      env: { ...env, HOME: app, USERPROFILE: app },
      stdio: 'pipe',
      windowsHide: true,
    });
    backend.stderr.resume();
    backend.stdin.on('error', () => {});
    exit = once(backend, 'exit');
    timer = setTimeout(() => backend.kill(), 50000);
    const send = (id, method, params) => backend.stdin.write(j({ id, method, params }) + '\n');
    const request = () => send(1 + turn, 'send', { message_id: 'chat-' + turn, text: task + ' ' + turns[turn] });
    for await (const line of createInterface({ input: backend.stdout })) {
      if (failure) throw failure;
      const frame = JSON.parse(line);
      if (frame.event === 'ready') {
        assert(frame.features.mcp && frame.features.bypass);
        request();
      }
      if (frame.event === 'prompt') {
        const index = cards.length;
        const target = ['Saved', 'Message', 'Send', 'Send'][index];
        assert(target, 'Unexpected additional approval');
        assert.deepEqual(
          frame.buttons.flat().map(t => t.data),
          ['allow', 'deny']
        );
        assert.match(frame.html, /原页操作确认/);
        assert.match(frame.html, /WebSocket/);
        assert.match(frame.html, /Local chat/);
        assert(frame.html.includes(new URL(f.origin).host));
        assert(frame.html.includes(target), frame.html);
        if (index === 1) assert(frame.html.includes('离线测试') && !frame.html.includes('<b>plain text</b>'));
        else assert(!frame.html.includes('离线测试'), 'click approvals should not copy draft text');
        assert(!cards.includes(frame.prompt_id));
        cards.push(frame.prompt_id);
        await delay(150);
        const state = await readChat();
        assert.deepEqual(
          state.edits,
          index < 2
            ? []
            : [
                ['beforeinput', ''],
                ['input', message],
              ]
        );
        assert.equal(state.text, index < 2 ? '' : message);
        assert.deepEqual(state.presses, index === 0 ? [] : selectionPress);
        assert.equal(state.clicks, 0);
        assert.deepEqual(deliveries, []);
        await checkTabs();
        approved = index === 3;
        const answer = { prompt_id: frame.prompt_id, button: index === 2 ? 'deny' : 'allow' };
        console.log('Chat decision', target, answer.button);
        send(10 + index, 'answer', answer);
      }
      if (frame.event === 'turn_finished' && frame.turn === 'chat-' + turn) {
        assert(!frame.error && !frame.cancelled);
        assert.equal(frame.text, turn === 0 ? 'send-declined' : 'chat-tested');
        assert.equal(step, turn === 0 ? 7 : 5);
        assert.equal(cards.length, turn === 0 ? 3 : 4);
        if (++turn === 2) break;
        // A denied action cannot be retried by the agent. Only a fresh owner
        // message on this same conversation authorizes another request.
        assert.deepEqual(deliveries, []);
        assert.equal((await readChat()).clicks, 0);
        delegated = false;
        step = 0;
        tabId = undefined;
        request();
      }
    }
    if (failure) throw failure;
    assert.equal(turn, 2, 'Incomplete chat approval sequence at step ' + step);
    assert.deepEqual(await readdir(join(app, 'subagent-work')), []);
  } finally {
    clearTimeout(timer);
    if (backend) {
      backend.stdin.end();
      await Promise.race([exit, delay(3500)]);
      if (backend.exitCode === null && !backend.signalCode) {
        backend.kill();
        await exit;
      }
    }
    host.closeAllConnections();
    host.close();
    await rm(profile, { recursive: true, force: true, maxRetries: 8, retryDelay: 150 });
  }
}

const selectionPress = [
  ['Saved', 'pointerdown', 1, false],
  ['Saved', 'mousedown', 1, false],
];
let f;
try {
  f = await fixture('chrome-bridge/extension', site);
  const { ctx, sw, page } = f;
  await f.authorize();
  const tabs = () =>
    sw.evaluate(async () => (await chrome.tabs.query({})).map(t => [t.id, t.active, t.groupId, t.url]));
  const sibling = (await tabs())[0][0];
  const url = f.origin + '/chat#local-peer';
  const selected = await sw.evaluate(async url => (await chrome.tabs.create({ url, active: true })).id, url);
  await wait(() =>
    sw.evaluate(
      async (id, expected) => {
        const tab = await chrome.tabs.get(id);
        return tab.status === 'complete' && tab.url === expected;
      },
      selected,
      url
    )
  );
  const chat = await ctx.attach((await ctx.pages()).find(t => t.url === url).targetId);
  await wait(() => chat.evaluate(() => document.querySelector('output')?.textContent === 'CHAT_READY'));
  const panel = await ctx.newPage();
  try {
    await panel.capture('chat-options.png');
    await panel.locator('#live').click();
    await wait(() => panel.evaluate(() => !document.querySelector('#release').hidden));
    await panel.capture('chat-authorized.png');
  } finally {
    await panel.close();
  }
  // The fixture owner switches away before Cortana attaches. The original
  // connection, sibling document, focus and input state must survive the run.
  await sw.evaluate(async id => {
    await chrome.tabs.update(id, { active: true });
    return true;
  }, sibling);
  await wait(() => page.evaluate(() => document.visibilityState === 'visible'));
  await wait(() => chat.evaluate(() => document.visibilityState === 'hidden'));
  const before = await tabs();
  assert.equal(before.length, 2);
  assert(before.some(([id, active]) => id === selected && !active));
  const other = () => page.evaluate(() => [document.getElementById('old').value, document.hasFocus(), window.events]);
  await page.evaluate(() => {
    document.getElementById('old').value = 'SIBLING_ONLY';
    document.body.append('SIBLING_ONLY');
    window.events = [];
    return true;
  });
  const initial = await other();
  await chat.evaluate(() => {
    for (const k of ['focus', 'blur', 'visibilitychange', 'pointermove', 'keydown'])
      addEventListener(k, () => window.probe.events.push(k), true);
    return true;
  });
  const readChat = () =>
    chat.evaluate(() => ({
      ...window.probe,
      text: document.querySelector('[contenteditable]').innerText,
      search: document.querySelector('input[type="search"]').value,
      htmlInserted: !!document.querySelector('[contenteditable] b'),
      status: document.querySelector('output').textContent,
      focused: document.hasFocus(),
    }));
  async function checkTabs() {
    assert.deepEqual(await tabs(), before);
    assert.deepEqual(await other(), initial);
    const state = await readChat();
    assert.equal(state.focused, false);
    assert.deepEqual(state.events, []);
    assert.equal(state.unloads, 0);
    assert.equal(state.htmlInserted, false);
    assert.equal(state.search, '');
    assert.equal(loads, 1);
    assert.equal(connections, 1);
    assert.equal(socket.clients.size, 1);
    assert.equal(f.writes.length, 0);
  }
  await runBackend(f, readChat, checkTabs);
  await wait(async () => (await readChat()).status === 'DELIVERED');
  assert.deepEqual(deliveries, [{ text: message, approved: true }]);
  assert.equal((await readChat()).clicks, 1);
  assert.deepEqual((await readChat()).presses, [
    ...selectionPress,
    ['Send', 'pointerdown', 1, false],
    ['Send', 'mousedown', 1, false],
    ['Send', 'pointerup', 0, false],
    ['Send', 'mouseup', 0, false],
    ['Send', 'click', 0, false],
  ]);
  peer.send('STILL_CONNECTED');
  await wait(async () => (await readChat()).status === 'STILL_CONNECTED');
  await checkTabs();
  assert.deepEqual(deliveries, [{ text: message, approved: true }]);
  console.log(
    'PASS live chat on the original document with iframe and beforeunload, rich text and the same WebSocket'
  );
  console.log(
    'PASS Rust bypass still asks before editing and each click, denied send delivered zero, approved send exactly once'
  );
  console.log('PASS chat cleanup preserved the sibling, focus, original tab and working socket');
  console.log('PASS approved delegated mousedown opened a chat, no native navigation or duplicate activation');
} finally {
  for (const client of socket.clients) client.terminate();
  socket.close();
  await f?.finish();
}
