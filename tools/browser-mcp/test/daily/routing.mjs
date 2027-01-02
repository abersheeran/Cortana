import { fixture, mod, bundle, wait } from './raw.mjs';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import assert from 'node:assert/strict';
const { Client } = await mod('@modelcontextprotocol/sdk/dist/esm/client/index.js');
const { StdioClientTransport } = await mod('@modelcontextprotocol/sdk/dist/esm/client/stdio.js');
const f = await fixture('chrome-bridge/extension', (req, res, auth) => {
  res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
  if (req.method !== 'GET') return res.end('SAVED');
  if (req.url === '/blocked')
    return res.end(
      '<title>Blocked</title><p id="guard">OK</p><button type="button" onclick="window.open(\'/popup\');window.focus();alert(1)">Try</button><a target="_blank" href="/popup">External</a><input type="file"><iframe src="/frame"></iframe>'
    );
  if (req.url === '/xhr')
    return res.end(
      '<p>' +
        (auth ? 'DAILY_OK' : 'DEDICATED_OK') +
        '</p><button type="button">Save</button><output></output><script>const out=document.querySelector("output");document.querySelector("button").onclick=()=>{const x=new XMLHttpRequest();x.open("PATCH","/patch");x.onload=()=>out.textContent=x.responseText;x.onerror=()=>out.textContent="BLOCKED";x.send("body")}</script>'
    );
  if (req.url === '/outside') return res.end('<p>Unowned sibling</p>');
  res.end(
    '<title>Daily</title><p>' +
      (auth ? 'AUTH_OK' : 'NO_COOKIE') +
      '</p><input aria-label="Name"><button type="button">Save</button><output></output><script>window.focus();window.open("/popup");alert("test");const out=document.querySelector("output");out.innerText="READY";document.querySelector("button").onclick=()=>{window.focus();fetch("/save",{method:"POST",body:"dummy"}).then(r=>r.text()).then(x=>out.innerText=x,()=>out.innerText="DENIED")}</script>'
  );
});
const { ctx, sw, page, origin } = f;
const { mkdir, writeFile } = await import('node:fs/promises');
const own = join(f.folder, 'separate');
await mkdir(join(own, 'User Data'), { recursive: true });
await writeFile(join(own, 'dedicated.flag'), 'cortana-hidden-v1');
const trans = new StdioClientTransport({
  command: process.execPath,
  args: [join(bundle, 'dist/cli.js'), '--shared-background'],
  env: {
    CORTANA_SHARED_PROFILE_DIR: join(f.folder, 'separate'),
    PLAYWRIGHT_MCP_EXECUTABLE_PATH: process.env.TEST_CHROME,
  },
  stderr: 'pipe',
});
trans.stderr.resume();
const client = new Client({ name: 'isolated-shared-check', version: '1' });
const key = 'cortana.local/network';
const invoke = async (name, args, meta = { start: true }) =>
  client.callTool({ name: 'browser_' + name, arguments: args, _meta: { [key]: meta } }, undefined, {
    timeout: 18000,
  });
const good = async (name, args, meta) => {
  const r = await invoke(name, args, meta);
  const text = r.content[0]?.text || '';
  assert(!r.isError, text);
  return text;
};
const inspect = () =>
  sw.evaluate(async () => ({
    groups: (await chrome.tabGroups.query({})).map(g => g.title),
    tabs: (await chrome.tabs.query({})).map(t => [t.id, t.active, t.groupId]),
    rules: (await chrome.declarativeNetRequest.getSessionRules()).length,
  }));
const tabs = () =>
  sw.evaluate(async () => (await chrome.tabs.query({})).map(t => ({ id: t.id, active: t.active, group: t.groupId })));
const idOf = t => t.match(/Tab ID: (t\w+)/)[1];
const ref = (t, role) =>
  t
    .split('\n')
    .find(s => s.startsWith('- ' + role + ' '))
    ?.match(/ref=(e\d+)/)?.[1];
const start = (key = 'a', label = '检查页面', groupTitle) =>
  good(
    'tabs',
    { action: 'new', profile: 'chrome', background: true, ...(groupTitle === undefined ? {} : { groupTitle }) },
    { start: true, groupKey: key.repeat(16), groupLabel: label }
  );
try {
  await client.connect(trans);
  assert((await invoke('tabs', { action: 'new', profile: 'chrome' })).isError);
  assert.equal((await ctx.pages()).length, 1);
  console.log('PASS disconnected Chrome fails without opening anything');
  await f.authorize();
  const before = await tabs();
  assert.equal(before.length, 1);
  assert(before[0].active);
  await page.evaluate(() => (window.events = []));
  // Only the fixture controller selects tabs in the disposable browser.
  const select = async id => {
    await sw.evaluate(n => chrome.tabs.update(n, { active: true }).then(() => true), id);
    await wait(async () => (await tabs()).some(t => t.id === id && t.active));
    await delay(110);
  };
  if (process.argv.includes('--titles')) {
    const groups = () =>
      sw.evaluate(async () =>
        Promise.all(
          (await chrome.tabGroups.query({})).map(async g => ({
            id: g.id,
            title: g.title,
            color: g.color,
            count: (await chrome.tabs.query({ groupId: g.id })).length,
          }))
        )
      );
    for (const args of [
      { action: 'new', profile: 'chrome', groupTitle: '   ' },
      { action: 'new', profile: 'chrome', groupTitle: 'https://private.invalid/secret' },
      { action: 'new', profile: 'dedicated', groupTitle: 'no' },
      { action: 'new', profile: 'chrome', groupKey: 'a'.repeat(16) },
      { action: 'list', groupTitle: 'no' },
    ])
      assert((await invoke('tabs', args)).isError);
    assert.deepEqual(await tabs(), before);
    const first = idOf(await start('a', '查 GitHub PR'));
    const primary = (await groups())[0];
    assert.equal(primary.title, '查 GitHub PR');
    const others = await Promise.all([
      start('a', '查 GitHub PR'),
      start('b', '查 GitHub PR'),
      start('c', '自动标签', '  核对\nB站\u202e榜单  '),
    ]);
    const batch = await groups();
    assert.equal(batch.length, 3);
    assert.equal(batch.find(g => g.id === primary.id).count, 2);
    assert.deepEqual(batch.map(g => g.title).sort(), ['查 GitHub PR', '查 GitHub PR · 2', '核对 B站榜单'].sort());
    assert.equal(new Set(batch.map(g => g.color)).size, 3);
    await writeFile(
      join(process.env.DAILY_TEST_ROOT, 'group-titles.json'),
      JSON.stringify(
        batch.map(({ title, color, count }) => ({ title, color, count })),
        null,
        2
      )
    );
    console.log('PASS distinct concurrent task titles, colors and same-task grouping');
    await sw.evaluate(
      id => chrome.tabGroups.update(id, { title: '我改的名字', color: 'grey' }).then(() => true),
      primary.id
    );
    const extra = idOf(await start('a', '查 GitHub PR'));
    const edited = (await groups()).find(g => g.id === primary.id);
    assert.equal(edited.title, '我改的名字');
    assert.equal(edited.color, 'grey');
    assert.equal(edited.count, 3);
    await good('tabs', { action: 'close', tabId: first });
    await good('tabs', { action: 'close', tabId: extra });
    await good('tabs', { action: 'close', tabId: idOf(others[0]) });
    assert.equal((await groups()).length, 2);
    for (const other of others.slice(1)) await good('tabs', { action: 'close', tabId: idOf(other) });
    const safe = idOf(await start('d', 'token=secret'));
    assert.equal((await groups())[0].title, '网页任务');
    await good('tabs', { action: 'close', tabId: safe });
    await wait(async () => (await groups()).length === 0);
    assert.deepEqual(await page.evaluate(() => events), []);
    assert.deepEqual(await tabs(), before);
    console.log(
      'PASS title hygiene, scope forgery rejection, manual rename and color preserved, lifecycle cleanup and focus'
    );
  } else if (process.argv.includes('--cancel')) {
    const viewed = idOf(await start());
    const tab = (await tabs()).find(x => !x.active);
    const sibling = idOf(await start());
    const snap = await good('navigate', { tabId: viewed, url: origin + '/private' });
    await select(tab.id);
    const click = await invoke('click', { tabId: viewed, ref: ref(snap, 'button') });
    const pending = click._meta?.[key];
    assert.equal(pending?.method, 'POST');
    assert.equal(f.writes.length, 0);
    // Headless Chrome has no clickable banner. Detach the real debugger and
    // simulate the documented Chrome native cancellation event on our tab.
    await sw.evaluate(async id => {
      await chrome.debugger.detach({ tabId: id });
      globalThis.fixtureDetach({ tabId: id }, 'canceled_by_user');
      return true;
    }, tab.id);
    await wait(async () => (await inspect()).rules === 0 && (await tabs()).length === 2);
    const remaining = await good('tabs', { action: 'list' });
    assert(!remaining.includes(viewed) && !remaining.includes(sibling));
    assert(
      (await invoke('tabs', { action: 'list' }, { answer: 'allow', tab: viewed, token: pending.token })).isError
    );
    assert((await invoke('snapshot', { tabId: viewed })).isError);
    assert((await invoke('tabs', { action: 'new', profile: 'chrome' })).isError);
    assert((await tabs()).some(t => t.id === tab.id && t.active));
    assert((await tabs()).some(t => t.id === before[0].id));
    assert.equal(f.writes.length, 0);
    console.log(
      'PASS simulated Chrome canceled_by_user after debugger detach stops siblings, invalidates ticket and leaves watched tab active'
    );
    await wait(async () => !(await f.prefs()).autoConnect);
    await f.restart(false);
    assert((await invoke('tabs', { action: 'new', profile: 'chrome' })).isError);
    console.log('PASS Chrome cancellation persists after real browser restart, MCP cannot reconnect');
  } else if (process.argv.includes('--mixed')) {
    // Match the real gateway's blank receipt followed by explicit navigation.
    const oldId = idOf(await good('tabs', { action: 'new' }));
    const hidden = await good('navigate', { tabId: oldId, url: origin + '/xhr' });
    assert(hidden.includes('DEDICATED_OK') && hidden.includes('headless JS'));
    const daily = await good('tabs', { action: 'new', profile: 'chrome', url: origin + '/xhr' });
    assert(daily.includes('DAILY_OK') && daily.includes('daily Chrome'));
    console.log('PASS concurrent modes, different sessions for identical URL, default stays dedicated');
    const tabId = idOf(daily);
    let snap = daily;
    for (const answer of ['deny', 'allow']) {
      const r = await invoke('click', { tabId, ref: ref(snap, 'button') });
      const q = r._meta?.[key];
      assert(q?.method === 'PATCH', r.content[0]?.text);
      assert.equal(f.writes.length, 0);
      snap = await good('tabs', { action: 'list' }, { token: q.token, answer, tab: q.tab });
      assert(snap.includes(answer === 'allow' ? 'SAVED' : 'BLOCKED'));
      assert((await invoke('tabs', { action: 'list' }, { token: q.token, answer: 'allow', tab: q.tab })).isError);
    }
    assert.deepEqual(f.writes, [['PATCH', '/patch', true]]);
    assert.deepEqual(await page.evaluate(() => events), []);
    console.log('PASS one-shot XHR PATCH and stale approval rejection');
    const got = await invoke('click', { tabId, ref: ref(snap, 'button') });
    const card = got._meta?.[key];
    assert(card?.method === 'PATCH');
    const panel = await ctx.newPage();
    assert.equal(await panel.locator('#toggle').textContent(), '取消操作并断开');
    await panel.capture('cancel-panel.png');
    await panel.locator('#toggle').click();
    await wait(async () => (await inspect()).rules === 0);
    await panel.close();
    await wait(async () => (await tabs()).length === 1);
    assert.deepEqual(await tabs(), before);
    assert((await invoke('tabs', { action: 'list' }, { token: card.token, answer: 'allow', tab: tabId })).isError);
    assert((await invoke('tabs', { action: 'new', profile: 'chrome' })).isError);
    assert((await good('snapshot', { tabId: oldId })).includes('DEDICATED_OK'));
    await good('tabs', { action: 'close', tabId: oldId });
    assert.equal(f.writes.length, 1);
    assert.deepEqual(await page.evaluate(() => events), []);
    console.log(
      'PASS extension off revokes pending write, releases owned tab, no fallback, hidden session unaffected'
    );
    const stopped = await f.restart(false);
    assert((await invoke('tabs', { action: 'new', profile: 'chrome' })).isError);
    await stopped.authorize();
    const resumed = await stopped.restart(true);
    assert.equal(await resumed.badge(), 'ON');
    console.log(
      'PASS panel disconnect blocks auto-connect after restart, deliberate reauthorization restores it for the next restart'
    );
  } else {
    const first = idOf(await start()),
      second = idOf(await start());
    const own = (await tabs()).filter(t => !t.active);
    assert.equal(own.length, 2);
    assert.equal(own[0].group, own[1].group);
    assert(own[0].group >= 0);
    const group = own[0].group;
    const other = await sw.evaluate(
      async ({ origin, group }) => {
        const t = await chrome.tabs.create({ url: origin + '/outside', active: false });
        await chrome.tabs.group({ tabIds: [t.id], groupId: group });
        return t.id;
      },
      { origin, group }
    );
    await delay(250);
    const report = await good('tabs', { action: 'list' });
    assert(!report.includes('/outside') && !report.includes('Unowned') && !report.includes('/login'));
    for (const tabId of [String(other), String(before[0].id), 't' + 'a'.repeat(32)]) {
      assert((await invoke('snapshot', { tabId })).isError);
      assert((await invoke('tabs', { tabId, action: 'close' })).isError);
    }
    assert((await invoke('tabs', { action: 'new', profile: 'chrome', hiddenOnly: true })).isError);
    assert((await invoke('tabs', { action: 'new', profile: 'chrome', background: false })).isError);
    assert((await invoke('tabs', { action: 'focus', tabId: first })).isError);
    assert((await invoke('tabs', { action: 'new', profile: 'chrome' }, {})).isError);
    const view = await good('navigate', { tabId: first, url: origin + '/blocked' });
    const action = await good('click', { tabId: first, ref: ref(view, 'button') });
    assert(!action.includes('file input'));
    assert((await invoke('click', { tabId: first, ref: ref(action, 'link') })).isError);
    await wait(async () => (await tabs()).length === 3);
    assert(!(await invoke('snapshot', { tabId: second })).isError);
    assert(!f.sites.some(x => ['/popup', '/frame'].includes(x[1])));
    assert((await tabs()).some(x => x.id === other));
    assert.deepEqual(await page.evaluate(() => events), []);
    console.log(
      'PASS grouped concurrent tabs, old tab dragged into group not adopted, popup, iframe, foreground controls blocked'
    );
    const previous = await tabs();
    const taken = previous.find(x => x.id !== other && !x.active);
    await sw.evaluate(n => chrome.tabs.ungroup(n), taken.id);
    await wait(async () => !(await good('tabs', { action: 'list' })).includes(second));
    assert((await invoke('tabs', { action: 'close', tabId: second })).isError);
    assert((await tabs()).some(x => x.id === taken.id && x.group === -1));
    console.log('PASS removed-from-group tab surrendered without closing or reacquiring');
    const navigate = async () => {
      const tabId = idOf(await start());
      const snap = await good('navigate', { tabId, url: origin + '/private' });
      const r = await invoke('click', { tabId, ref: ref(snap, 'button') });
      const q = r._meta?.[key];
      assert(q?.method === 'POST');
      return { tabId, q };
    };
    const pending = await navigate();
    const held = (await tabs()).find(t => ![other, taken.id, before[0].id].includes(t.id));
    await select(held.id);
    assert((await good('tabs', { action: 'list' })).includes(pending.tabId));
    assert.equal(f.writes.length, 0);
    const denied = await good(
      'tabs',
      { action: 'list' },
      { answer: 'deny', tab: pending.tabId, token: pending.q.token }
    );
    assert(denied.includes('DENIED'));
    const snap = await good('snapshot', { tabId: pending.tabId });
    assert(snap.includes('AUTH_OK'));
    await good('type', { tabId: pending.tabId, ref: ref(snap, 'textbox'), text: 'watch-proof' });
    const watching = (await ctx.pages()).find(t => t.url === origin + '/private');
    assert(watching);
    const observer = await ctx.attach(watching.targetId);
    assert.deepEqual(
      await observer.evaluate(() => [
        document.hasFocus(),
        document.visibilityState,
        document.querySelector('input').value,
      ]),
      [true, 'visible', 'watch-proof']
    );
    assert((await tabs()).some(t => t.id === held.id && t.active));
    await select(before[0].id);
    await page.evaluate(() => (window.events = []));
    const away = await good('snapshot', { tabId: pending.tabId });
    assert(away.includes('AUTH_OK'));
    assert.deepEqual(await page.evaluate(() => events), []);
    await select(held.id);
    const watchingAgain = await good('snapshot', { tabId: pending.tabId });
    const click = await invoke('click', { tabId: pending.tabId, ref: ref(watchingAgain, 'button') });
    const again = click._meta?.[key];
    assert.equal(again?.method, 'POST');
    const rejected = await good(
      'tabs',
      { action: 'list' },
      { answer: 'deny', tab: pending.tabId, token: again.token }
    );
    assert(rejected.includes('DENIED'));
    assert.deepEqual(f.writes, []);
    await good('tabs', { action: 'close', tabId: pending.tabId });
    await wait(async () => (await inspect()).rules === 0);
    assert((await tabs()).some(t => t.active && t.id === held.id));
    assert((await invoke('snapshot', { tabId: pending.tabId })).isError);
    console.log(
      'PASS user watching during pending approval, read/type/click while focused, switch away/back, watched tab kept on completion'
    );
    await select(before[0].id);
    await page.evaluate(() => (window.events = []));
    const abort = await navigate();
    const reject = await invoke(
      'tabs',
      { action: 'list' },
      { answer: 'cancel', tab: abort.tabId, token: abort.q.token }
    );
    assert(reject.isError);
    await wait(async () => (await tabs()).length === 4);
    await navigate();
    assert.equal((await tabs()).length, 5);
    process.kill(trans.pid, 'SIGKILL');
    await wait(async () => (await tabs()).length === 4);
    await wait(async () => (await inspect()).rules === 0);
    assert.deepEqual((await tabs()).map(t => t.id).sort(), [before[0].id, taken.id, other, held.id].sort());
    assert.deepEqual(f.writes, []);
    assert.deepEqual(await page.evaluate(() => events), []);
    console.log('PASS cancellation and abrupt MCP loss cleaned up owned tabs only, no writes, scoped rules removed');
  }
} catch (e) {
  console.log('FAIL state', await inspect().catch(() => null), f.sites, f.writes);
  throw e;
} finally {
  await client.close().catch(() => {});
  await trans.close().catch(() => {});
  await f.finish();
}
