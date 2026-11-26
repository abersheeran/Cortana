import { EventEmitter } from 'node:events';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { PassThrough } from 'node:stream';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { Backend } from '../src/main/backend';
import { DiagnosticLog } from '../src/main/system';

const { spawn } = vi.hoisted(() => ({ spawn: vi.fn() }));
vi.mock('node:child_process', async (importOriginal) => ({
  ...await importOriginal<typeof import('node:child_process')>(), spawn,
}));

let backend: Backend;
let children: ReturnType<typeof fakeChild>[];
let root: string;
const signal = vi.fn<typeof process.kill>();

function fakeChild(pid: number) {
  const child = Object.assign(new EventEmitter(), {
    pid, stdout: new PassThrough(), stderr: new PassThrough(), stdin: new PassThrough(),
    exitCode: null as number | null, signalCode: null as string | null,
    send(event: object) { child.stdout.write(JSON.stringify(event) + '\n'); },
    close(code = 1) {
      child.exitCode = code;
      child.emit('exit', code, null);
      child.emit('close', code, null);
    },
  });
  return child;
}

const start = () => backend.start('fixture-bin', join(root, 'config.toml'), root, {});
const child = () => children.at(-1)!;
const ready = (protocol = 2) => child().send({ event: 'ready', protocol, channels: [] });

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime(new Date('2026-01-01T00:00:00Z'));
  children = [];
  spawn.mockReset().mockImplementation(() => {
    const process = fakeChild(60_000 + children.length);
    children.push(process);
    return process;
  });
  signal.mockReset().mockReturnValue(true);
  vi.spyOn(process, 'kill').mockImplementation(signal);
  root = mkdtempSync(join(tmpdir(), 'cortana-lifecycle-test-'));
  backend = new Backend(join(root, 'config.toml'), new DiagnosticLog(join(root, 'backend.log')), () => {});
});

afterEach(() => {
  vi.clearAllTimers();
  vi.useRealTimers();
  vi.restoreAllMocks();
  rmSync(root, { recursive: true, force: true });
});

it('only accepts ready protocol 2 and backs off after fatal startup failures', async () => {
  start();
  ready(1);
  expect(backend.state).toMatchObject({ phase: 'fatal', error: '后端协议版本不兼容，需要版本 2。' });
  child().close();
  expect(backend.state.retryAt).toBe(Date.now() + 1000);
  await vi.advanceTimersByTimeAsync(999);
  expect(spawn).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(1);
  child().send({ event: 'fatal', error: '测试配置无效' });
  child().close();
  expect(backend.state).toMatchObject({ phase: 'fatal', error: '测试配置无效', retryAt: Date.now() + 2000 });
  await vi.advanceTimersByTimeAsync(2000);
  ready();
  expect(backend.state).toMatchObject({ phase: 'ready', generation: 3, retryAt: null, status: { protocol: 2 } });
});

it('doubles the delay up to 60 seconds and resets after five continuous ready minutes', async () => {
  start();
  for (const delay of [1000, 2000, 4000, 8000, 16_000, 32_000, 60_000, 60_000]) {
    ready();
    await vi.advanceTimersByTimeAsync(299_999);
    child().close();
    expect(backend.state.retryAt).toBe(Date.now() + delay);
    await vi.advanceTimersByTimeAsync(delay);
  }
  ready();
  await vi.advanceTimersByTimeAsync(300_000);
  child().close();
  expect(backend.state.retryAt).toBe(Date.now() + 1000);
});

it('starts a manual retry immediately and clears the timer on intentional stop', async () => {
  start();
  child().close();
  expect(backend.state.retryAt).toBe(Date.now() + 1000);
  await backend.stop();
  start();
  ready();
  expect(spawn).toHaveBeenCalledTimes(2);
  await vi.advanceTimersByTimeAsync(1000);
  expect(spawn).toHaveBeenCalledTimes(2);
  const stopped = backend.stop();
  child().close(0);
  await stopped;
  await vi.advanceTimersByTimeAsync(60_000);
  expect(backend.state.retryAt).toBeNull();
  expect(spawn).toHaveBeenCalledTimes(2);
});

it('waits 12 seconds after EOF and 3 after SIGTERM before escalating', async () => {
  start();
  ready();
  const done = backend.stop();
  expect(child().stdin.writableEnded).toBe(true);
  await vi.advanceTimersByTimeAsync(11_999);
  expect(signal).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(1);
  expect(signal).toHaveBeenCalledExactlyOnceWith(-child().pid, 'SIGTERM');
  await vi.advanceTimersByTimeAsync(2999);
  expect(signal).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(1);
  expect(signal).toHaveBeenLastCalledWith(-child().pid, 'SIGKILL');
  child().close();
  await done;
  expect(backend.state.retryAt).toBeNull();
});

it('finishes early on exit and exposes the stopping-channels state', async () => {
  start();
  child().send({ event: 'ready', protocol: 2, channels: [{ name: 'desktop', state: 'running' }] });
  const done = backend.stop();
  expect(backend.state).toMatchObject({ phase: 'stopping', stoppingChannels: true });
  child().close(0);
  await done;
  expect(backend.state).toMatchObject({ phase: 'exited', stoppingChannels: false, retryAt: null });
  expect(signal).not.toHaveBeenCalledWith(-child().pid, 'SIGTERM');
  expect(vi.getTimerCount()).toBe(0);
});
