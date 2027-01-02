import { spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { mkdtemp, readdir, rm, writeFile } from 'node:fs/promises';
import { path, fixture, bundle, wait } from './raw.mjs';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import assert from 'node:assert/strict';
const handoff = process.argv.includes('--handoff');
let loads = 0,
  originalId;
const f = await fixture('chrome-bridge/extension', (req, res, auth) => {
  res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
  if (req.method !== 'GET') return res.end('SAVED');
  if (req.url === '/shared' && ++loads === 1) return res.end('<title>Owner</title>Original state');
  if (req.url === '/outside') return res.end('<p>Unowned sibling</p>');
  res.end(
    '<title>Daily</title><p>' +
      (auth ? 'AUTH_OK' : 'NO_COOKIE') +
      '</p><input aria-label="Name"><button type="button">Save</button><output></output><script>window.focus();window.open("/popup");alert("test");const out=document.querySelector("output");out.innerText="READY";document.querySelector("input").oninput=e=>window.typed=e.target.value;document.querySelector("button").onclick=()=>{window.focus();if(window.typed!=="test-only")return;fetch("/save?hidden=local-only",{method:"POST",body:"sensitive-test-body"}).then(r=>r.text()).then(x=>out.innerText=x,()=>out.innerText="DENIED")}</script>'
  );
});
let { sw, page } = f;
const { origin } = f;

const profile = await mkdtemp(join(path, 'temp', 'private-app-'));
const tabs = () =>
  sw.evaluate(async () => (await chrome.tabs.query({})).map(t => ({ id: t.id, active: t.active, group: t.groupId })));
const cli = join(bundle, 'dist', 'cli.js');
const chrome = process.env.TEST_CHROME;
const base = origin;
const baseEnv = Object.fromEntries(
  Object.entries(process.env).filter(([k]) =>
    /^(Path|TEMP|TMP|SystemRoot|WINDIR|LOCALAPPDATA|PROGRAMDATA|SystemDrive|ProgramFiles|COMSPEC|APPDATA)$/i.test(k)
  )
);

const watch = process.argv.includes('--watch');
let viewing;
let before;
async function testBackend(previousHandle) {
  const priorWrites = realWrites.length;
  let writeCards = 0;
  const backend = process.env.TEST_RELEASE;
  const app = await mkdtemp(join(profile, 'task-'));
  const script = cli;
  const j = JSON.stringify;
  const host = createServer(async (req, res) => {
    let body = '';
    for await (const piece of req) body += piece;
    const q = JSON.parse(body);
    const names = (q.tools || []).map(t => t.function.name);
    const results = q.messages.filter(x => x.role === 'tool').map(x => String(x.content));
    assert(!JSON.stringify(results).match(/hidden=local-only|sensitive-test-body|cortana\.local\/network/));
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
      if (names.includes('subagent')) {
        if (!delegated) {
          delegated = true;
          delta = tool('subagent', {
            tasks: [
              {
                label: '核对 GitHub 登录',
                prompt: handoff
                  ? 'Use the existing daily Chrome tab shared for ' + base + '. This is a local-only test.'
                  : 'Use daily Chrome with profile chrome to read and fill the local fixture at ' +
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
            delta = tab('new', {
              profile: 'chrome',
              ...(handoff ? { existing: true, url: origin } : watch ? { groupTitle: '查 PR 进度' } : {}),
            });
            break;
          case 2:
            tabId = latest.match(/Tab ID: (\w+)/)[1];
            if (handoff) {
              assert(latest.includes('owner-selected existing tab') && latest.includes('/shared'), latest);
              assert.notEqual(tabId, previousHandle);
              if (previousHandle) assert(latest.includes('SAVED'), 'previous document state must survive handoff');
              delta = op('snapshot');
            } else delta = op('navigate', { url: origin + '/private' });
            break;
          case 3:
            assert(latest.includes('AUTH_OK') && latest.includes('daily Chrome'));
            delta = op('type', { ref: ref('textbox'), text: 'test-only' });
            break;
          case 4:
            delta = op('click', { ref: ref('button') });
            break;
          case 5:
            assert(latest.includes('DENIED'));
            delta = op('click', { ref: ref('button') });
            break;
          case 6: {
            assert(latest.includes('SAVED'));
            const all = await tabs();
            assert.equal(all.length, 2);
            if (watch) assert.equal(all.find(t => t.active).id, viewing);
            else if (!handoff)
              assert.deepEqual(
                all.filter(x => x.active),
                before
              );
            if (handoff) {
              assert.equal(loads, 2, 'only the first attachment reloads the owner-selected document');
              assert.equal(realWrites.length, priorWrites + 1);
              assert(realWrites.at(-1)[2]);
              assert.deepEqual(all, before);
              assert(all.some(t => t.id === originalId && !t.active));
              delta = { role: 'assistant', content: 'verified-shared' };
              break;
            }
            const groupName = await sw.evaluate(async () => (await chrome.tabGroups.query({}))[0].title);
            assert.equal(groupName, watch ? '查 PR 进度' : '核对 GitHub 登录');
            await writeFile(
              join(path, watch ? 'custom-title.json' : 'automatic-title.json'),
              JSON.stringify({ groupName })
            );
            console.log('PASS real backend Chrome group', watch ? 'explicit title' : 'automatic child label');
            assert(all.find(t => t.id !== before[0].id).group >= 0);
            assert.equal(f.writes.length, 1);
            assert(f.writes[0][2]);
            delta = { role: 'assistant', content: 'verified-shared' };
            break;
          }
          default:
            throw Error('unexpected cycle');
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
    (handoff ? 'bypass=true\n' : '') +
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
  await writeFile(
    join(app, 'tasks.json'),
    j({
      next_id: 2,
      tasks: [
        {
          id: 1,
          origin: 'desktop',
          thread: 'desktop',
          prompt:
            'Use a shared browser subagent for the synthetic local login test ' +
            base +
            (handoff ? '/shared.' : '/private.'),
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
  const timeout = setTimeout(() => {
    p.kill();
  }, 50000);
  try {
    for await (const line of lines) {
      const f = JSON.parse(line);
      if (failure) throw failure;
      if (f.event === 'ready') {
        console.log('ready mcp', f.features.mcp);
        assert(f.features.mcp && !!f.features.bypass === handoff);
        send(2, 'mcp_status');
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
        assert(f.html.includes(new URL(base).host));
        let grant = buttons.includes('session') ? 'session' : 'allow';
        if (handoff) assert(f.html.includes('共享网页写入确认'), 'the selected tab must not prompt again');
        if (f.html.includes('共享网页写入确认')) {
          assert(!f.html.includes('sensitive-test-body') && !f.html.includes('hidden='));
          assert.deepEqual(buttons, ['allow', 'deny']);
          assert(f.html.includes('POST') && f.html.includes('/save'));
          if (watch && !writeCards) {
            assert.deepEqual(await page.evaluate(() => events), []);
            viewing = (await tabs()).find(t => t.id !== before[0].id).id;
            // The isolated owner elects to watch while the first write is pending.
            await sw.evaluate(id => chrome.tabs.update(id, { active: true }).then(() => true), viewing);
          }
          await delay(350);
          assert.equal(realWrites.length, priorWrites, 'no write until approval in this run');
          grant = writeCards++ ? 'allow' : 'deny';
        }
        assert(buttons.includes(grant));
        send(10 + approvals++, 'answer', { prompt_id: f.prompt_id, button: grant });
      }
      if (joined) {
        send(550, 'mcp_status');
        break;
      }
    }
    assert(joined && step === 7 && writeCards === 2);
    assert.deepEqual(await readdir(join(app, 'subagent-work')), [], 'Child scratch and lock must be released');
    if (handoff) {
      assert.equal(approvals, 2, 'only the two write decisions require confirmation');
      assert(
        await sw.evaluate(async () =>
          (await chrome.declarativeNetRequest.getSessionRules()).every(r => r.action.type !== 'allow')
        ),
        'no write permit survives the task'
      );
      assert.deepEqual(await tabs(), before);
      assert.deepEqual(await page.evaluate(() => events), []);
      assert(!f.sites.some(req => req[1] === '/popup'));
      return tabId;
    }
    if (watch) {
      await wait(
        async () => await sw.evaluate(async () => (await chrome.declarativeNetRequest.getSessionRules()).length === 0)
      );
      const remaining = await tabs();
      assert.equal(remaining.length, 2);
      assert(remaining.some(t => t.id === before[0].id && !t.active));
      assert(remaining.some(t => t.id === viewing && t.active));
    } else {
      await wait(async () => (await tabs()).length === 1);
      assert.deepEqual(await tabs(), before);
      assert.deepEqual(await page.evaluate(() => events), []);
    }
    assert(!f.sites.some(req => req[1] === '/popup'));
    if (watch)
      console.log(
        'PASS real backend, user selects while pending, deny then approve once while watching, current tab stays open at completion'
      );
    else
      console.log(
        'PASS real backend, shared subagent, gateway, extension, authenticated DOM, once-only approval denied then allowed, task cleanup with zero focus events'
      );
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
  }
}
const realWrites = f.writes;
try {
  await f.authorize();
  if (process.argv.includes('--restart')) {
    assert.deepEqual(await f.prefs(), { autoConnect: true });
    const again = await f.restart(true);
    ({ sw, page } = again);
    console.log(
      'PASS full Chrome process restart restores the same test profile automatically, no tab creation or foreground change'
    );
  }
  before = await tabs();
  assert.equal(before.length, 1);
  assert(before[0].active);
  if (handoff) {
    const initial = before[0].id;
    originalId = await sw.evaluate(
      async url => (await chrome.tabs.create({ url, active: true })).id,
      origin + '/shared'
    );
    await wait(() => sw.evaluate(async id => (await chrome.tabs.get(id)).status === 'complete', originalId));
    const popup = await f.ctx.newPage();
    await popup.capture('existing-controls.png');
    await popup.locator('#control').click();
    await wait(() => popup.evaluate(() => !document.querySelector('#release').hidden));
    await popup.close();
    await sw.evaluate(async id => {
      await chrome.tabs.update(id, { active: true });
      return true;
    }, initial);
    await delay(180);
    before = await tabs();
  }
  await page.evaluate(() => (window.events = []));

  const firstHandle = await testBackend();
  if (handoff) {
    assert(firstHandle);
    // The second backend starts with its own task directory and MCP process.
    // Do not open the popup or issue any further owner grant between runs.
    const secondHandle = await testBackend(firstHandle);
    assert(secondHandle && secondHandle !== firstHandle);
    assert.equal(loads, 2);
    assert.equal(realWrites.length, 2);
    await sw.evaluate(async id => {
      await chrome.tabs.update(id, { active: true });
      return true;
    }, originalId);
    const popup = await f.ctx.newPage();
    try {
      assert(await popup.evaluate(() => !document.querySelector('#release').hidden));
      await popup.locator('#release').click();
      await wait(() => popup.evaluate(() => document.querySelector('#release').hidden));
    } finally {
      await popup.close();
    }
    await wait(() => sw.evaluate(async () => (await chrome.declarativeNetRequest.getSessionRules()).length === 0));
    assert((await tabs()).some(t => t.id === originalId && t.active));
    console.log(
      'PASS original Chrome tab, two Rust tasks, one protected reload, one denied and one approved POST per task, no other tab changes'
    );
  }
} finally {
  await f.finish();
  await rm(profile, { recursive: true, force: true, maxRetries: 8, retryDelay: 150 });
}
