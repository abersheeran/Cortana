#!/usr/bin/env node
// Compare one Peekaboo 4.9.10 MCP process (global mutation gate) with two
// independent processes (observed ~/.peekaboo/desktop-mutation-watermark.lock
// contention). Compare overlap with the native run printed by --mac.
// Only target these synthetic windows. Do not start an extension or a daemon.
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs';
import { join } from 'node:path';
import readline from 'node:readline';
import { command, compile, root, synthetic } from './macos-synthetic/fixtures.mjs';

class McpClient {
  constructor(cmd, args, env = {}) {
    this.proc = spawn(cmd, args, {
      env: { ...process.env, ...env },
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    this.nextId = 1;
    this.pending = new Map();
    this.stderr = '';
    this.proc.stderr.on('data', d => { this.stderr += d.toString(); });
    const rl = readline.createInterface({ input: this.proc.stdout });
    rl.on('line', line => {
      if (!line.trim()) return;
      try {
        const msg = JSON.parse(line);
        if (msg.id && this.pending.has(msg.id)) {
          const { resolve, reject } = this.pending.get(msg.id);
          this.pending.delete(msg.id);
          if (msg.error) reject(new Error(JSON.stringify(msg.error)));
          else resolve(msg.result);
        }
      } catch {}
    });
  }

  request(method, params = {}) {
    const id = this.nextId++;
    const payload = JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n';
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`Timeout on ${method}`));
      }, 25000);
      this.pending.set(id, {
        resolve: val => { clearTimeout(timer); resolve(val); },
        reject: err => { clearTimeout(timer); reject(err); },
      });
      this.proc.stdin.write(payload);
    });
  }

  async init() {
    await this.request('initialize', {
      protocolVersion: '2024-11-05',
      capabilities: {},
      clientInfo: { name: 'cortana-probe', version: '1.0' },
    });
    this.proc.stdin.write(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }) + '\n');
  }

  async callTool(name, args) {
    const t0 = Date.now();
    const res = await this.request('tools/call', { name, arguments: args });
    const t1 = Date.now();
    return { t0, t1, res };
  }

  async close() {
    if (this.proc.exitCode !== null || this.proc.signalCode || !this.proc.pid) return;
    const exit = once(this.proc, 'exit');
    this.proc.stdin.end();
    const timer = setTimeout(() => this.proc.kill('SIGTERM'), 1500);
    const kill = setTimeout(() => this.proc.kill('SIGKILL'), 3500);
    try { await exit; } finally { clearTimeout(timer); clearTimeout(kill); }
  }
}

function parseInspect(res) {
  const txt = (res?.content ?? []).map(c => c.text ?? '').join('\n');
  const m = txt.match(/Snapshot ID:\s*([A-Za-z0-9_-]+)/i) || txt.match(/"snapshot_id"\s*:\s*"([^"]+)"/);
  const snapshotId = m ? m[1] : null;
  const findElem = label => {
    for (const line of txt.split('\n')) {
      if (line.includes(label)) {
        const idm = line.match(/\b(elem_\d+)\b/);
        const pos = line.match(/at \((\d+),\s*(\d+)\) size (\d+)x(\d+)/);
        if (idm) {
          return {
            id: idm[1],
            x: pos ? Number(pos[1]) : null,
            y: pos ? Number(pos[2]) : null,
            w: pos ? Number(pos[3]) : null,
            h: pos ? Number(pos[4]) : null,
          };
        }
      }
    }
    return null;
  };
  return {
    snapshotId,
    text: txt,
    btnOne: findElem('BtnOne'),
    btnTwo: findElem('BtnTwo'),
    inputEl: findElem('MarkerInput'),
    padEl: findElem('DragPad'),
  };
}

async function freshSnap(mcp, winInfo) {
  const r = await mcp.callTool('inspect_ui', {
    app_target: `PID:${winInfo.pid}`,
    window_id: winInfo.window_id,
    include_elements: true,
    fresh: true,
  });
  return { ...r, parsed: parseInspect(r.res) };
}

async function runLane(mcp, winInfo, marker, label) {
  const trace = [];

  // Step 1: Drag across DragPad (using exact screen coords above BtnOne inside this window)
  const s1 = await freshSnap(mcp, winInfo);
  trace.push({ step: 'snap1', t0: s1.t0, t1: s1.t1, snapshotId: s1.parsed.snapshotId, isError: s1.res?.isError, err: s1.res?.isError ? s1.parsed.text.slice(0, 200) : undefined });
  if (s1.parsed.snapshotId && s1.parsed.btnOne?.x != null) {
    const x1 = s1.parsed.btnOne.x + 30;
    const y1 = s1.parsed.btnOne.y - 110;
    const x2 = s1.parsed.btnOne.x + 280;
    const y2 = s1.parsed.btnOne.y - 60;
    const d = await mcp.callTool('drag', {
      snapshot: s1.parsed.snapshotId,
      from_coords: `${x1},${y1}`,
      to_coords: `${x2},${y2}`,
      duration: 900,
      steps: 24,
      foreground: false,
    });
    trace.push({ step: 'drag', t0: d.t0, t1: d.t1, isError: d.res?.isError, out: (d.res?.content?.[0]?.text ?? '').slice(0, 220) });
  }

  // Step 2: Click BtnOne
  const s2 = await freshSnap(mcp, winInfo);
  trace.push({ step: 'snap2', t0: s2.t0, t1: s2.t1, snapshotId: s2.parsed.snapshotId, isError: s2.res?.isError });
  if (s2.parsed.snapshotId && s2.parsed.btnOne?.id) {
    const c1 = await mcp.callTool('click', {
      snapshot: s2.parsed.snapshotId,
      on: s2.parsed.btnOne.id,
      background: true,
    });
    trace.push({ step: 'click_btn1', t0: c1.t0, t1: c1.t1, isError: c1.res?.isError, out: (c1.res?.content?.[0]?.text ?? '').slice(0, 180) });
  }

  // Step 3: Click BtnTwo
  const s3 = await freshSnap(mcp, winInfo);
  trace.push({ step: 'snap3', t0: s3.t0, t1: s3.t1, snapshotId: s3.parsed.snapshotId, isError: s3.res?.isError });
  if (s3.parsed.snapshotId && s3.parsed.btnTwo?.id) {
    const c2 = await mcp.callTool('click', {
      snapshot: s3.parsed.snapshotId,
      on: s3.parsed.btnTwo.id,
      background: true,
    });
    trace.push({ step: 'click_btn2', t0: c2.t0, t1: c2.t1, isError: c2.res?.isError, out: (c2.res?.content?.[0]?.text ?? '').slice(0, 180) });
  }

  // Step 4: Type distinct marker slowly into MarkerInput (also test set_value fallback if type needs responder)
  const s4 = await freshSnap(mcp, winInfo);
  trace.push({ step: 'snap4', t0: s4.t0, t1: s4.t1, snapshotId: s4.parsed.snapshotId, isError: s4.res?.isError });
  if (s4.parsed.snapshotId && s4.parsed.inputEl?.id) {
    const ty = await mcp.callTool('type', {
      snapshot: s4.parsed.snapshotId,
      on: s4.parsed.inputEl.id,
      text: marker,
      delay: 45,
    });
    trace.push({ step: 'type', t0: ty.t0, t1: ty.t1, isError: ty.res?.isError, out: (ty.res?.content?.[0]?.text ?? '').slice(0, 220) });
  }

  return { label, trace };
}

function makeWorkerEnv(baseDir) {
  const home = `${baseDir}/home`;
  const tmp = `${baseDir}/tmp`;
  const cfg = `${baseDir}/cfg`;
  fs.mkdirSync(`${home}/.peekaboo`, { recursive: true });
  fs.mkdirSync(tmp, { recursive: true });
  fs.mkdirSync(cfg, { recursive: true });
  return {
    HOME: home,
    TMPDIR: tmp,
    PEEKABOO_CONFIG_DIR: cfg,
    PEEKABOO_CAPTURE_ENGINE: 'classic',
    PEEKABOO_VISUAL_FEEDBACK: '0',
  };
}


const binary = '/opt/homebrew/Cellar/peekaboo/4.9.10/bin/peekaboo';
async function runMode(mode, dual) {
  const stage = fs.mkdtempSync(join(root,'.subagent-real-'));
  try {
    compile(stage);
    if (process.argv.includes('--compile-only')) return;
    fs.accessSync(binary,fs.constants.X_OK);
    await synthetic(stage, async ([a,b]) => {
      const start = name => new McpClient(binary,['mcp','--no-remote'],makeWorkerEnv(join(stage,name)));
      const first = start('first');
      const second = dual ? start('second') : first;
      const clients = [...new Set([first,second])];
      try {
        await Promise.all(clients.map(c=>c.init()));
        const lanes=await Promise.all([runLane(first,a,'ALPHA_MARK_7391','A'),runLane(second,b,'BETA_MARK_4826','B')]);
        return {mode,lanes,watermarkLockMentioned:clients.some(c=>c.stderr.includes('desktop-mutation-watermark.lock'))};
      } finally { await Promise.all(clients.map(c=>c.close())); }
    });
  } finally { fs.rmSync(stage,{recursive:true,force:true}); }
}
await runMode('single_mcp',false);
if (!process.argv.includes('--compile-only')) {
  await runMode('dual_isolated_mcp',true);
  command(process.execPath,['scripts/verify-subagent-real.mjs','--mac']);
}
