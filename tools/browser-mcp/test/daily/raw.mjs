// Isolated headless Chrome for Testing only. All HTTP endpoints are loopback fixtures.
import { spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { existsSync } from 'node:fs';
import { join } from 'node:path';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { pathToFileURL } from 'node:url';
import { setTimeout as delay } from 'node:timers/promises';
import { randomUUID } from 'node:crypto';
import assert from 'node:assert/strict';
export const bundle = process.env.TEST_MCP;
export const path = process.env.DAILY_TEST_ROOT || import.meta.dirname;
assert(process.platform === 'win32' && bundle && path);

export const id = (await readFile(join(path, 'extension-id'), 'utf8')).trim();
export const mod = src => import(pathToFileURL(join(bundle, 'node_modules', src)));

export const wait = async (fn, max = 14000) => {
  const start = Date.now();
  while (Date.now() - start < max) {
    if (await fn()) return;
    await delay(65);
  }
  throw Error('condition timeout');
};
export async function fixture(ext, handler) {
  const folder = await mkdtemp(join(path, 'temp', 'chrome-'));
  const key = randomUUID(),
    writes = [],
    sites = [];
  const site = createServer(async (req, res) => {
    const auth = req.headers.cookie === 'fixture=' + key;
    if (req.method !== 'GET') writes.push([req.method, req.url, auth]);
    if (req.url === '/login') {
      res.writeHead(200, {
        'Set-Cookie': 'fixture=' + key + '; HttpOnly; SameSite=Lax; Path=/',
        'Content-Type': 'text/html',
      });
      return res.end(
        '<title>Unowned</title><input id="old"><script>window.events=[];for(const k of ["focus","blur","visibilitychange","pointermove","mousedown","keydown"])addEventListener(k,()=>events.push(k),true);</script>'
      );
    }
    if (req.url === '/favicon.ico') {
      res.writeHead(204);
      return res.end();
    }
    sites.push([req.method, req.url, auth]);
    await handler(req, res, auth);
  });
  await new Promise(r => site.listen(0, '127.0.0.1', r));
  const origin = 'http://127.0.0.1:' + site.address().port;
  let ctx;
  async function finish() {
    if (ctx) await ctx.close().catch(() => {});
    site.closeAllConnections();
    site.close();
    await rm(folder, { recursive: true, force: true, maxRetries: 15, retryDelay: 200 });
  }
  async function launch(previous) {
    try {
      const dir = join(path, ext);
      const proc = spawn(
        process.env.TEST_CHROME,
        [
          '--headless=new',
          '--no-first-run',
          '--no-default-browser-check',
          '--user-data-dir=' + folder,
          '--remote-debugging-port=0',
          '--remote-debugging-address=127.0.0.1',
          '--disable-sync',
          '--disable-default-apps',
          // Keep one controlled baseline tab across process launches. Do not let
          // Chrome's session restore add old pages to the new about:blank.
          '--disable-session-restore',
          '--disable-restore-session-state',
          '--disable-features=SessionRestore,InfiniteSessionRestore,SessionRestoreInfobar',
          '--disable-component-update',
          '--disable-background-networking',
          '--mute-audio',
          '--disable-extensions-except=' + dir,
          '--load-extension=' + dir,
          '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1',
          '--proxy-server=http://127.0.0.1:1',
          '--proxy-bypass-list=127.0.0.1',
          'about:blank',
        ],
        { windowsHide: true, stdio: 'ignore' }
      );
      let ws,
        num = 0;
      const pending = new Map();
      const exited = new Promise(r => proc.once('exit', r));
      function c(method, params = {}, sessionId) {
        return new Promise((ok, bad) => {
          const n = ++num;
          const timer = setTimeout(
            () => {
              pending.delete(n);
              bad(Error(method + ' timeout'));
            },
            method === 'Page.captureScreenshot' ? 15000 : 4500
          );
          pending.set(n, r => {
            clearTimeout(timer);
            if (r.error) bad(Error(r.error.message));
            else ok(r.result);
          });
          ws.send(JSON.stringify({ id: n, method, params, sessionId }));
        });
      }
      const list = async () => (await c('Target.getTargets')).targetInfos;
      const attach = async targetId => {
        const { sessionId: s } = await c('Target.attachToTarget', { targetId, flatten: true });
        return {
          targetId,
          call: (m, p) => c(m, p, s),
          evaluate: async (fn, ...args) => {
            const expr = '(' + fn.toString() + ')(' + args.map(x => JSON.stringify(x)).join(',') + ')';
            const r = await c(
              'Runtime.evaluate',
              { expression: expr, returnByValue: true, awaitPromise: true, userGesture: false },
              s
            );
            if (r.exceptionDetails) throw Error(r.exceptionDetails.exception?.description || 'observer error');
            return r.result?.value;
          },
        };
      };
      ctx = {
        pages: async () => (await list()).filter(t => t.type === 'page'),
        attach,
        list,
        call: c,
        close: async () => {
          if (ws?.readyState === WebSocket.OPEN) {
            await c('Browser.close').catch(() => {});
            ws.close();
          }
          await Promise.race([exited, delay(2500)]);
          if (proc.exitCode === null && !proc.signalCode) {
            proc.kill();
            await exited;
          }
        },
      };
      let address;
      await wait(async () => {
        if (proc.exitCode !== null || proc.signalCode)
          throw Error('Fixture Chrome exited during startup: ' + proc.exitCode);
        try {
          address = (await readFile(join(folder, 'DevToolsActivePort'), 'utf8')).trim().split(/\r?\n/);
          return !!address[1] && address[1] !== previous;
        } catch {
          return false;
        }
      }, 25000);
      assert.match(address[0], /^\d{1,5}$/);
      assert.match(address[1], /^\/devtools\/browser\/[a-f0-9-]{36}$/);
      ws = new WebSocket('ws://127.0.0.1:' + address.join(''));
      await new Promise((ok, bad) => {
        ws.onopen = ok;
        ws.onerror = bad;
      });
      ws.onmessage = e => {
        const r = JSON.parse(e.data);
        if (r.id) {
          pending.get(r.id)?.(r);
          pending.delete(r.id);
        }
      };
      const initial = async () => (await list()).find(t => t.type === 'page' && t.url === 'about:blank');
      await wait(initial);
      const page = await attach((await initial()).targetId);
      await wait(() => page.evaluate(() => document.readyState === 'complete' && location.href === 'about:blank'));
      await delay(400);
      await page.call('Page.navigate', { url: origin + '/login' });
      await wait(() => page.evaluate(() => document.title === 'Unowned'));
      const getSw = async () =>
        (await list()).find(t => t.type === 'service_worker' && t.url === 'chrome-extension://' + id + '/worker.js');
      await wait(getSw);
      const sw = await attach((await getSw()).targetId);
      // Chrome exposes the service worker target before the extension APIs
      // are ready on some cold starts. Check those APIs before polling state.
      await wait(() =>
        sw.evaluate(
          () =>
            typeof globalThis.chrome?.action?.getBadgeText === 'function' &&
            typeof globalThis.chrome?.storage?.local?.get === 'function'
        )
      );
      ctx.newPage = async () => {
        const url = 'chrome-extension://' + id + '/popup.html';
        const { targetId } = await c('Target.createTarget', { url, background: true, focus: false });
        const pop = await attach(targetId);
        await wait(() =>
          pop.evaluate(() => !!document.querySelector('#toggle') && !document.querySelector('#toggle').disabled)
        );
        return {
          close: () => c('Target.closeTarget', { targetId }),
          evaluate: pop.evaluate,
          capture: async filename => {
            // Save one image per panel state in this fresh results directory.
            // Repeated grants still exercise the actual popup and DOM assertions.
            if (existsSync(join(path, filename))) return;
            const [width, height] = await pop.evaluate(() => [document.body.offsetWidth, document.body.offsetHeight]);
            const shot = await pop.call('Page.captureScreenshot', {
              format: 'png',
              captureBeyondViewport: true,
              clip: { x: 0, y: 0, width, height, scale: 1 },
            });
            await writeFile(join(path, filename), Buffer.from(shot.data, 'base64'));
          },
          locator: selector => ({
            click: () => pop.evaluate(s => document.querySelector(s).click(), selector),
            isDisabled: () => pop.evaluate(s => document.querySelector(s).disabled, selector),
            textContent: () => pop.evaluate(s => document.querySelector(s).textContent, selector),
          }),
        };
      };

      async function authorize() {
        const popup = await ctx.newPage();
        await popup.capture('permission-panel.png');
        await popup.locator('#toggle').click();
        await wait(async () => !(await popup.locator('#toggle').isDisabled()), 5500);
        assert.equal(await popup.locator('#badge').textContent(), '已连接');
        await popup.capture('connected-panel.png');
        await popup.close();
        await delay(180);
      }
      const badge = () => sw.evaluate(() => chrome.action.getBadgeText({}));
      const prefs = () => sw.evaluate(() => chrome.storage.local.get(null));
      async function restart(shouldConnect) {
        await ctx.close();
        // Wait for Windows to release the old profile and native host.
        await delay(450);
        const next = await launch(address[1]);
        if (shouldConnect) {
          await wait(async () => (await next.badge()) === 'ON', 8000);
          assert.deepEqual(await next.prefs(), { autoConnect: true });
        } else {
          await delay(950);
          assert.equal(await next.badge(), '');
          assert.deepEqual(await next.prefs(), {});
        }
        assert.equal((await next.ctx.pages()).length, 1);
        const tabs = await next.sw.evaluate(async () =>
          (await chrome.tabs.query({})).map(t => [t.active, t.groupId])
        );
        assert.deepEqual(tabs, [[true, -1]]);
        assert.equal(await next.page.evaluate(() => document.visibilityState), 'visible');
        assert.deepEqual(await next.page.evaluate(() => events), []);
        assert.equal(await next.sw.evaluate(async () => (await chrome.tabGroups.query({})).length), 0);
        return next;
      }
      return { ctx, sw, page, origin, finish, writes, sites, folder, authorize, restart, badge, prefs };
    } catch (e) {
      await finish();
      throw e;
    }
  }
  return launch();
}
