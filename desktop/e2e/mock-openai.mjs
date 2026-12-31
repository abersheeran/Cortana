import { once } from 'node:events';
import { createServer } from 'node:http';

export const modelName = 'cortana-e2e-model';
export const turns = {
  plain: '记住银杏这个词',
  keyword: '银杏',
  firstDelta: '记下了：',
  lastDelta: '银杏。',
  reasoning: '先记下这个关键词。',
  allow: '运行命令（允许）',
  deny: '运行命令（文字拒绝）',
  command: 'echo cortana-e2e',
  commandOutput: 'cortana-e2e',
  shellReasoning: '先核对这条命令。',
  shellNote: '我会先请求确认。',
  telegramAllow: '从 Telegram 运行命令',
  telegramCommand: 'echo cortana-e2e-telegram',
  telegramCommandOutput: 'cortana-e2e-telegram',
  denial: '先不要运行。',
  slow: '慢速回复',
  slowDelta: '正在慢慢回复。',
  parallel: '并行的慢速回复',
  parallelDelta: '另一条回复仍在运行。',
  third: '第三条校对请求',
  thirdDelta: '第三条回复正在校对。',
  fourth: '第四条独立请求',
  fourthDelta: '第四条回复正在处理。',
  queued: '排队测试',
  queuedReply: '排队消息已处理。',
  replyProgress: '先回复进展再查记忆',
  replyEarly: '正在核对银杏笔记，马上给出结论。',
  replyFinal: '银杏笔记已核对完毕。',
  stageInterject: '多步阶段汇报与插话测试',
  stageReplyEarly: '阶段消息：先同步第一步进展。',
  stageCommand: 'echo sibling-late-ok',
  stageStep2Command: 'echo pre-interject-inflight-ok',
  stageStep2Output: 'pre-interject-inflight-ok',
  interjectNote: '顺便核对第三项边界',
  interjectFinal: '三阶段与插话全部核对完成。',
  mediaReply: '收到附件。',
  mediaHold: '等待补充附件',
  mediaHoldDelta: '正在等补充。',
};
const topicTitle = '银杏记录';
const stageTopicTitle = '多步阶段测试';

function chunk(response, delta, finishReason = null) {
  const choices = [{ index: 0, delta, finish_reason: finishReason }];
  response.write(`data: ${JSON.stringify({ choices })}\n\n`);
}

function finish(response, reason = 'stop', usage) {
  chunk(response, {}, reason);
  if (usage) response.write(`data: ${JSON.stringify({ choices: [], usage })}\n\n`);
  response.end('data: [DONE]\n\n');
}

function reply(response, content, usage) {
  chunk(response, { content });
  finish(response, 'stop', usage);
}

function shellReply(result) {
  const stdout = /^exit code: 0\nstdout:\n([^\n]+)/m.exec(result)?.[1];
  const denied = /Shell approval was denied\.[\s\S]*?Reason: ([^\n]+)/.exec(result)?.[1];
  return stdout ? `命令输出：${stdout}` : denied ? `命令未执行：${denied}` : 'Shell 工具返回错误。';
}

const shellCheckpoint = 'Shell result for the reply: ';

function textOf(content) {
  if (typeof content === 'string') return content;
  return Array.isArray(content) ? content.filter(({ type }) => type === 'text').map(({ text }) => text).join('\n') : '';
}

async function complete(request, response, plain, mediaHold, stageStep2Ready, stageInterjectHold, requests, attachmentInputs, replyInputs, conversationTurns) {
  if (request.method !== 'POST' || request.url !== '/v1/chat/completions') {
    response.writeHead(404).end();
    return;
  }
  request.setEncoding('utf8');
  let body = '';
  for await (const part of request) body += part;
  const { messages, stream, tools } = JSON.parse(body);
  if (stream !== true || !Array.isArray(messages)) throw new Error('Expected streaming chat completions');
  response.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8' });

  const system = messages[0]?.role === 'system' ? messages[0].content : '';
  const judgePrompt = textOf(messages.at(-1)?.content);
  const newInput = judgePrompt.split('New message:\n').at(-1)?.trim();
  const unrelatedCrossChannelAllow = newInput === turns.allow && judgePrompt.includes(turns.telegramAllow);
  const independent = unrelatedCrossChannelAllow
    || [turns.parallel, turns.third, turns.fourth, turns.queued, turns.replyProgress, turns.stageInterject, turns.telegramAllow].includes(newInput);
  if (system.startsWith("Decide whether the owner's new message") ||
      system.startsWith('The owner sent a new message while Cortana is working')) {
    requests.push('topic');
    return reply(response, independent ? 'new' : 'continue');
  }
  if (system.startsWith("Route the owner's new message")) {
    requests.push('topic-multiple');
    if (independent) return reply(response, 'new');
    const candidates = messages.at(-1).content.split(/\nCandidate (\d+)\n/);
    const wantedTitle = newInput === turns.interjectNote ? stageTopicTitle : topicTitle;
    const match = candidates.findIndex((part, index) => index % 2 === 0 &&
      (part.startsWith('Title: ' + wantedTitle + '\n') || (newInput === turns.interjectNote && part.includes(turns.stageInterject))));
    return reply(response, match > 0 ? candidates[match - 1] : '1');
  }
  if (system.startsWith('Give this topic a title')) {
    requests.push('title');
    const text = messages.at(-1).content;
    const title = text.includes(turns.plain) ? topicTitle : text.includes(turns.stageInterject) ? stageTopicTitle : 'Separate context';
    return reply(response, title);
  }
  if (system.startsWith('Summarize the current topic')) {
    requests.push('compact');
    return reply(response, 'The owner is exercising the Cortana desktop conversation.');
  }
  if (system.startsWith('Write a checkpoint')) {
    requests.push('compact');
    const content = messages.at(-1).content;
    const records = content.split(/\n(?=\[[^\]\n]+#\d+\] |## )/);
    const shellResults = records.flatMap((record) => {
      const result = /^\[[^\]\n]+#(\d+)\] Tool (?:result|error) shell: ([\s\S]*)/.exec(record);
      return result ? [{ id: Number(result[1]), text: result[2] }] : [];
    });
    const latest = shellResults.sort((left, right) => right.id - left.id)[0];
    const next = content.includes(turns.stageStep2Command) || content.includes('stage-step2-memory') ? 'stage-after-step2'
      : content.includes(turns.stageCommand) ? 'stage-after-step1'
      : content.includes(turns.replyProgress) && content.includes('Tool result memory_search:')
      ? turns.replyFinal : latest ? shellReply(latest.text) : '';
    return reply(response, JSON.stringify({
      goal_update: null,
      pinned_add: { directives: [], facts: [] },
      pinned_supersede: [],
      pinned_retire: [],
      progress: { completed: [], ruled_out: [], open_questions: [], next_step: next ? shellCheckpoint + next : '' },
    }));
  }
  if (system.startsWith('You are consolidating your own long-term memory')) {
    requests.push('dream');
    return reply(response, 'Fixture memory consolidation finished.');
  }
  if (system.startsWith('You review one shell command')) {
    requests.push('shell-judge');
    return reply(response, 'ask');
  }

  requests.push('conversation');
  conversationTurns.push({
    system,
    tools: tools?.map(({ function: spec }) => spec.name) ?? [],
  });
  const owner = messages.findLastIndex(({ role }) => role === 'user');
  const content = messages[owner]?.content;
  const input = textOf(content);
  if (input.includes('Harness fixture:')) {
    const { action, cwd } = JSON.parse(input.split('Harness fixture:')[1].split('\n')[0]);
    const calls = messages.slice(owner + 1).filter((message) => message.role === 'tool');
    if (calls.length >= 2) return reply(response, textOf(calls.at(-1).content));
    const args = action === 'start' ? { cwd, title: 'ACP test', prompt: action } : { session: 'harness-1', prompt: action };
    const name = calls.length ? 'dsh' : 'dsh_sessions';
    chunk(response, { tool_calls: [{ index: 0, id: 'call-' + name, type: 'function',
      function: { name, arguments: JSON.stringify(calls.length ? args : { cwd }) } }] });
    return finish(response, 'tool_calls');
  }
  if (input.includes('[Desktop reply context.')) {
    replyInputs.push(messages.map(({ role, content }) => ({ role, text: textOf(content) })));
  }
  if (input.includes('[Attached files]')) {
    const images = Array.isArray(content) ? content.filter((part) => part.type === 'image_url').map((part) => part.image_url.url) : [];
    attachmentInputs.push({ text: input, images, tools: tools?.map(({ function: spec }) => spec.name) ?? [] });
    return reply(response, turns.mediaReply);
  }
  if (input === turns.mediaHold) {
    chunk(response, { content: turns.mediaHoldDelta });
    await mediaHold;
    if (!response.destroyed) {
      chunk(response, { tool_calls: [{
        index: 0, id: 'attachment-step', type: 'function', function: { name: 'task_list', arguments: '{}' },
      }] });
      finish(response, 'tool_calls');
    }
    return;
  }
  if (input.includes(turns.interjectNote) || input.includes('stage-after-step2') ||
      messages.some(({ role, tool_call_id }) => role === 'tool' && tool_call_id === 'call-stage-step2-shell')) {
    return reply(response, turns.interjectFinal, { prompt_tokens: 50, completion_tokens: 14 });
  }
  if (messages.some(({ role, tool_call_id }) => role === 'tool' && tool_call_id === 'call-stage-shell') ||
      input.includes('stage-after-step1')) {
    chunk(response, { reasoning_content: '第二段并行检索记忆并运行插话前在途命令。' });
    chunk(response, { tool_calls: [
      { index: 0, id: 'call-stage-mem', type: 'function', function: { name: 'memory_search', arguments: JSON.stringify({ query: 'stage-step2-memory' }) } },
      { index: 1, id: 'call-stage-step2-shell', type: 'function', function: { name: 'shell', arguments: JSON.stringify({ command: turns.stageStep2Command }) } },
    ] });
    return finish(response, 'tool_calls', { prompt_tokens: 54, completion_tokens: 15 });
  }
  if (input === turns.stageInterject) {
    chunk(response, { reasoning_content: '第一段并行发起回复与慢命令。' });
    chunk(response, { tool_calls: [
      { index: 0, id: 'call-stage-reply', type: 'function', function: { name: 'reply', arguments: JSON.stringify({ text: turns.stageReplyEarly }) } },
      { index: 1, id: 'call-stage-shell', type: 'function', function: { name: 'shell', arguments: JSON.stringify({ command: turns.stageCommand }) } },
    ] });
    return finish(response, 'tool_calls', { prompt_tokens: 72, completion_tokens: 20 });
  }
  if (input.startsWith('[handoff: compact |')) {
    const result = messages.at(-1);
    if (result?.role === 'tool' && ['call-allow', 'call-deny', 'call-telegram'].includes(result.tool_call_id)) {
      return reply(response, shellReply(result.content), { prompt_tokens: 35, completion_tokens: 9 });
    }
    if (result?.role === 'tool' && result.tool_call_id === 'call-memory') {
      return reply(response, turns.replyFinal, { prompt_tokens: 42, completion_tokens: 11 });
    }
    const next = input.split('Next step: ' + shellCheckpoint)[1]?.split('\n')[0];
    if (next) return reply(response, next, next === turns.replyFinal
      ? { prompt_tokens: 42, completion_tokens: 11 }
      : { prompt_tokens: 35, completion_tokens: 9 });
  }
  if (input.startsWith('[handoff: compact]\n')) {
    const summary = JSON.parse(input.slice(input.indexOf('\n') + 1));
    if (summary.startsWith(shellCheckpoint)) return reply(response, summary.slice(shellCheckpoint.length),
      { prompt_tokens: 35, completion_tokens: 9 });
  }
  if (input.includes('运行命令')) {
    const deny = input === turns.deny;
    const telegram = input.includes(turns.telegramAllow);
    const id = telegram ? 'call-telegram' : deny ? 'call-deny' : 'call-allow';
    const result = messages.slice(owner + 1).find(({ role, tool_call_id }) => role === 'tool' && tool_call_id === id);
    if (result) return reply(response, shellReply(result.content), { prompt_tokens: 35, completion_tokens: 9 });
    const command = telegram ? turns.telegramCommand : deny ? 'echo cortana-e2e-denied' : turns.command;
    chunk(response, { reasoning_content: turns.shellReasoning });
    chunk(response, { content: turns.shellNote });
    chunk(response, { tool_calls: [{
      index: 0, id, type: 'function', function: { name: 'shell', arguments: JSON.stringify({ command }) },
    }] });
    return finish(response, 'tool_calls', { prompt_tokens: 85, completion_tokens: 15 });
  }
  const held = {
    [turns.slow]: turns.slowDelta,
    [turns.parallel]: turns.parallelDelta,
    [turns.third]: turns.thirdDelta,
    [turns.fourth]: turns.fourthDelta,
  }[input];
  if (held) {
    chunk(response, { content: held });
    const timer = setTimeout(() => reply(response, '慢速回复完成。'), 30_000);
    response.once('close', () => clearTimeout(timer));
    return;
  }
  if (input === turns.replyProgress) {
    const toolResults = messages.slice(owner + 1).filter(({ role }) => role === 'tool');
    if (toolResults.length >= 2) {
      return reply(response, turns.replyFinal, { prompt_tokens: 42, completion_tokens: 11 });
    }
    chunk(response, { reasoning_content: '先同步进展再检索记忆。' });
    chunk(response, { tool_calls: [
      { index: 0, id: 'call-reply', type: 'function', function: { name: 'reply', arguments: JSON.stringify({ text: turns.replyEarly }) } },
      { index: 1, id: 'call-memory', type: 'function', function: { name: 'memory_search', arguments: JSON.stringify({ query: turns.keyword }) } },
    ] });
    return finish(response, 'tool_calls', { prompt_tokens: 68, completion_tokens: 18 });
  }
  if (input === turns.queued) return reply(response, turns.queuedReply);
  if (input === turns.plain) {
    chunk(response, { reasoning_content: turns.reasoning });
    chunk(response, { content: turns.firstDelta });
    await plain;
    if (!response.destroyed) reply(response, turns.lastDelta, { prompt_tokens: 30, completion_tokens: 12 });
    return;
  }
  reply(response, 'Cortana 已收到消息。');
}

export async function startMockOpenAi({ listen = true } = {}) {
  const plain = Promise.withResolvers();
  const mediaHold = Promise.withResolvers();
  const stageStep2Ready = Promise.withResolvers();
  const stageInterjectHold = Promise.withResolvers();
  /** @type {string[]} */
  const requests = [];
  const attachmentInputs = [];
  /** @type {{ role: string, text: string }[][]} */
  const replyInputs = [];
  /** @type {{ system: string, tools: string[] }[]} */
  const conversationTurns = [];
  const server = createServer((request, response) => {
    void complete(request, response, plain.promise, mediaHold.promise, stageStep2Ready, stageInterjectHold.promise, requests, attachmentInputs, replyInputs, conversationTurns).catch(() => {
      requests.push('invalid');
      if (!response.headersSent) response.writeHead(400);
      response.end();
    });
  });
  let baseUrl = 'http://127.0.0.1:1/v1'; // Unused placeholder for stdio-only fixtures.
  if (listen) {
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('Mock model has no loopback port');
    baseUrl = `http://127.0.0.1:${address.port}/v1`;
  }
  return {
    baseUrl,
    requests,
    attachmentInputs,
    replyInputs,
    conversationTurns,
    stageStep2Ready: stageStep2Ready.promise,
    releaseStageInterject: () => stageInterjectHold.resolve(undefined),
    releaseMediaHold: () => mediaHold.resolve(undefined),
    releasePlain: () => plain.resolve(undefined),
    async close() {
      if (!server.listening) return;
      const closed = once(server, 'close');
      server.close();
      server.closeAllConnections();
      plain.resolve(undefined);
      mediaHold.resolve(undefined);
      stageStep2Ready.resolve(undefined);
      stageInterjectHold.resolve(undefined);
      await closed;
    },
  };
}
