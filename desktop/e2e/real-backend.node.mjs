import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';

function assertPrivateAcl(path) {
  const descriptor = execFileSync(join(process.env.SystemRoot, 'System32/WindowsPowerShell/v1.0/powershell.exe'), [
    '-NoProfile', '-NonInteractive', '-Command', '[System.IO.File]::GetAccessControl($env:CORTANA_TEST_FILE).GetSecurityDescriptorSddlForm([System.Security.AccessControl.AccessControlSections]::Access)',
  ], { env: { ...process.env, CORTANA_TEST_FILE: path }, windowsHide: true, encoding: 'utf8' });
  assert.match(descriptor, /D:P/);
  assert.match(descriptor, /;;;OW\)/);
  assert.doesNotMatch(descriptor, /;;;(?:WD|BU|AU)\)/);
}

import { existsSync } from 'node:fs';
import { access, mkdtemp, readFile, readdir, rm, stat, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { editConfiguration } from '../dist/main/configuration.js';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { Backend } from '../dist/main/backend.js';
import { DiagnosticLog } from '../dist/main/system.js';
import { modelName, turns } from './mock-openai.mjs';
import { createRealFixture, releaseBinary, releaseMissing, running, taskId, taskPrompt } from './real-fixture.mjs';

async function waitFor(label, read) {
  const deadline = Date.now() + 7000;
  do {
    const value = read();
    if (value) return value;
    await delay(20);
  } while (Date.now() < deadline);
  assert.fail(`Timed out waiting for ${label}`);
}

test('real backend speaks NDJSON through Backend and shuts down cleanly', {
  skip: !existsSync(releaseBinary) && releaseMissing,
  timeout: 40_000,
}, async (t) => {
  const fixture = await createRealFixture();
  const events = [];
  const log = new DiagnosticLog(join(fixture.root, 'backend.log'));
  const backend = new Backend(fixture.config, log, (update) => {
    if (update.type === 'event') events.push(update.event);
  });
  const event = (name, matches = () => true) =>
    waitFor(name, () => events.find((frame) => frame.event === name && matches(frame)));
  const send = (id, text) => backend.request('send', { message_id: id, text });
  const finished = (turn) => event('turn_finished', (frame) => frame.turn === turn);
  const steps = (turn) => events.filter((frame) => frame.turn === turn && frame.event.startsWith('step_'));
  let pid;
  t.after(async () => {
    try {
      await backend.stop();
      if (pid) assert.equal(running(pid), false);
    } finally {
      await fixture.close();
    }
    await assert.rejects(access(fixture.root), { code: 'ENOENT' });
  });

  backend.start(releaseBinary, fixture.config, fixture.root, fixture.env);
  pid = backend.state.pid;
  const state = await waitFor('backend startup', () => backend.state.phase !== 'starting' && backend.state);
  assert.equal(state.phase, 'ready', state.error ?? undefined);
  assert.ok(pid && running(pid));
  const { event: _, channels, ...ready } = await event('ready');
  assert.equal(ready.protocol, 4);
  assert.equal(ready.model, modelName);
  assert.equal(ready.config_path, fixture.config);
  assert.equal(ready.data_dir, fixture.data);
  assert.equal(ready.tape, 'desktop');
  assert.equal(ready.timezone, '+08:00');
  const layerfs = ready.features.code_agent.layerfs;
  assert.equal(layerfs.enabled, false);
  assert.equal(typeof layerfs.available, 'boolean');
  assert.deepEqual(ready.features, {
    reply_to: true, bypass: false, shell: 'ask', files: 'auto', claude_code: false, codex: false, dsh: false, mcp: false, sleep_idle_minutes: 0,
    code_agent: { layerfs, configured_default: null, default: null, agents: [
      { id: 'claude_code', label: 'Claude Code', enabled: false, approval: null },
      { id: 'codex', label: 'Codex', enabled: false, approval: null },
      { id: 'dsh', label: 'DeepSeek Harness', enabled: false, approval: null },
    ] },
  });
  assert.ok(channels.channels.some(({ name }) => name === 'desktop'));
  const { channels: summaries, ...status } = await backend.request('status');
  assert.deepEqual(status, ready);
  assert.deepEqual(await backend.request('code_sessions'), {
    enabled: false, default_agent: null, sessions: [],
    agents: ready.features.code_agent.agents.map(({ id, label, enabled }) => ({ id, label, enabled })),
  });
  assert.deepEqual(await backend.request('claude_sessions'), { enabled: false, sessions: [] });
  assert.ok(summaries.some(({ name }) => name === 'desktop'));

  await send('plain', turns.plain);
  assert.deepEqual(await event('turn_started', (frame) => frame.turn === 'plain'), {
    event: 'turn_started', turn: 'plain',
  });
  await event('reasoning', (frame) => frame.turn === 'plain' && frame.delta === turns.reasoning);
  await event('text', (frame) => frame.turn === 'plain' && frame.delta === turns.firstDelta);
  assert.deepEqual((await backend.request('state')).turns, ['plain']);
  fixture.mock.releasePlain();
  await event('text', (frame) => frame.turn === 'plain' && frame.delta === turns.lastDelta);
  assert.deepEqual(await finished('plain'), {
    event: 'turn_finished', turn: 'plain', text: turns.firstDelta + turns.lastDelta, error: null, cancelled: false,
  });
  const plainFrames = events.filter(({ turn, event }) => turn === 'plain' &&
    ['step_started', 'reasoning', 'text', 'step_finished', 'turn_finished'].includes(event));
  assert.deepEqual(plainFrames.map(({ event, step }) => [event, step]), [
    ['step_started', 1], ['reasoning', 1], ['text', 1], ['text', 1], ['step_finished', 1], ['turn_finished', undefined],
  ]);
  assert.partialDeepStrictEqual(steps('plain')[1], {
    status: 'done', usage: { input_tokens: 30, output_tokens: 12 },
  });
  assert.ok(Number.isInteger(steps('plain')[1].llm_duration_ms));

  await send('allow', turns.allow);
  const allow = await event('prompt');
  assert.ok(allow.html.includes(turns.command));
  assert.ok(!Object.hasOwn(allow, 'topic') && !Object.hasOwn(allow, 'topic_title'));
  assert.doesNotMatch(allow.html, /话题|〔/);
  assert.deepEqual(allow.source, { turn: 'allow' });
  assert.equal(allow.buttons.flat().find(({ label }) => label === '允许')?.data, 'allow');
  assert.deepEqual(await backend.request('prompts'), { prompts: [allow] });
  await backend.request('answer', { prompt_id: allow.prompt_id, button: 'allow' });
  assert.match((await event('prompt_closed', (frame) => frame.prompt_id === allow.prompt_id)).html, /已允许/);
  const allowed = await event('tool_finished', (frame) => frame.turn === 'allow');
  const startedTool = await event('tool_started', (frame) => frame.turn === 'allow');
  assert.equal(startedTool.arguments, JSON.stringify({ command: turns.command }));
  assert.equal(startedTool.step, 1);
  assert.equal(allowed.step, 1);
  assert.ok(allowed.at >= startedTool.at && Number.isInteger(allowed.duration_ms));
  assert.equal(allowed.is_error, false);
  assert.match(allowed.output, /exit code: 0\nstdout:\ncortana-e2e\b/);
  assert.equal((await finished('allow')).text, `命令输出：${turns.commandOutput}`);
  assert.deepEqual(steps('allow').map(({ event, step, compacted, status }) => [event, step, compacted, status]), [
    ['step_started', 1, undefined, undefined], ['step_updated', 1, undefined, undefined],
    ['step_finished', 1, undefined, 'done'],
    ['step_started', 2, true, undefined], ['step_finished', 2, undefined, 'done'],
  ]);

  const metrics = steps('allow')[1];
  assert.ok(events.indexOf(metrics) < events.indexOf(startedTool));
  assert.ok(Number.isInteger(metrics.llm_duration_ms));
  assert.deepEqual(metrics.usage, { input_tokens: 85, output_tokens: 15 });

  await send('deny', turns.deny);
  const deny = await event('prompt', (frame) => frame.prompt_id !== allow.prompt_id);
  await backend.request('answer', { prompt_id: deny.prompt_id, text: turns.denial });
  assert.ok((await event('prompt_closed', (frame) => frame.prompt_id === deny.prompt_id)).html.includes(`已拒绝：${turns.denial}`));
  const denied = await event('tool_finished', (frame) => frame.turn === 'deny');
  assert.equal(denied.is_error, true);
  assert.ok(denied.output.includes(turns.denial));
  assert.doesNotMatch(denied.output, /stdout:/);
  assert.equal((await finished('deny')).text, `命令未执行：${turns.denial}`);
  assert.deepEqual(await backend.request('prompts'), { prompts: [] });

  for (const [id, input, delta] of [
    ['slow', turns.slow, turns.slowDelta],
    ['parallel', turns.parallel, turns.parallelDelta],
    ['third', turns.third, turns.thirdDelta],
    ['fourth', turns.fourth, turns.fourthDelta],
  ]) {
    await send(id, input);
    await event('text', (frame) => frame.turn === id && frame.delta === delta);
  }
  const active = {
    busy: true, queued: 0, sleeping: false, tasks_running: 0, turns: ['fourth', 'parallel', 'slow', 'third'],
  };
  assert.deepEqual(await backend.request('state'), active);
  await send('cancel-queue', '/mcp');
  assert.deepEqual(await backend.request('state'), { ...active, queued: 1 });
  assert.deepEqual(await backend.request('stop', { turn: 'cancel-queue' }), { stopped: ['cancel-queue'] });
  assert.equal((await finished('cancel-queue')).cancelled, true);
  assert.deepEqual(steps('cancel-queue'), []);
  assert.ok(!events.some(({ event, turn }) => event === 'turn_started' && turn === 'cancel-queue'));
  assert.deepEqual(await backend.request('state'), active);

  await send('global-queue', '/start');
  assert.deepEqual(await backend.request('state'), { ...active, queued: 1 });
  assert.deepEqual(await backend.request('stop', { turn: 'parallel' }), { stopped: ['parallel'] });
  assert.equal((await finished('parallel')).cancelled, true);
  assert.deepEqual(await backend.request('state'), { ...active, queued: 1, turns: ['fourth', 'slow', 'third'] });
  assert.deepEqual(await backend.request('stop'), { stopped: ['fourth', 'global-queue', 'slow', 'third'] });
  for (const turn of ['fourth', 'global-queue', 'slow', 'third']) assert.equal((await finished(turn)).cancelled, true);
  assert.deepEqual(steps('global-queue'), []);
  assert.ok(!events.some(({ event, turn }) => event === 'turn_started' && turn === 'global-queue'));
  for (const turn of active.turns) {
    assert.deepEqual(steps(turn).map(({ event, step, status }) => [event, step, status]), [
      ['step_started', 1, undefined], ['step_finished', 1, 'interrupted'],
    ]);
  }
  assert.deepEqual(await backend.request('state'), { busy: false, queued: 0, sleeping: false, tasks_running: 0, turns: [] });
  await send('queued', turns.queued);
  assert.equal((await finished('queued')).text, turns.queuedReply);

  const { tapes } = await backend.request('tapes');
  assert.ok(tapes.some((tape) => tape.name === 'desktop' && tape.entries > 0));
  const { hits } = await backend.request('transcript_search', { query: turns.keyword, tape: 'desktop' });
  const hit = hits.find(({ role, text }) => role === 'assistant' && text.includes(turns.keyword));
  assert.ok(hit);
  const { entries } = await backend.request('transcript_read', { tape: hit.tape, from: hit.id, limit: 1 });
  assert.equal(entries[0]?.id, hit.id);
  assert.equal(entries[0]?.text, turns.firstDelta + turns.lastDelta);
  assert.ok(tapes.every(({ name }) => !name.includes('~')));
  const other = (await backend.request('transcript_search', { query: turns.parallel, tape: 'desktop' })).hits
    .find(({ role, text }) => role === 'user' && text === turns.parallel);
  assert.ok(other);
  assert.equal(other.tape, 'desktop');
  const following = await backend.request('transcript_read', { tape: other.tape, from: other.id, limit: 1 });
  assert.equal(following.entries[0]?.id, other.id);
  assert.equal(following.entries[0]?.text, turns.parallel);
  const earlier = await backend.request('transcript_read', { tape: other.tape, before: other.id, limit: 1 });
  assert.ok(earlier.entries[0]?.id < other.id);
  assert.equal(earlier.more_after, true);
  const { items } = await backend.request('history', { limit: 50 });
  const plainReply = items.find(({ role, text }) => role === 'cortana' && text === turns.firstDelta + turns.lastDelta);
  assert.equal(plainReply?.trace?.steps[0].reasoning, turns.reasoning);
  assert.deepEqual(plainReply.trace.usage, { input_tokens: 30, output_tokens: 12 });
  const shell = items.find(({ text }) => text === `命令输出：${turns.commandOutput}`);
  assert.deepEqual(shell?.tools, [{ name: 'shell', is_error: false }]);
  assert.deepEqual(shell.trace.usage, { input_tokens: 120, output_tokens: 24 });
  assert.equal(shell.trace.steps[0].reasoning, turns.shellReasoning);
  assert.equal(shell.trace.steps[0].note, turns.shellNote);
  assert.equal(shell.trace.steps[0].tools[0].arguments, startedTool.arguments);
  assert.equal(shell.trace.steps[0].tools[0].output, allowed.output);
  assert.ok(Number.isInteger(shell.trace.steps[0].tools[0].duration_ms));
  assert.equal(shell.trace.steps[1].compacted, true);
  assert.ok(!items.some(({ text }) => text === turns.shellNote));
  const simple = items.find(({ role, text }) => role === 'cortana' && text === turns.queuedReply);
  assert.ok(simple && !Object.hasOwn(simple, 'trace'));
  assert.ok(items.some(({ role, text }) => role === 'owner' && text === turns.parallel));
  assert.doesNotMatch(JSON.stringify({ items, events }), /"(?:topic|topic_title|run_id|thread)"|话题|〔/);
  assert.deepEqual(await backend.request('mcp_status'), { enabled: false });

  const { tasks } = await backend.request('tasks');
  assert.equal(tasks.length, 1);
  assert.partialDeepStrictEqual(tasks[0], {
    id: taskId, origin: 'cli', prompt: taskPrompt, start: 'at', every_minutes: 1440,
    created: tasks[0].created, next: tasks[0].next, running: false, cancellable: false,
    pending_delivery: false,
  });
  assert.ok(['thread', 'topic', 'topic_title'].every((name) => !Object.hasOwn(tasks[0], name)));
  await assert.rejects(backend.request('task_cancel', { id: taskId }), /terminal|origin|conversation|cli|来源|终端/i);
  const { summary } = await backend.request('sleep');
  assert.match(summary, /Fixture memory consolidation finished\./);
  assert.ok(fixture.mock.requests.includes('topic') && fixture.mock.requests.includes('compact'));
  assert.ok(fixture.mock.requests.includes('topic-multiple') && fixture.mock.requests.includes('title'));
  assert.ok(events.every(({ event }) => event !== 'routed' && event !== 'topic'));
  assert.ok(fixture.mock.requests.includes('dream') && !fixture.mock.requests.includes('invalid'));

  await backend.stop();
  assert.equal(backend.state.phase, 'exited');
  assert.equal(backend.state.error, '后端已退出（退出码 0）');
  assert.equal(running(pid), false);

  backend.start(releaseBinary, fixture.config, fixture.root, fixture.env);
  pid = backend.state.pid;
  const restarted = await waitFor('backend restart', () => backend.state.phase !== 'starting' && backend.state);
  assert.equal(restarted.phase, 'ready', restarted.error ?? undefined);
  const replay = await backend.request('history', { limit: 50 });
  assert.deepEqual(replay.items.find(({ id }) => id === plainReply.id)?.trace, plainReply.trace);
  assert.deepEqual(replay.items.find(({ id }) => id === shell.id)?.trace, shell.trace);
});

test('real backend accepts Desktop files, hydrates images, and replays attachment history', {
  skip: !existsSync(releaseBinary) && releaseMissing,
  timeout: 45_000,
}, async (t) => {
  const fixture = await createRealFixture();
  const events = [];
  const backend = new Backend(fixture.config, new DiagnosticLog(join(fixture.root, 'backend.log')), (update) => {
    if (update.type === 'event') events.push(update.event);
  });
  t.after(async () => {
    try { await backend.stop(); } finally { await fixture.close(); }
  });
  const start = async () => {
    backend.start(releaseBinary, fixture.config, fixture.root, fixture.env);
    const state = await waitFor('backend', () => backend.state.phase !== 'starting' && backend.state);
    assert.equal(state.phase, 'ready', state.error ?? undefined);
  };
  const finished = async (id) => {
    const end = await waitFor(id, () => events.find(({ event, turn }) => event === 'turn_finished' && turn === id));
    assert.equal(end.error, null);
    assert.equal(end.text, turns.mediaReply);
  };
  const send = (message_id, attachments, text) => backend.request('send', { message_id, attachments, text });
  const png = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGM4IScHAAK2AQU0pnWqAAAAAElFTkSuQmCC';
  const bytes = Buffer.from(png, 'base64');
  const local = join(fixture.root, 'local.png');
  await writeFile(local, bytes);
  await start();
  await assert.rejects(send('empty', []), /send text or attach a file/);
  await assert.rejects(send('too-many', Array.from({ length: 11 }, () => ({ path: local }))), /10/);
  for (const path of ['relative.txt', fixture.root, join(fixture.root, 'missing.png')]) {
    await assert.rejects(send('bad-path', [{ path }]), /绝对路径|无法读取附件/);
  }
  await assert.rejects(send('bad-base64', [{ data_base64: '%%' }]), /Base64/);

  // The caption still reaches the model when it spells an application command.
  const { attachments } = await send('images', [
    { path: local }, { name: '../截图.png', mime_type: 'image/png', data_base64: png },
  ], '/dream');
  await finished('images');
  assert.deepEqual(attachments.map(({ name, is_image }) => [name, is_image]), [['local.png', true], ['截图.png', true]]);
  assert.equal(attachments[0].path, local);
  const stored = attachments[1].path;
  assert.equal(dirname(stored), join(fixture.data, 'attachments'));
  assert.deepEqual(await readFile(stored), bytes);
  if (process.platform === 'win32') {
    assertPrivateAcl(stored);
  } else {
    assert.equal((await stat(stored)).mode & 0o777, 0o600);
    assert.equal((await stat(dirname(stored))).mode & 0o777, 0o700);
  }
  const vision = fixture.mock.attachmentInputs.find(({ text }) => text.startsWith('/dream'));
  assert.match(vision.text, /\[Attached files\][\s\S]*\[image attached\]/);
  assert.deepEqual(vision.images, [`data:image/png;base64,${png}`, `data:image/png;base64,${png}`]);
  assert.ok(!vision.tools.includes('send_file'));
  const visionDir = join(fixture.data, 'message-images');
  if (process.platform === 'win32') {
    for (const name of await readdir(visionDir)) assertPrivateAcl(join(visionDir, name));
  } else {
    assert.equal((await stat(visionDir)).mode & 0o777, 0o700);
  }
  assert.equal((await readdir(visionDir)).length, 2);
  assert.deepEqual(await send('images', [{ data_base64: png }], '/dream'), { attachments });
  assert.equal((await readdir(visionDir)).length, 2);

  // The actual Node-to-Rust NDJSON pipe carries a maximum-size inline file in one frame.
  const limit = 20 * 1024 * 1024;
  const large = Buffer.alloc(limit + 1, 0x61);
  const largeInput = (size) => ({ name: 'large.txt', data_base64: large.subarray(0, size).toString('base64') });
  await assert.rejects(send('oversized', [largeInput(limit + 1)]), /20 MiB/);
  const fileOnly = (await send('at-limit', [largeInput(limit)])).attachments;
  assert.equal(fileOnly[0].size, limit);
  assert.equal(fileOnly[0].is_image, false);
  await finished('at-limit');

  await backend.request('send', { message_id: 'hold-for-attachment', text: turns.mediaHold });
  await waitFor('first step to start', () => events.find(({ event, turn, delta }) =>
    event === 'text' && turn === 'hold-for-attachment' && delta === turns.mediaHoldDelta));
  const extraCaption = '补充这张截图';
  const extra = (await send('extra-image', [{ path: local }], extraCaption)).attachments;
  await waitFor('attachment interjection', () => events.find(({ event, turn, message_id }) =>
    event === 'interjected' && turn === 'hold-for-attachment' && message_id === 'extra-image'));
  fixture.mock.releaseMediaHold();
  await finished('hold-for-attachment');
  const interjection = fixture.mock.attachmentInputs.find(({ text }) => text.includes(extraCaption));
  assert.match(interjection.text, /^\[Sent while you were working/);
  assert.deepEqual(interjection.images, [`data:image/png;base64,${png}`]);

  const { items } = await backend.request('history');
  const images = items.find(({ role, text }) => role === 'owner' && text === '/dream');
  const noCaption = items.find(({ attachments }) => attachments?.[0]?.name === 'large.txt');
  assert.deepEqual(images.attachments, attachments);
  assert.equal(noCaption.text, '');
  assert.deepEqual(noCaption.attachments, fileOnly);
  assert.deepEqual(items.find(({ role, text }) => role === 'owner' && text === extraCaption).attachments, extra);
  assert.doesNotMatch(JSON.stringify(items), /image_file|data_base64|\[Attached files\]/);

  await backend.stop();
  const sqlite = await readFile(join(fixture.data, 'transcripts.db'));
  assert.equal(sqlite.includes(png), false);
  await start();
  const replay = await backend.request('history');
  assert.deepEqual(replay.items.find(({ id }) => id === images.id)?.attachments, attachments);
  assert.deepEqual(replay.items.find(({ id }) => id === noCaption.id)?.attachments, fileOnly);
});

test('Code Agent preference and session RPCs work offline across backend restarts', {
  skip: !existsSync(releaseBinary) && releaseMissing,
  timeout: 30_000,
}, async (t) => {
  const root = await mkdtemp(join(tmpdir(), 'cortana-code-agent-'));
  const config = join(root, 'config.toml');
  const env = { ...process.env, HOME: root, USERPROFILE: root, CORTANA_CONFIG: config, TMPDIR: root };
  const edit = (request) => editConfiguration(releaseBinary, config, root, env, request);
  const backend = new Backend(config, new DiagnosticLog(join(root, 'backend.log')), () => {});
  t.after(async () => {
    try { await backend.stop(); }
    finally { await rm(root, { recursive: true, force: true }); }
  });
  const start = async () => {
    backend.start(releaseBinary, config, root, env);
    const state = await waitFor('offline backend', () => backend.state.phase !== 'starting' && backend.state);
    assert.equal(state.phase, 'ready', state.error ?? undefined);
    return (await backend.request('status')).features.code_agent;
  };
  await writeFile(config, '# keep\n[model]\nname="offline"\n[sleep]\nidle_minutes=0\n[claude_code]\nargs=[]\napproval="auto"\n[codex]\nargs=["--token", "private-fixture"]\napproval="ask"\n');
  const session = { id: 'shared', title: 'fix', cwd: root, created: 1, turns: 1, context_tokens: 123, last_prompt: 'task', last_result: 'done' };
  for (const [path, last_used] of [['claude-code-sessions.json', 12], ['codex-sessions.json', 34]]) {
    await writeFile(join(root, path), JSON.stringify([{ ...session, last_used }]));
  }
  const initial = await edit({ action: 'read' });
  assert.equal(initial.snapshot.settings.codex.args, null);
  const path = ['code_agent', 'default'];
  const save = async (base, edits) => {
    const result = await edit({ action: 'save', revision: base.snapshot.revision, edits });
    assert.equal(result.ok, true, result.error);
    return result;
  };
  const selected = await save(initial, [{ path, value: 'codex' }]);
  assert.equal(selected.snapshot.settings.code_agent.default, 'codex');
  assert.match(await readFile(config, 'utf8'), /args=\["--token", "private-fixture"\]/);
  const selectedStatus = await start();
  assert.equal(selectedStatus.layerfs.enabled, false);
  assert.deepEqual(selectedStatus, { layerfs: selectedStatus.layerfs, configured_default: 'codex', default: 'codex', agents: [
    { id: 'claude_code', label: 'Claude Code', enabled: true, approval: 'auto' },
    { id: 'codex', label: 'Codex', enabled: true, approval: 'ask' },
    { id: 'dsh', label: 'DeepSeek Harness', enabled: false, approval: null },
  ] });
  const all = await backend.request('code_sessions');
  assert.equal(all.default_agent, 'codex');
  assert.deepEqual(all.sessions.map((s) => [s.agent, s.agent_label, s.id, s.last_used]), [
    ['codex', 'Codex', 'shared', 34], ['claude_code', 'Claude Code', 'shared', 12],
  ]);
  assert.equal((await backend.request('claude_sessions')).sessions.length, 1);
  const disabled = await save(selected, [{ path: ['codex'], value: null }]);
  assert.equal((await backend.request('code_sessions')).default_agent, 'codex');
  await backend.stop();
  assert.partialDeepStrictEqual(await start(), { configured_default: 'codex', default: 'claude_code' });
  assert.deepEqual((await backend.request('code_sessions')).sessions.map((s) => s.agent), ['claude_code']);
  await backend.stop();
  await save(disabled, [{ path, value: null }]);
  const saved = await readFile(config, 'utf8');
  assert.doesNotMatch(saved, /\[code_agent\]/);
  assert.match(saved, /# keep[\s\S]*args=\[\]\napproval="auto"/);
});

test('DeepSeek Harness dispatch, one-shot permissions, resume and cancellation over ACP', {
  skip: !existsSync(releaseBinary) && releaseMissing, timeout: 45_000,
}, async (t) => {
  const fixture = await createRealFixture();
  const { root, data, config, env } = fixture;
  const events = [];
  const backend = new Backend(config, new DiagnosticLog(join(root, 'backend.log')), (update) => {
    if (update.type === 'event') events.push(update.event);
  });
  t.after(async () => {
    try { await backend.stop(); }
    finally { await fixture.close(); }
  });
  const peer = fileURLToPath(new URL('./fake-dsh.mjs', import.meta.url));
  const initial = (await readFile(config, 'utf8')).replace('context_tokens = 64', 'context_tokens = 64000');
  await writeFile(config, initial + '\n[claude_code]\ncommand="unused"\n[dsh]\napproval="ask"\n' +
    'command=' + JSON.stringify(process.execPath) + '\nargs=' + JSON.stringify([peer]) + '\n');
  for (const [index, action] of ['start', 'resume', 'cancel', 'failure'].entries()) {
    const id = index + 1;
    const now = Date.now();
    const prompt = '请用 DeepSeek Harness 执行检查。Harness fixture:' + JSON.stringify({ action, cwd: root });
    await writeFile(join(data, 'tasks.json'), JSON.stringify({ next_id: id + 1, tasks: [{
      id, thread: 'desktop', origin: 'desktop', created: now, next: now, start: 'now', every_minutes: null, prompt,
    }] }));
    events.length = 0;
    backend.start(releaseBinary, config, root, env);
    if (action === 'failure') {
      await waitFor('DSH failure', () => events.some((e) => e.event === 'task_finished'));
      const history = await backend.request('history');
      const delivered = history.items.at(-1).text;
      assert.match(delivered, /DeepSeek Harness session\/prompt failed \(-32000\)/);
      const list = await backend.request('code_sessions');
      assert.equal(list.sessions[0].running, false);
      assert.doesNotMatch(JSON.stringify({ history, list, events }), /PRIVATE_MODEL_RESPONSE|PRIVATE_STDERR/);
      break;
    }
    const card = await waitFor('DSH permission', () => events.find((e) => e.event === 'prompt'));
    assert.match(card.html, /DeepSeek Harness/);
    assert.match(card.html, /sample\.txt/);
    assert.doesNotMatch(JSON.stringify(card.buttons), /always/);
    const pid = Number(await readFile(join(root, 'runtime.pid'), 'utf8'));
    const snapshot = await backend.request('tasks');
    const active = snapshot.tasks.find((task) => task.id === id).active_run;
    assert.equal(active.waiting_approval, true);
    assert.doesNotMatch(JSON.stringify(active), /private file body|private thought/);
    assert.ok(events.some((e) => e.event === 'task_tool_activity' && e.session_id === 'harness-1'));
    const list = () => backend.request('code_sessions');
    assert.equal((await list()).default_agent, 'claude_code');
    assert.equal((await list()).sessions[0].running, true);
    if (action === 'cancel') {
      assert.equal((await backend.request('task_cancel', { id })).cancelled, true);
      await waitFor('cancelled DSH process to exit', () => !running(pid));
      await waitFor('dismissed approval', () => events.some((e) => e.event === 'prompt_closed'));
    } else {
      await backend.request('answer', action === 'start'
        ? { prompt_id: card.prompt_id, button: 'allow' }
        : { prompt_id: card.prompt_id, text: 'Do not write.' });
      await waitFor('DSH completion', () => events.some((e) => e.event === 'task_finished'));
      const history = await backend.request('history');
      const delivered = history.items.at(-1).text;
      const prefix = '[Task #' + id + '] ';
      assert.ok(delivered.startsWith(prefix));
      const result = JSON.parse(delivered.slice(prefix.length));
      assert.equal(result.result, 'reply ' + action);
      assert.equal(result.status, 'success');
      assert.deepEqual(result.denied, action === 'start' ? [] : [{ tool: 'Write', reason: 'Do not write.' }]);
      assert.equal(await readFile(join(root, 'closed-' + action), 'utf8'), 'yes');
    }
    const { sessions } = await list();
    assert.equal(sessions.length, 1);
    assert.partialDeepStrictEqual(sessions[0], {
      id: 'harness-1', agent: 'dsh', agent_label: 'DeepSeek Harness', context_tokens: 321,
      turns: Math.min(id, 2), running: false, last_reply: action === 'start' ? 'reply start' : 'reply resume',
    });
    assert.equal(running(pid), false);
    await backend.stop();
  }
});
