// Two same-origin tabs. Only the fixture owner selects a page in this
// disposable browser. The client receives neither native tab ID.
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { join } from 'node:path';
import { fixture, bundle, mod, wait } from './raw.mjs';
const { Client } = await mod('@modelcontextprotocol/sdk/dist/esm/client/index.js');
const { StdioClientTransport } = await mod('@modelcontextprotocol/sdk/dist/esm/client/stdio.js');
const f = await fixture('chrome-bridge/extension', (req, res) => {
  res.writeHead(200, { 'Content-Type': 'text/html' });
  if (req.url === '/review') {
    return res.end('<button type="button" onclick="fetch(\'/save\',{method:\'POST\'}).catch(()=>{})">Save</button>');
  }
  if (req.url === '/live') {
    return res.end(`<!doctype html><title>Demo chat</title>
      <header><h1>Alice</h1></header><input type=search placeholder=Search>
      <div role=option data-peer-id="2">Bob</div>
      <div contenteditable="plaintext-only" aria-label=Draft>Unsent</div>
      <button type=button title="Send" id="send">Send</button>
      <div contenteditable=true aria-readonly=true>Noneditable</div>
      <input autocomplete="one-time-code" aria-label=Secret>
      <iframe srcdoc="<p>FRAME_PRIVATE</p>"></iframe>
      <script>
        window.submissions = 0;
        window.focusBefore = window.focus;
        window.editFocusBefore = HTMLElement.prototype.focus;
        document.querySelector('#send').onclick = () => window.submissions++;
        document.querySelector('[role=option]').onclick = () => {
          document.querySelector('h1').textContent = 'Bob';
          history.pushState({}, '', '#bob');
        };
      </script>`);
  }
  res.end('<title>Other page</title><p>NOT_SHARED</p><input id="other">');
});
const { ctx, sw, page, origin } = f;
const transport = new StdioClientTransport({
  command: process.execPath,
  args: [join(bundle, 'dist/cli.js'), '--shared-background'],
  env: { CORTANA_SHARED_PROFILE_DIR: f.folder, PLAYWRIGHT_MCP_EXECUTABLE_PATH: process.env.TEST_CHROME },
  stderr: 'pipe',
});
transport.stderr.resume();
const client = new Client({ name: 'existing-tab', version: '1' });
const key = 'cortana.local/network';
const call = (name, args, meta = { start: true, typedReads: true, groupKey: 'a'.repeat(16) }) =>
  client.callTool({ name: 'browser_' + name, arguments: args, _meta: { [key]: meta } }, undefined, {
    timeout: 15000,
  });
const request = { action: 'new', profile: 'chrome', existing: true, url: origin };
const claim = (more = {}, task = 'a') =>
  call(
    'tabs',
    { ...request, ...more },
    {
      start: true,
      typedReads: true,
      standingTab: true,
      groupKey: task.repeat(16),
    }
  );
const reply = (q, answer = 'allow') => call('tabs', { action: 'list' }, { tab: q.tab, token: q.token, answer });
const tabs = () =>
  sw.evaluate(async () => (await chrome.tabs.query({})).map(t => [t.id, t.active, t.groupId, t.url]));
const select = async id =>
  sw.evaluate(async id => {
    await chrome.tabs.update(id, { active: true });
    return true;
  }, id);
const rejected = async r => assert.equal((await r).isError, true);
async function popupClick(id) {
  const pop = await ctx.newPage();
  try {
    assert(
      await pop.evaluate(id => !document.querySelector('#share').hidden && !document.getElementById(id).hidden, id)
    );
    await pop.locator('#' + id).click();
    await wait(() => pop.evaluate(id => document.getElementById(id).hidden, id));
    if (id === 'read') {
      assert.doesNotMatch(await pop.locator('#shareNote').textContent(), /5\s*分钟|仅限本次/);
      await pop.capture('selected.png');
    }
  } finally {
    await pop.close();
  }
}
async function reserve(method = 'SELECTED_READ', task = 'a') {
  const result = await claim({}, task);
  assert(!result.isError, JSON.stringify(result));
  const q = result._meta?.[key];
  assert.equal(q?.method, method);
  assert.deepEqual(q.destinations, [origin]);
  assert.equal(q.page, origin);
  assert(!JSON.stringify(result).includes('/login'));
  assert.deepEqual(result.content, []);
  return q;
}
const release = async q => assert(!(await call('tabs', { action: 'close', tabId: q.tab })).isError);
try {
  await client.connect(transport);
  await f.authorize();
  const first = (await tabs())[0][0];
  const other = await sw.evaluate(
    async url => (await chrome.tabs.create({ active: false, url })).id,
    origin + '/another'
  );
  await wait(() => sw.evaluate(async id => (await chrome.tabs.get(id)).status === 'complete', other));
  const sibling = await ctx.attach((await ctx.pages()).find(t => t.url === origin + '/another').targetId);
  await page.evaluate(() => {
    document.getElementById('old').value = 'unsaved';
    const p = document.createElement('p');
    p.textContent = 'SHARED_ONLY';
    document.body.append(p);
    window.marker = 42;
  });
  const missingGrant = await claim();
  assert(missingGrant.isError && missingGrant.content[0].text.includes('NO_GRANT'));
  await popupClick('read');
  // Advance only the disposable worker's clock beyond the former deadline.
  await sw.evaluate(() => {
    const now = Date.now;
    Date.now = () => now() + 60 * 60 * 1000;
    return true;
  });
  await rejected(call('tabs', request, { start: true, groupKey: 'a'.repeat(16) }));
  await rejected(call('tabs', request, { start: true, typedReads: true, groupKey: 'a'.repeat(16) }));
  await rejected(call('tabs', { ...request, standingTab: true }, { start: true, typedReads: true }));
  await rejected(claim({ url: 'https://wrong.example' }));
  await rejected(claim({ tabId: String(first) }));
  await rejected(claim({ groupTitle: 'forged' }));
  await rejected(claim({ url: origin + '/another' }));
  await rejected(claim({ profile: 'dedicated' }));
  await select(other);
  const otherPanel = await ctx.newPage();
  try {
    assert(
      await otherPanel.evaluate(
        () =>
          document.querySelector('#read').hidden &&
          document.querySelector('#control').hidden &&
          document.querySelector('#release').hidden
      ),
      'a same-origin sibling must not share, replace or revoke the selected tab'
    );
  } finally {
    await otherPanel.close();
  }
  const before = await tabs();
  await sibling.evaluate(() => {
    window.events = [];
    for (const k of ['focus', 'blur', 'visibilitychange', 'input', 'pointermove', 'keydown'])
      addEventListener(k, () => events.push(k), true);
    return true;
  });
  const q = await reserve();
  const busy = await claim();
  assert(busy.isError && busy.content[0].text.includes('BUSY'));
  await rejected(claim({}, 'b'));
  await rejected(reply({ ...q, tab: 't' + 'b'.repeat(32) }));
  const result = await reply(q);
  assert(!result.isError, JSON.stringify(result));
  const snapshot = result.content[0].text;
  assert(snapshot.includes('SHARED_ONLY') && snapshot.includes('Read-only') && !snapshot.includes('NOT_SHARED'));
  assert.deepEqual(await tabs(), before);
  assert.deepEqual(await page.evaluate(() => [window.marker, document.getElementById('old').value]), [42, 'unsaved']);
  await rejected(reply(q));
  await rejected(claim({}, 'b'));
  await release(q);
  await rejected(call('snapshot', { tabId: q.tab }));
  await page.evaluate(() => {
    history.pushState({}, '', '/next');
    return true;
  });
  await wait(() => sw.evaluate(async id => (await chrome.tabs.get(id)).url.endsWith('/next'), first));
  const next = await reserve('SELECTED_READ', 'b');
  assert.notEqual(next.tab, q.tab);
  await rejected(reply(q));
  const reused = await reply(next);
  assert(
    !reused.isError && reused.content[0].text.includes('SHARED_ONLY') && reused.content[0].text.includes('/next')
  );
  await rejected(call('snapshot', { tabId: q.tab }));
  await rejected(
    call('type', { tabId: next.tab, ref: reused.content[0].text.match(/ref=(e\d+)/)[1], text: 'must-not-run' })
  );
  await page.evaluate(() => {
    history.replaceState({}, '', '/login');
    return true;
  });
  await wait(() => sw.evaluate(async id => (await chrome.tabs.get(id)).url.endsWith('/login'), first));
  assert.equal(await page.evaluate(() => document.getElementById('old').value), 'unsaved');
  assert.deepEqual(await tabs(), before);
  assert.deepEqual(await sibling.evaluate(() => events), []);
  console.log(
    'PASS explicit share binds original tab after switching, no reload or input, concurrent claim and write blocked'
  );
  console.log(
    'PASS one selection survives a simulated hour, task release and same-origin navigation with a fresh handle'
  );

  await select(first);
  const denied = await reserve();
  await rejected(reply(denied, 'deny'));
  await rejected(reply(denied));
  assert.equal(await page.evaluate(() => window.marker), 42);
  const revoked = await reserve();
  await popupClick('release');
  await rejected(reply(revoked));
  await rejected(claim());
  await popupClick('read');
  const read = await reserve();
  assert(!(await reply(read)).isError);
  await popupClick('release');
  await rejected(call('snapshot', { tabId: read.tab }));
  await rejected(claim());
  await popupClick('read');
  const closed = await reserve();
  assert(!(await reply(closed)).isError);
  await select(other);
  await release(closed);
  assert.deepEqual(await tabs(), before);
  assert.equal(await page.evaluate(() => window.marker), 42);
  assert.equal(f.writes.length, 0);
  console.log('PASS denial, late answer, active revocation and close preserve the original inactive tab');

  await select(first);
  await popupClick('release');
  await popupClick('control');
  const stale = await reserve('SELECTED_CONTROL');
  await page.evaluate(() => {
    history.pushState({}, '', '/changed');
    return true;
  });
  await wait(() => sw.evaluate(async id => (await chrome.tabs.get(id)).url.endsWith('/changed'), first));
  await rejected(reply(stale));
  assert.equal(await page.evaluate(() => window.marker), 42);
  await popupClick('release');
  await rejected(claim());
  await page.evaluate(() => {
    window.onbeforeunload = () => true;
    return true;
  });
  await popupClick('control');
  const guarded = await reply(await reserve('SELECTED_CONTROL'));
  assert(guarded.isError && guarded.content[0].text.includes('BEFORE_UNLOAD'), JSON.stringify(guarded));
  assert.equal(await page.evaluate(() => window.marker), 42);
  await page.evaluate(() => {
    window.onbeforeunload = null;
    return true;
  });
  console.log('PASS beforeunload prevents interactive reload without triggering a dialog');
  await popupClick('release');

  async function visit(url) {
    await page.call('Page.navigate', { url });
    await wait(() =>
      sw.evaluate(
        async (id, url) => {
          const t = await chrome.tabs.get(id);
          return t.url === url && t.status === 'complete';
        },
        first,
        url
      )
    );
  }
  await visit(origin + '/live');
  await popupClick('control');
  const nested = await reply(await reserve('SELECTED_CONTROL'));
  assert(nested.isError && nested.content[0].text.includes('CHILD_FRAMES'), JSON.stringify(nested));
  await popupClick('release');
  await popupClick('live');
  const meta = { start: true, typedReads: true, standingTab: true, liveActions: true, groupKey: 'd'.repeat(16) };
  const old = await claim();
  assert(old.isError && old.content[0].text.includes('LEGACY_CLIENT'));
  const open = await call('tabs', request, meta);
  const live = open._meta?.[key];
  assert.equal(live?.method, 'SELECTED_LIVE', JSON.stringify(open));
  const attached = await reply(live);
  assert(!attached.isError);
  const handle = { tabId: live.tab };
  const snap = async () => {
    const r = await call('snapshot', handle);
    assert(!r.isError, JSON.stringify(r));
    assert.doesNotMatch(r.content[0].text, /FRAME_PRIVATE|Secret/);
    return r.content[0].text;
  };
  async function prepare(label, text) {
    const row = (await snap()).split('\n').find(s => s.includes(label) && s.includes('ref='));
    const ref = row?.match(/ref=(e\d+)/)?.[1];
    assert(ref, 'expected fresh ref for ' + label);
    const op = text === undefined ? 'click' : 'type';
    const args = { ...handle, ref, ...(op === 'type' ? { text } : {}) };
    const r = await call(op, args, meta);
    const ticket = r._meta?.[key];
    assert.equal(ticket?.method, op === 'click' ? 'LIVE_CLICK' : 'LIVE_TYPE', JSON.stringify(r));
    assert(!JSON.stringify(ticket).includes('Unsent'));
    return ticket;
  }
  await rejected(call('navigate', { ...handle, url: origin + '/another' }, meta));
  const search = await prepare('Search', 'Bob');
  assert.equal(await page.evaluate(() => document.querySelector('input').value), '');
  assert(!(await reply(search)).isError);
  assert.equal(await page.evaluate(() => document.querySelector('input').value), 'Bob');
  await rejected(reply(search));
  const peer = await prepare('Bob');
  assert(!(await reply(peer)).isError);
  assert.equal(await page.evaluate(() => location.hash), '#bob');
  const multiline = await prepare('Draft', 'first line\n<b>second line</b>');
  assert(!(await reply(multiline)).isError);
  assert.deepEqual(
    await page.evaluate(() => [
      document.querySelector('[aria-label=Draft]').innerText,
      !!document.querySelector('[aria-label=Draft] b'),
    ]),
    ['first line\n<b>second line</b>', false]
  );
  const draft = await prepare('Send');
  await page.evaluate(() => {
    document.querySelector('[aria-label=Draft]').innerText = 'Someone edited this';
    return true;
  });
  const changed = await reply(draft);
  assert(changed.isError && changed.content[0].text.includes('STALE_TARGET'), JSON.stringify(changed));
  await rejected(reply(draft));
  const changedPeer = await prepare('Send');
  await page.evaluate(() => {
    document.querySelector('h1').textContent = 'Carol';
    return true;
  });
  await rejected(reply(changedPeer));
  const changedButton = await prepare('Send');
  await page.evaluate(() => {
    const old = document.querySelector('#send');
    const next = old.cloneNode(true);
    next.onclick = old.onclick;
    old.replaceWith(next);
    return true;
  });
  await rejected(reply(changedButton));
  const late = await prepare('Send');
  await popupClick('release');
  await rejected(reply(late));
  assert.deepEqual(
    await page.evaluate(() => [
      window.submissions,
      window.focus === window.focusBefore,
      HTMLElement.prototype.focus === window.editFocusBefore,
    ]),
    [0, true, true]
  );
  assert.equal(f.writes.length, 0);
  console.log(
    'PASS live search, chat selection and multiline plain text, stale peer/draft/element and revoked send blocked'
  );
  await visit(origin + '/review');
  await popupClick('control');
  const edit = await reserve('SELECTED_CONTROL');
  const view = await reply(edit);
  assert(!view.isError, JSON.stringify(view));
  const pending = await call('click', { tabId: edit.tab, ref: view.content[0].text.match(/ref=(e\d+)/)[1] });
  const write = pending._meta?.[key];
  assert.equal(write?.method, 'POST');
  assert.equal(f.writes.length, 0);
  await popupClick('release');
  await rejected(reply(write));
  await rejected(claim());
  assert.equal(f.writes.length, 0);
  await wait(() => sw.evaluate(async () => (await chrome.declarativeNetRequest.getSessionRules()).length === 0));
  console.log('PASS revoking the tab also invalidates pending writes before delivery');
  await popupClick('read');

  // Leaving the origin ends the grant. Returning to the same path in the
  // same native tab must not revive it, even when the owner is still connected.
  const foreign = createServer((_, res) => res.end('different origin'));
  await new Promise(resolve => foreign.listen(0, '127.0.0.1', resolve));
  try {
    const otherOrigin = 'http://127.0.0.1:' + foreign.address().port;
    for (const url of [otherOrigin + '/different', origin + '/login']) {
      await visit(url);
      await rejected(claim({ url: new URL(url).origin }));
    }
  } finally {
    foreign.closeAllConnections();
    foreign.close();
  }
  await popupClick('read');
  await select(other);
  await sw.evaluate(async id => {
    await chrome.tabs.remove(id);
    return true;
  }, first);
  await rejected(claim());
  assert.deepEqual(
    await tabs(),
    before.filter(t => t[0] === other)
  );
  assert.deepEqual(await f.prefs(), { autoConnect: true });
  assert.equal(f.writes.length, 0);
  console.log('PASS leaving the site or closing the selected tab never transfers authorization to a sibling');

  await popupClick('read');
  const panel = await ctx.newPage();
  try {
    await panel.locator('#toggle').click();
    await wait(async () => (await panel.locator('#badge').textContent()) === '未连接');
  } finally {
    await panel.close();
  }
  await f.authorize();
  await rejected(claim());
  console.log('PASS reconnecting the same window never restores a previous page grant');
  await popupClick('read');
  await f.restart(true);
  await rejected(claim());
  console.log('PASS navigation invalidates pending handoff, withdrawal and restart forget single-tab grants');
} finally {
  await client.close();
  await transport.close();
  await f.finish();
}
