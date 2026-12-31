// Minimal ACP peer used by the real backend test. Runs under Node on Windows and Unix.
import assert from 'node:assert/strict';
import { realpathSync, writeFileSync } from 'node:fs';
import { createInterface } from 'node:readline';

assert.deepEqual(process.argv.slice(2), ['--profile', 'acp']);
assert.equal(process.env.DSH_PERMISSION_MODE, 'read-only');
const input = createInterface({ input: process.stdin })[Symbol.asyncIterator]();
const read = async () => JSON.parse((await input.next()).value);
const send = (frame) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', ...frame }) + '\n');
const sessionId = 'harness-1';
const reply = (request, result) => send({ id: request.id, result });
const update = (update, id = sessionId) => send({ method: 'session/update', params: { sessionId: id, update } });
const permission = async (id, target) => {
  send({ id, method: 'session/request_permission', params: {
    sessionId: target, toolCall: { toolCallId: 'op' },
    options: [
      { kind: 'allow_always', optionId: 'never' },
      { kind: 'reject_once', optionId: 'no' },
      { kind: 'allow_once', optionId: 'yes' },
    ],
  } });
  const response = await read();
  assert.equal(response.id, id);
  return response.result.outcome;
};

const hello = await read();
assert.equal(hello.method, 'initialize');
assert.equal(hello.params.protocolVersion, 1);
reply(hello, { protocolVersion: 1, agentCapabilities: { sessionCapabilities: { resume: {}, close: {} } } });
const open = await read();
assert.deepEqual(open.params.mcpServers, []);
assert.equal(realpathSync(open.params.cwd), realpathSync(process.cwd()));
const resume = open.method === 'session/resume';
if (resume) assert.equal(open.params.sessionId, sessionId);
else assert.equal(open.method, 'session/new');
reply(open, resume ? {} : { sessionId });
const prompt = await read();
assert.equal(prompt.method, 'session/prompt');
assert.equal(prompt.params.sessionId, sessionId);
const action = prompt.params.prompt[0].text;
assert.equal(resume, action !== 'start');
writeFileSync('runtime.pid', String(process.pid));
if (action === 'failure') {
  process.stderr.write('PRIVATE_STDERR');
  send({ id: prompt.id, error: { code: -32000, message: 'PRIVATE_MODEL_RESPONSE' } });
  const close = await read();
  assert.equal(close.method, 'session/close');
  reply(close, {});
  process.exitCode = 1;
  process.stdin.destroy();
} else {
  update({ sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: 'private thought' } });
  update({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'wrong session' } }, 'other');
  update({ sessionUpdate: 'tool_call', toolCallId: 'op', title: 'write', rawInput: {
    file_path: 'sample.txt', content: 'private file body', sandbox_permissions: 'workspace-write',
  } });
  // A server request can reuse a client ID. Cross-session and replayed approvals must fail closed.
  assert.deepEqual(await permission(prompt.id, 'other'), { outcome: 'cancelled' });
  const selected = await permission(21, sessionId);
  assert.deepEqual(selected, { outcome: 'selected', optionId: resume ? 'no' : 'yes' });
  assert.deepEqual(await permission(22, sessionId), { outcome: 'cancelled' });
  update({ sessionUpdate: 'tool_call_update', toolCallId: 'op', status: resume ? 'failed' : 'completed' });
  update({ sessionUpdate: 'usage_update', used: 321, size: 4096 });
  for (const text of ['reply ', action]) update({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text } });
  reply(prompt, { stopReason: 'end_turn' });
  const close = await read();
  assert.equal(close.method, 'session/close');
  assert.equal(close.params.sessionId, sessionId);
  writeFileSync('closed-' + action, 'yes');
  reply(close, {});
}
