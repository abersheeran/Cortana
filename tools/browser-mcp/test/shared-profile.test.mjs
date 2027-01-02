import assert from 'node:assert/strict';
import { EventEmitter } from 'node:events';
import { mkdir, mkdtemp, readFile, readdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { parseOptions } from '../dist/cli.js';
import { groupTitle } from '../dist/daily.js';
import { dedicatedData } from '../dist/dedicated.js';
import { manualLogin } from '../dist/login.js';

test('shared mode rejects incompatible flags and the legacy extension environment', () => {
  const shared = ['--shared-background'];
  assert.equal(parseOptions(shared, {}).shared, true);
  for (const option of [
    '--extension',
    '--headless',
    '--no-background',
    '--no-shared-background',
    '--resume-session',
    '--isolated-profile',
    '--profile=Default',
    '--executable-path=/chrome',
  ])
    assert.throws(() => parseOptions([...shared, option], {}), option);
  assert.throws(() => parseOptions(shared, { PLAYWRIGHT_MCP_EXTENSION: 'yes' }));
  assert.equal(parseOptions(['--headless'], {}).shared, false);
});

test('task labels are short and hide URLs, addresses and credential assignments', () => {
  assert.equal(groupTitle('  查\n  PR\u200b '), '查 PR');
  assert.equal(groupTitle('鱼'.repeat(40)), '鱼'.repeat(32));
  for (const text of ['https://example.org/', 'abc@example.org', 'token=example', '密钥：example'])
    assert.equal(groupTitle(text), undefined);
});

test(
  'only explicit manual login opens a marked profile and releases its own lock',
  {
    skip: process.platform !== 'win32',
  },
  async t => {
    const root = await mkdtemp(join(tmpdir(), 'cortana-login-'));
    t.after(() => rm(root, { recursive: true, force: true }));
    const dir = join(root, 'new profile');
    const foreign = join(root, 'existing');
    const chrome = join(root, 'mock.exe');
    const lock = join(dir, 'session.json');
    const login = ['--login', dir, chrome];
    const never = () => assert.fail('unexpected browser launch');
    await mkdir(join(foreign, 'User Data'), { recursive: true });
    await assert.rejects(manualLogin(['--init', foreign], never), { code: 'EEXIST' });
    await assert.rejects(manualLogin(['--login', foreign, chrome], never), { code: 'ENOENT' });
    assert.deepEqual(await readdir(foreign), ['User Data']);
    await manualLogin(['--init', dir], never);
    const data = await dedicatedData(dir);
    assert.equal(data, join(dir, 'User Data'));
    await assert.rejects(manualLogin([...login, 'extra'], never));
    const child = new EventEmitter();
    const opened = Promise.withResolvers();
    const run = manualLogin(login, (exe, args) => {
      opened.resolve({ exe, args });
      return child;
    });
    const { exe, args } = await Promise.race([opened.promise, run]);
    const lease = JSON.parse(await readFile(lock, 'utf8'));
    assert.equal(lease.mode, 'login');
    assert.equal(exe, chrome);
    assert.ok(args.includes('--user-data-dir=' + data));
    assert.ok(args.includes('--cortana-session=' + lease.id));
    assert.ok(args.includes('--remote-debugging-address=127.0.0.1'));
    assert.ok(args.includes('--disable-extensions'));
    await assert.rejects(manualLogin(login, never), { code: 'EEXIST' });
    child.emit('exit', 0);
    await run;
    await assert.rejects(readFile(lock), { code: 'ENOENT' });
    await assert.rejects(
      manualLogin(login, () => {
        throw Error('launch failed');
      }),
      /launch failed/
    );
    await assert.rejects(readFile(lock), { code: 'ENOENT' });
    const replacement = new EventEmitter();
    const started = Promise.withResolvers();
    const last = manualLogin(login, () => {
      started.resolve();
      return replacement;
    });
    await Promise.race([started.promise, last]);
    await writeFile(lock, 'another owner');
    replacement.emit('exit', 0);
    await last;
    assert.equal(await readFile(lock, 'utf8'), 'another owner');
  }
);
