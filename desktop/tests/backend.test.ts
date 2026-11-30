import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { expect, it } from 'vitest';
import { Backend } from '../src/main/backend';
import { backendEnvironment, DiagnosticLog } from '../src/main/system';
import type { DesktopUpdate } from '../src/shared/desktop';
import type { Result } from '../src/shared/protocol';

const fake = fileURLToPath(new URL('../e2e/fake-backend.mjs', import.meta.url));

function present(pid: number) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === 'EPERM';
  }
}

it('runs a long request alongside other requests and stops the owned process group', async () => {
  const root = await mkdtemp(join(tmpdir(), 'cortana-backend-test-'));
  const config = join(root, 'config.toml');
  const updates: DesktopUpdate[] = [];
  const log = new DiagnosticLog(join(root, 'logs/backend.log'));
  const backend = new Backend(config, log, (update) => updates.push(update));
  let worker: number | undefined;
  try {
    await writeFile(config, '# isolated test config\n');
    backend.start(fake, config, root, {
      PATH: dirname(process.execPath) + ':/usr/bin:/bin', CORTANA_FAKE_DATA: root, CORTANA_FAKE_WORKER: '1',
    });
    await expect.poll(() => backend.state.phase).toBe('ready');
    const pid = backend.state.pid!;
    worker = Number(await readFile(join(root, 'fake-worker.pid'), 'utf8'));
    expect(present(pid) && present(worker)).toBe(true);
    await expect(backend.request('status')).resolves.toMatchObject({ data_dir: root, protocol: 4, channels: [{ name: 'desktop' }, { name: 'telegram' }] });
    await expect(backend.request('channels')).resolves.toMatchObject({
      revision: 'sha256:fixture-1', channels: [{ name: 'desktop' }, { name: 'telegram' }],
    });
    await expect(backend.request('history', { limit: 2 })).resolves.toMatchObject({ more: true });
    await expect(backend.request('unknown_method')).rejects.toThrow('不支持的后端方法');
    await backend.request('send', { message_id: 'm-test', text: '需要确认' });
    await expect.poll(() => updates.some((item) => item.type === 'event' && item.event.event === 'prompt')).toBe(true);
    await expect(backend.request('prompts')).resolves.toMatchObject({
      prompts: [{ event: 'prompt', prompt_id: 'p-1', source: { turn: 'm-test' } }],
    });
    const sleep = backend.request('sleep');
    await expect(backend.request('state')).resolves.toMatchObject({ turns: ['m-test'] });
    await backend.request('answer', { prompt_id: 'p-1', button: 'allow' });
    await expect(sleep).resolves.toMatchObject({ summary: expect.stringContaining('已整理记忆') });
    await backend.stop();
    expect(backend.state).toMatchObject({ phase: 'exited', pid: null });
    await expect.poll(() => !present(pid) && !present(worker!)).toBe(true);
    expect(log.tail().lines).toContain('Fake Cortana backend ready.');
  } finally {
    await backend.stop();
    if (worker && present(worker)) {
      try { process.kill(worker, 'SIGKILL'); } catch { /* already exiting */ }
    }
    await rm(root, { recursive: true, force: true });
  }
});

it('forwards v4 turn IDs, merged history, stop requests and record cursors', async () => {
  const root = await mkdtemp(join(tmpdir(), 'cortana-backend-test-'));
  const config = join(root, 'config.toml');
  const events: Extract<DesktopUpdate, { type: 'event' }>['event'][] = [];
  const backend = new Backend(config, new DiagnosticLog(join(root, 'backend.log')), (update) => {
    if (update.type === 'event') events.push(update.event);
  });
  try {
    await writeFile(config, '# isolated test config\n');
    backend.start(fake, config, root, {
      HOME: root, PATH: dirname(process.execPath) + ':/usr/bin:/bin', CORTANA_FAKE_DATA: root,
    });
    await expect.poll(() => backend.state.phase).toBe('ready');
    const turns = [['first', '请等一下'], ['second', '并行 乙'], ['third', '并行 丙'], ['fourth', '并行 丁']];
    for (const [message_id, text] of turns) {
      await backend.request('send', { message_id, text });
      expect(events).toContainEqual({ event: 'turn_started', turn: message_id });
    }
    const active = ['first', 'fourth', 'second', 'third'];
    await expect(backend.request('state')).resolves.toMatchObject({ busy: true, turns: active, queued: 0 });
    await backend.request('send', { message_id: 'queued', text: '/mcp' });
    await expect(backend.request('state')).resolves.toMatchObject({ turns: active, queued: 1 });
    await expect(backend.request('stop', { turn: 'queued' })).resolves.toEqual({ stopped: ['queued'] });
    expect(events).not.toContainEqual({ event: 'turn_started', turn: 'queued' });
    expect(events).toContainEqual({
      event: 'turn_finished', turn: 'queued', text: null, error: null, cancelled: true,
    });
    await expect(backend.request('state')).resolves.toMatchObject({ turns: active, queued: 0 });
    await expect(backend.request('history', { limit: 2 })).resolves.toMatchObject({
      items: [{ text: '并行 丙' }, { text: '并行 丁' }], more: true,
    });
    await expect(backend.request('mcp_status')).resolves.toMatchObject({ mounted: ['notes__backup_status', 'notes__find_note'] });
    const { hits } = await backend.request('transcript_search', { query: '备份', tape: 'desktop' }) as Result<'transcript_search'>;
    const hit = hits[0];
    expect(hit.tape).toBe('desktop');
    await expect(backend.request('transcript_read', { tape: hit.tape, from: hit.id, limit: 1 }))
      .resolves.toMatchObject({ entries: [{ id: hit.id }], more_before: true });
    await expect(backend.request('transcript_read', { tape: hit.tape, before: hit.id, limit: 1 }))
      .resolves.toMatchObject({ entries: [{ id: expect.any(Number) }], more_before: true, more_after: true });
    await backend.request('send', { message_id: 'global-queue', text: '/start' });
    await expect(backend.request('state')).resolves.toMatchObject({ turns: active, queued: 1 });
    await expect(backend.request('stop')).resolves.toEqual({ stopped: ['first', 'fourth', 'global-queue', 'second', 'third'] });
    await expect(backend.request('state')).resolves.toMatchObject({ busy: false, turns: [], queued: 0 });
    await expect(backend.request('stop')).resolves.toEqual({ stopped: [] });
  } finally {
    await backend.stop();
    await rm(root, { recursive: true, force: true });
  }
});

it('retains the startup diagnostic after the process exits', async () => {
  const root = await mkdtemp(join(tmpdir(), 'cortana-backend-test-'));
  const config = join(root, 'config.toml');
  const log = new DiagnosticLog(join(root, 'backend.log'));
  const backend = new Backend(config, log, () => {});
  try {
    await writeFile(config, '# invalid fixture\n');
    backend.start(fake, config, root, {
      PATH: dirname(process.execPath) + ':/usr/bin:/bin', CORTANA_FAKE_DATA: root,
    });
    await expect.poll(() => backend.state).toMatchObject({
      phase: 'fatal', pid: null, error: expect.stringContaining('测试配置无效'), retryAt: expect.any(Number),
    });
    expect(log.tail().lines).toContain('配置文件无法解析：测试配置无效。');
  } finally {
    await backend.stop();
    await rm(root, { recursive: true, force: true });
  }
});

it('filters rejected token echoes before they can enter diagnostics', async () => {
  const root = await mkdtemp(join(tmpdir(), 'cortana-backend-test-'));
  const config = join(root, 'config.toml');
  const log = new DiagnosticLog(join(root, 'backend.log'));
  const backend = new Backend(config, log, () => {});
  const token = 'placeholder-TEST-rejected';
  try {
    await writeFile(config, '# isolated test config\n');
    backend.start(fake, config, root, {
      PATH: dirname(process.execPath) + ':/usr/bin:/bin', CORTANA_FAKE_DATA: root,
      https_proxy: 'http://fixture-proxy.invalid:9000', CORTANA_FAKE_READY_CHANNELS: 'array',
    });
    await expect.poll(() => backend.state).toMatchObject({ phase: 'ready', proxyConfigured: true });
    expect(backend.state.channels?.revision).toBeNull();
    const channels = await backend.request('channels');
    expect(channels).toEqual(backend.state.channels);
    await expect(backend.request('channel_update', {
      name: 'telegram', revision: backend.state.channels?.revision, settings: { token },
    })).rejects.toMatchObject({ code: 'token_rejected', message: 'Telegram 拒绝凭据 [已隐藏]' });
    expect(log.tail().lines).toContain('拒绝的占位凭据：[已隐藏]');
    expect(await readFile(log.path, 'utf8')).not.toContain(token);
    expect(JSON.stringify(backend.state)).not.toContain('fixture-proxy.invalid');
  } finally {
    await backend.stop();
    await rm(root, { recursive: true, force: true });
  }
});

it('reads the NUL-delimited login environment and ignores startup banners', async () => {
  const root = await mkdtemp(join(tmpdir(), 'cortana-env-test-'));
  const shell = join(root, 'test-shell');
  const previous = process.env.SHELL;
  try {
    await writeFile(shell, [
      '#!/bin/sh',
      'printf "login banner\\n"',
      'export PATH="/fixture/tools:/usr/bin:/bin"',
      'export CORTANA_TEST_ENV="spaces and = signs"',
      'export ELECTRON_TEST_ENV="filtered"',
      'exec /bin/sh -c "$2"',
      '',
    ].join('\n'), { mode: 0o700 });
    process.env.SHELL = shell;
    const env = await backendEnvironment(true);
    expect(env.PATH).toBe('/fixture/tools:/usr/bin:/bin');
    expect(env.CORTANA_TEST_ENV).toBe('spaces and = signs');
    expect(env.ELECTRON_TEST_ENV).toBeUndefined();
  } finally {
    if (previous === undefined) delete process.env.SHELL;
    else process.env.SHELL = previous;
    await rm(root, { recursive: true, force: true });
  }
});

it('rejects a v3 backend before accepting any conversation frames', async () => {
  const root = await mkdtemp(join(tmpdir(), 'cortana-protocol-test-'));
  const config = join(root, 'config.toml');
  const backend = new Backend(config, new DiagnosticLog(join(root, 'backend.log')), () => {});
  try {
    await writeFile(config, '# isolated test config\n');
    backend.start(fake, config, root, {
      HOME: root, PATH: dirname(process.execPath) + ':/usr/bin:/bin', CORTANA_FAKE_DATA: root, CORTANA_FAKE_PROTOCOL: '3',
    });
    await expect.poll(() => backend.state.phase).toBe('fatal');
    expect(backend.state.error).toContain('需要版本 4');
  } finally {
    await backend.stop();
    await rm(root, { recursive: true, force: true });
  }
});
