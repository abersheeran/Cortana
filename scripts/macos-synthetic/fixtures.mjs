// Shared, disposable AppKit fixtures. Only observe the change counter, never pasteboard items.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { setTimeout as delay } from 'node:timers/promises';

export const root = fileURLToPath(new URL('../../', import.meta.url));
export function command(file, args, env = {}, capture = false) {
  const result = spawnSync(file, args, { cwd: root, env: { ...process.env, ...env },
    stdio: ['ignore', capture ? 'pipe' : 'inherit', 'inherit'], encoding: 'utf8', maxBuffer: 32 << 20 });
  if (result.error) throw result.error;
  assert.equal(result.status, 0, file + ' exited ' + (result.signal ?? result.status));
  return result.stdout;
}

export function compile(stage) {
  for (const name of ['observer', 'synthetic_window']) {
    command('swiftc', ['-module-cache-path', join(stage, 'swift-cache'),
      join(root, 'scripts/macos-synthetic', name + '.swift'), '-o',
      join(stage, name === 'observer' ? name : 'CortanaSynth')], { TMPDIR: stage });
  }
}

async function start(processes, binary, args) {
  const child = spawn(binary, args, { stdio: ['ignore', 'pipe', 'inherit'] });
  processes.push(child);
  const lines = createInterface({ input: child.stdout });
  const timer = AbortSignal.timeout(8000);
  try {
    const line = await Promise.race([
      once(lines, 'line', { signal: timer }).then(([s]) => s),
      once(child, 'exit', { signal: timer }).then(([code, sig]) => {
        throw Error(binary + ' exited before ready (' + (sig ?? code) + ')');
      }),
    ]);
    return line === 'READY' ? null : JSON.parse(line);
  } finally { lines.close(); }
}

async function stop(child) {
  if (child.exitCode !== null || child.signalCode || !child.pid) return;
  const exited = once(child, 'exit');
  child.kill('SIGTERM');
  const timer = setTimeout(() => child.kill('SIGKILL'), 2500);
  try { await exited; } finally { clearTimeout(timer); }
}
export function overlap(a, b) {
  assert.ok(a.length && b.length, 'both targets must report events');
  const merged = [a,b].flatMap((rows, lane) => rows.map(r => ({ ...r, lane }))).sort((x,y) => x.ts_ms - y.ts_ms);
  return {
    overlapMs: Math.max(0, Math.min(a.at(-1).ts_ms, b.at(-1).ts_ms) - Math.max(a[0].ts_ms,b[0].ts_ms)),
    laneSwitches: merged.filter((r,i) => i && r.lane !== merged[i-1].lane).length,
    countA: a.length, countB: b.length,
  };
}
const rows = file => readFileSync(file, 'utf8').trim().split('\n').filter(Boolean).map(JSON.parse);
export async function synthetic(stage, drive) {
  const processes = [];
  const logs = ['A','B','C'].map(lane => join(stage, lane + '.jsonl'));
  const obs = join(stage, 'observer.jsonl');
  const windows = [];
  let result;
  try {
    await start(processes, join(stage,'observer'), ['--duration','65','--out',obs]);
    for (const [i,log] of logs.entries()) {
      const extra = i === 2 ? ['--second-title', 'CortanaSynth2b'] : [];
      const w = await start(processes, join(stage,'CortanaSynth'), [
        '--title', 'CortanaSynth' + i, ...extra, '--log', log, '--x', String(80+460*i), '--y','100','--ttl','60',
      ]);
      assert.equal(w.pid,processes.at(-1).pid);
      windows.push(w);
    }
    result = await drive(windows);
    await delay(150);
  } finally {
    await Promise.all(processes.slice(1).map(stop));
    if (processes.length) await stop(processes[0]);
  }
  const observations = rows(obs);
  assert.ok(observations.length > 2 && observations.at(-1).tag === 'end');
  assert.ok(observations.every(o => o.valid), 'WindowServer observation unavailable');
  const [a,b,c] = logs.map(rows);
  const actions = events => events.filter(e => !['ready','shutdown'].includes(e.kind));
  const counts = events => Object.fromEntries([...new Set(actions(events).map(e => e.kind))].map(k => [k,events.filter(e => e.kind===k).length]));
  const first = observations[0];
  const metrics = {
    ...result, ...overlap(actions(a),actions(b)), kindsA: counts(a), kindsB: counts(b),
    finalTextA:a.at(-1).final_text, finalTextB:b.at(-1).final_text,
    finalTextC1:c.at(-1).final_text, finalTextC2:c.at(-1).second_final_text,
    buttonHitsA:a.at(-1).button_hits, buttonHitsB:b.at(-1).button_hits,
    observerSamples:observations.length,
    synthPidBecameFrontmost: observations.some(o => windows.some(w => w.pid === o.frontmost_pid)),
    pasteboardUnchanged: observations.every(o => o.pasteboard_change_count === first.pasteboard_change_count),
    cursorMaxDriftPx: Math.max(...observations.map(o => Math.hypot(o.cursor_x-first.cursor_x,o.cursor_y-first.cursor_y))),
  };
  console.log(JSON.stringify(metrics));
  assert.equal(metrics.synthPidBecameFrontmost,false);
  assert.equal(metrics.pasteboardUnchanged,true);
  assert.equal(metrics.cursorMaxDriftPx,0,'keep the physical mouse idle');
  return metrics;
}
