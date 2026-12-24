import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { createRequire } from 'node:module';
import { expect, it } from 'vitest';

it.runIf(process.platform === 'win32')('kills a detached orphan only when its Windows job is terminated', async () => {
  const native = createRequire(import.meta.url)('../dist/main/win-job.node');
  const job = native.createJob();
  // Hold the leader until assignment. The detached worker inherits no pipes
  // and never observes the leader's exit or the test harness's stdin.
  const parent = spawn(process.execPath, ['-e', `
    process.stdin.once('data', () => {
      const worker = require('node:child_process').spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'],
        { detached: true, windowsHide: true, stdio: 'ignore' });
      worker.unref();
      process.stdout.write(String(worker.pid), () => process.exit(1));
    });
  `], { windowsHide: true });
  try {
    native.assignPid(job, parent.pid);
    const closed = once(parent, 'close');
    let output = '';
    parent.stdout.on('data', (chunk) => { output += chunk; });
    parent.stdin.end('start');
    expect((await closed)[0]).toBe(1);
    const pid = Number(output);
    expect(Number.isSafeInteger(pid) && pid > 0).toBe(true);
    const alive = () => {
      try { return process.kill(pid, 0); } catch { return false; }
    };
    expect(alive()).toBe(true);
    native.terminateJob(job);
    await expect.poll(alive).toBe(false);
    native.terminateJob(job);
  } finally {
    native.closeJob(job);
    native.closeJob(job);
    if (parent.exitCode === null && parent.signalCode === null) parent.kill();
  }
}, 15_000);

// 259 is both a possible exit code and the Win32 STILL_ACTIVE sentinel.
it.runIf(process.platform === 'win32').each([1, 259])('keeps fatal output on early exit %i', async (code) => {
  const native = createRequire(import.meta.url)('../dist/main/win-job.node');
  const job = native.createJob();
  const fatal = JSON.stringify({ type: 'fatal', message: 'Missing config' });
  const child = spawn(process.execPath, [
    '-e', 'console.log(process.argv[1]); process.exitCode = Number(process.argv[2]);', fatal, String(code),
  ], { windowsHide: true });
  try {
    const closed = once(child, 'close');
    let output = '';
    child.stdout.on('data', (chunk) => { output += chunk; });
    // Do not yield to libuv until after assignment. It must still own the PID.
    const deadline = Date.now() + 5000;
    const sleep = new Int32Array(new SharedArrayBuffer(4));
    while (Date.now() < deadline) {
      try { process.kill(child.pid!, 0); } catch { break; }
      Atomics.wait(sleep, 0, 0, 1);
    }
    // Assign as soon as libuv detects exit, potentially before the handle is signaled.
    expect(() => process.kill(child.pid!, 0)).toThrow();
    expect(() => native.assignPid(job, child.pid)).not.toThrow();
    expect((await closed)[0]).toBe(code);
    expect(output.trim()).toBe(fatal);
  } finally {
    native.closeJob(job);
    if (child.exitCode === null) child.kill();
  }
}, 10_000);

it.runIf(process.platform === 'win32')('fails closed for invalid handles and failed live assignments', async () => {
  const native = createRequire(import.meta.url)('../dist/main/win-job.node');
  const job = native.createJob();
  const sibling = native.createJob();
  const child = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { windowsHide: true });
  const other = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { windowsHide: true });
  const closed = Promise.all([once(child, 'close'), once(other, 'close')]);
  try {
    expect(() => native.assignPid(job, 0)).toThrow('Invalid Windows job arguments');
    expect(() => native.assignPid(job, 0xffffffff)).toThrow('Cannot open the backend process');
    native.assignPid(job, child.pid);
    native.assignPid(sibling, other.pid);
    // Two live sibling jobs share the same parent, so child cannot be nested into sibling.
    expect(() => native.assignPid(sibling, child.pid)).toThrow('Cannot assign the backend to its Windows job');
    native.closeJob(job);
    expect(() => native.assignPid(job, child.pid)).toThrow('Windows job already closed');
  } finally {
    native.closeJob(job);
    native.closeJob(sibling);
    if (child.exitCode === null) child.kill();
    if (other.exitCode === null) other.kill();
    await closed;
  }
});
