import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { access } from 'node:fs/promises';
import { join } from 'node:path';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { Backend } from '../dist/main/backend.js';
import { DiagnosticLog } from '../dist/main/system.js';
import { modelName, topicTitle, turns } from './mock-openai.mjs';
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
  const send = (id, text, topic) => backend.request('send', { message_id: id, text, topic });
  const finished = (turn, topic) => event('turn_finished', (frame) => frame.turn === turn && (topic == null || frame.topic === topic));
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
  assert.equal(ready.protocol, 3);
  assert.equal(ready.model, modelName);
  assert.equal(ready.config_path, fixture.config);
  assert.equal(ready.data_dir, fixture.data);
  assert.equal(ready.tape, 'desktop');
  assert.equal(ready.timezone, '+08:00');
  assert.deepEqual(ready.features, { shell: 'ask', claude_code: false, mcp: false, sleep_idle_minutes: 0 });
  assert.ok(channels.channels.some(({ name }) => name === 'desktop'));
  const { channels: summaries, ...status } = await backend.request('status');
  assert.deepEqual(status, ready);
  assert.ok(summaries.some(({ name }) => name === 'desktop'));

  await send('plain', turns.plain);
  assert.deepEqual(await event('routed', (frame) => frame.message_id === 'plain'), {
    event: 'routed', message_id: 'plain', topic: 1, title: turns.plain, how: 'auto',
  });
  await event('reasoning', (frame) => frame.turn === 'plain' && frame.delta === turns.reasoning);
  await event('text', (frame) => frame.turn === 'plain' && frame.delta === turns.firstDelta);
  assert.deepEqual((await backend.request('state')).turns, [{ turn: 'plain', topic: 1 }]);
  fixture.mock.releasePlain();
  await event('text', (frame) => frame.turn === 'plain' && frame.delta === turns.lastDelta);
  assert.deepEqual(await finished('plain'), {
    event: 'turn_finished', turn: 'plain', topic: 1, text: turns.firstDelta + turns.lastDelta, error: null, cancelled: false,
  });
  await event('topic', (frame) => frame.id === 1 && frame.title === topicTitle);

  await send('allow', turns.allow);
  const allow = await event('prompt');
  assert.ok(allow.html.includes(turns.command));
  assert.equal(allow.topic, 1);
  assert.equal(allow.topic_title, topicTitle);
  assert.deepEqual(allow.source, { turn: 'allow' });
  assert.equal(allow.buttons.flat().find(({ label }) => label === '允许')?.data, 'allow');
  assert.deepEqual(await backend.request('prompts'), { prompts: [allow] });
  await backend.request('answer', { prompt_id: allow.prompt_id, button: 'allow' });
  assert.match((await event('prompt_closed', (frame) => frame.prompt_id === allow.prompt_id)).html, /已允许/);
  const allowed = await event('tool_finished', (frame) => frame.turn === 'allow');
  assert.equal(allowed.is_error, false);
  assert.match(allowed.output, /exit code: 0\nstdout:\ncortana-e2e\b/);
  assert.equal((await finished('allow')).text, `命令输出：${turns.commandOutput}`);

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

  await send('slow', turns.slow, 1);
  await event('text', (frame) => frame.turn === 'slow' && frame.delta === turns.slowDelta);
  await send('parallel', turns.parallel, 'new');
  const parallel = await event('turn_started', (frame) => frame.turn === 'parallel');
  await event('text', (frame) => frame.turn === 'parallel' && frame.delta === turns.parallelDelta);
  assert.deepEqual((await backend.request('state')).turns, [{ turn: 'slow', topic: 1 }, { turn: 'parallel', topic: parallel.topic }]);
  const active = (await backend.request('topics', { include_dormant: false })).topics;
  assert.equal(active.find(({ id }) => id === parallel.topic)?.state, 'running');
  assert.equal(active.find(({ id }) => id === 1)?.title, topicTitle);

  const moved = await backend.request('retopic', { message_id: 'slow', topic: 'new' });
  assert.notEqual(moved.topic, 1);
  assert.notEqual(moved.topic, parallel.topic);
  const stopped = await finished('slow', 1);
  assert.equal(stopped.cancelled, true);
  assert.equal(stopped.error, null);
  const routed = await event('routed', (frame) => frame.message_id === 'slow' && frame.how === 'moved');
  assert.equal(routed.topic, moved.topic);
  const next = await event('turn_started', (frame) => frame.turn === 'slow' && frame.topic === moved.topic);
  assert.ok(events.indexOf(stopped) < events.indexOf(routed) && events.indexOf(routed) < events.indexOf(next));
  await waitFor('stream from the moved turn', () => events.slice(events.indexOf(next) + 1)
    .find((frame) => frame.event === 'text' && frame.turn === 'slow' && frame.delta === turns.slowDelta));

  await assert.rejects(backend.request('stop', { turn: 'slow', topic: moved.topic }), /supply turn or topic/);
  assert.deepEqual(await backend.request('stop', { topic: parallel.topic }), { stopped: ['parallel'] });
  assert.equal((await finished('parallel')).cancelled, true);
  assert.deepEqual((await backend.request('state')).turns, [{ turn: 'slow', topic: moved.topic }]);
  await send('queued', turns.queued, 'auto');
  assert.equal((await event('routed', (frame) => frame.message_id === 'queued')).topic, 1);
  assert.equal((await finished('queued')).text, turns.queuedReply);
  assert.deepEqual(await backend.request('stop'), { stopped: ['slow'] });
  assert.equal((await finished('slow', moved.topic)).cancelled, true);
  assert.deepEqual(await backend.request('state'), { busy: false, queued: 0, sleeping: false, tasks_running: 0, turns: [] });

  const { tapes } = await backend.request('tapes');
  assert.ok(tapes.some((tape) => tape.name === 'desktop' && tape.entries > 0));
  const { hits } = await backend.request('transcript_search', { query: turns.keyword, tape: 'desktop' });
  const hit = hits.find(({ role, text }) => role === 'assistant' && text.includes(turns.keyword));
  assert.ok(hit);
  const { entries } = await backend.request('transcript_read', { tape: hit.tape, from: hit.id, limit: 1 });
  assert.equal(entries[0]?.id, hit.id);
  assert.equal(entries[0]?.text, turns.firstDelta + turns.lastDelta);
  const { items } = await backend.request('history', { limit: 50 });
  assert.ok(items.some(({ role, text, topic }) => role === 'cortana' && text === turns.queuedReply && topic === 1));
  const movedHistory = await backend.request('history', { topic: moved.topic, limit: 4 });
  assert.ok(movedHistory.items.length > 0 && movedHistory.items.every(({ topic }) => topic === moved.topic));
  assert.ok(movedHistory.items.some(({ role, text }) => role === 'owner' && text === turns.slow));
  assert.deepEqual(await backend.request('mcp_status', { topic: moved.topic }), { enabled: false });

  const { tasks } = await backend.request('tasks');
  assert.equal(tasks.length, 1);
  assert.partialDeepStrictEqual(tasks[0], {
    id: taskId, origin: 'cli', prompt: taskPrompt, start: 'at', every_minutes: 1440,
    created: tasks[0].created, next: tasks[0].next, running: false, cancellable: false,
    thread: null, topic: null, topic_title: null,
  });
  await assert.rejects(backend.request('task_cancel', { id: taskId }), /terminal|origin|conversation|cli|来源|终端/i);
  const { summary } = await backend.request('sleep');
  assert.match(summary, /Fixture memory consolidation finished\./);
  assert.ok(fixture.mock.requests.includes('topic') && fixture.mock.requests.includes('compact'));
  assert.ok(fixture.mock.requests.includes('topic-multiple') && fixture.mock.requests.includes('title'));
  assert.ok(fixture.mock.requests.includes('dream') && !fixture.mock.requests.includes('invalid'));

  await backend.stop();
  assert.equal(backend.state.phase, 'exited');
  assert.equal(backend.state.error, '后端已退出（退出码 0）');
  assert.equal(running(pid), false);
});
