import { describe, expect, it } from 'vitest';
import type { Prompt, ProtocolEvent } from '../src/shared/protocol';
import { conversationReducer, initialConversation, recentResults, visibleHistory, type ChatAction } from '../src/renderer/conversation';

const at = 1_700_000_000_000;
const enqueue = (id: string) => ({ type: 'enqueue', id, text: id, at } as const);
const event = (value: ProtocolEvent, sequence = 1, receivedAt = at) =>
  ({ type: 'event', event: value, sequence, at: receivedAt } as const);
const reduce = (...actions: ChatAction[]) => actions.reduce(conversationReducer, initialConversation);
const prompt: Prompt = {
  prompt_id: 'p1', html: '<b>确认</b>', buttons: [[{ label: '允许', data: 'allow' }]], hint: '回复',
  source: { task: 4 },
};
const started = (turn: string) => event({ event: 'turn_started', turn });
const cancelled = (turn: string) => event({ event: 'turn_finished', turn, cancelled: true, text: null, error: null });

describe('conversation reducer', () => {
  it('keeps concurrent children on their own parent call and ignores late events', () => {
    const progress = (id: string, phase: 'started' | 'tool' | 'finished', name = 'subagent') =>
      event({ event: 'subagent_progress', turn: 't', call_id: 'fan', id, name, phase, is_error: false });
    const state = reduce(started('t'),
      event({ event: 'tool_started', turn: 't', call_id: 'fan', name: 'subagent', arguments: '{}' }),
      progress('one', 'started'), progress('two', 'started'), progress('two', 'tool', 'file_read'),
      progress('one', 'finished'));
    expect(state.items[0]).toMatchObject({ steps: [{ tools: [{ activities: [
      { id: 'one', status: 'done' }, { id: 'two', name: 'file_read', status: 'running' },
    ] }] }] });
    const stopped = conversationReducer(state, cancelled('t'));
    expect(conversationReducer(stopped, progress('two', 'finished'))).toBe(stopped);
  });

  it('keeps exact owner and reply identities across overlapping live and history delivery', () => {
    const state = reduce(enqueue('a'), started('a'),
      event({ event: 'message_saved', message_id: 'a', role: 'owner', history_id: 11 }),
      event({ event: 'message_saved', message_id: 'a', role: 'cortana', history_id: 13 }),
      event({ event: 'turn_finished', turn: 'a', text: '相同正文', cancelled: false, error: null }),
      event({ event: 'message', kind: 'task', at, text: '相同正文', history_id: 17 }),
      { type: 'history', more: false, items: [
        { id: 11, at, role: 'owner', text: 'a' },
        { id: 13, at, role: 'cortana', text: '相同正文' },
        { id: 16, at, role: 'cortana', text: '相同正文', source: 'task' },
        { id: 17, at, role: 'cortana', text: '相同正文', source: 'task' },
      ] });
    expect(state.items[0]).toMatchObject({ type: 'owner', historyId: 11 });
    expect(state.items[1]).toMatchObject({ type: 'turn', historyId: 13 });
    expect(visibleHistory(state.history, state.items).map(item => item.id)).toEqual([16]);
  });

  it('updates LLM metrics before tools finish and retains metrics omitted from the final step event', () => {
    const usage = { input_tokens: 1000, output_tokens: 100 };
    const state = reduce(started('metrics'), event({ event: 'step_started', turn: 'metrics', step: 1, at }),
      event({ event: 'step_updated', turn: 'metrics', step: 1, llm_duration_ms: 380, usage }),
      event({ event: 'tool_started', turn: 'metrics', step: 1, call_id: 'search', name: 'memory_search',
        arguments: '{"query":"备份"}', summary: '备份', at: at + 380 }));
    expect(state.items[0]).toMatchObject({ steps: [{ status: 'running', llm_duration_ms: 380, usage,
      tools: [{ status: 'running', summary: '备份' }] }] });
    const finished = conversationReducer(state, event({ event: 'step_finished', turn: 'metrics', step: 1,
      status: 'done', at: at + 500, duration_ms: 500 }));
    expect(finished.items[0]).toMatchObject({ steps: [{ status: 'done', llm_duration_ms: 380, usage }] });
  });

  it('moves queued messages to started and interjected on their corresponding events', () => {
    const state = reduce(enqueue('m1'), started('m1'), enqueue('m2'), enqueue('m3'),
      event({ event: 'interjected', turn: 'm1', message_id: 'm2' }));
    expect(state.items.filter((item) => item.type === 'owner').map(({ state }) => state)).toEqual(['started', 'interjected', 'queued']);
    expect(state.activity.turns).toEqual(['m1']);
  });

  it('keeps concurrent streams and reused tool IDs independent, without moving the finished reply', () => {
    const state = reduce(started('m1'),
      event({ event: 'step_started', turn: 'm1', step: 1, at }),
      event({ event: 'text', turn: 'm1', step: 1, delta: '先找资料。' }), started('m2'), started('m3'),
      event({ event: 'step_started', turn: 'm2', step: 1, at }),
      event({ event: 'text', turn: 'm2', step: 1, delta: '整理目录。' }),
      event({ event: 'reasoning', turn: 'm1', step: 1, delta: '先检查' }),
      event({ event: 'tool_started', turn: 'm1', step: 1, call_id: 'tc', name: 'memory', arguments: '{}', at: at + 200 }),
      event({ event: 'tool_started', turn: 'm2', step: 1, call_id: 'tc', name: 'second_tool', arguments: '{}' }),
      event({ event: 'tool_finished', turn: 'm1', step: 1, call_id: 'tc', name: 'memory', is_error: false,
        output: '资料', at: at + 400, duration_ms: 200 }),
      event({ event: 'step_finished', turn: 'm1', step: 1, at: at + 400, duration_ms: 400, llm_duration_ms: 200,
        status: 'done', usage: { input_tokens: 73, output_tokens: 8 } }),
      event({ event: 'step_started', turn: 'm1', step: 2, at: at + 700, compacted: true }),
      event({ event: 'reasoning', turn: 'm1', step: 2, delta: '再总结' }),
      event({ event: 'step_started', turn: 'm3', step: 1, at }),
      event({ event: 'text', turn: 'm3', step: 1, delta: '独立回复' }),
      event({ event: 'text', turn: 'm1', step: 2, delta: '查到了' }));
    expect(state.items[0]).toMatchObject({ key: 'turn:m1', text: '查到了', steps: [
      { step: 1, status: 'done', reasoning: '先检查', note: '先找资料。', finished_at: at + 400,
        duration_ms: 400, llm_duration_ms: 200, usage: { input_tokens: 73, output_tokens: 8 },
        tools: [{ call_id: 'tc', name: 'memory', arguments: '{}', output: '资料', status: 'done', duration_ms: 200 }] },
      { step: 2, status: 'running', reasoning: '再总结', started_at: at + 700, compacted: true },
    ] });
    expect(state.items[1]).toMatchObject({ key: 'turn:m2', text: '', steps: [{ note: '整理目录。',
      tools: [{ call_id: 'tc', name: 'second_tool', status: 'running' }] }] });
    expect(state.items[2]).toMatchObject({ key: 'turn:m3', text: '独立回复', steps: [{ tools: [] }] });
    const finished = conversationReducer(state,
      event({ event: 'turn_finished', turn: 'm1', text: '最终回复', cancelled: false, error: null }, 1, at + 900));
    expect(finished.items[0]).toMatchObject({ type: 'turn', state: 'done', text: '最终回复', finishedAt: at + 900,
      steps: [{ status: 'done', duration_ms: 400 }, { status: 'done', duration_ms: 200 }] });
    expect(finished.activity).toMatchObject({ busy: true, turns: ['m2', 'm3'] });
    const late = conversationReducer(finished, event({ event: 'text', turn: 'm1', delta: '忽略迟到的增量' }));
    expect(late).toBe(finished);
  });

  it.each([1, undefined])('replaces a partial first-step stream after reset with step %s', (step) => {
    const partial = reduce(started('m1'),
      event({ event: 'reasoning', turn: 'm1', step, delta: '部分推理' }),
      event({ event: 'text', turn: 'm1', step, delta: '部分回复' }));
    const reset = conversationReducer(partial, event({ event: 'step_reset', turn: 'm1', step }));
    expect(reset.items[0]).toMatchObject({ text: '', textStep: undefined,
      steps: [{ step: 1, reasoning: undefined, status: 'running' }] });
    const recovered = [
      event({ event: 'reasoning', turn: 'm1', step, delta: '重新推理' }),
      event({ event: 'text', turn: 'm1', step, delta: '完整回复' }),
    ].reduce(conversationReducer, reset);
    expect(recovered.items[0]).toMatchObject({ text: '完整回复', textStep: 1,
      steps: [{ step: 1, reasoning: '重新推理' }] });
  });

  it('resets the second step while preserving the first step and its tool trace', () => {
    const state = reduce(started('m1'),
      event({ event: 'step_started', turn: 'm1', step: 1, at }),
      event({ event: 'reasoning', turn: 'm1', step: 1, delta: '先查记录' }),
      event({ event: 'text', turn: 'm1', step: 1, delta: '正在查询。' }),
      event({ event: 'tool_started', turn: 'm1', step: 1, call_id: 't1', name: 'lookup', arguments: '{}' }),
      event({ event: 'tool_finished', turn: 'm1', step: 1, call_id: 't1', name: 'lookup', is_error: false, output: '记录' }),
      event({ event: 'step_finished', turn: 'm1', step: 1, at: at + 20, duration_ms: 20, status: 'done' }),
      event({ event: 'step_started', turn: 'm1', step: 2, at: at + 20 }),
      event({ event: 'reasoning', turn: 'm1', step: 2, delta: '部分推理' }),
      event({ event: 'text', turn: 'm1', step: 2, delta: '部分回复' }),
      event({ event: 'step_reset', turn: 'm1', step: 2 }));
    expect(state.items[0]).toMatchObject({ text: '', textStep: undefined, steps: [
      { step: 1, status: 'done', reasoning: '先查记录', note: '正在查询。',
        tools: [{ call_id: 't1', status: 'done', output: '记录' }] },
      { step: 2, status: 'running', reasoning: undefined },
    ] });
  });

  it('resets an old-style streamed reply after tools while preserving the tool step', () => {
    const state = reduce(started('legacy'),
      event({ event: 'text', turn: 'legacy', delta: '先翻阅。' }),
      event({ event: 'reasoning', turn: 'legacy', delta: '找记录' }),
      event({ event: 'tool_started', turn: 'legacy', call_id: 't1', name: 'lookup', arguments: '{}' }),
      event({ event: 'tool_finished', turn: 'legacy', call_id: 't1', name: 'lookup', is_error: false, output: '记录' }, 1, at + 30),
      event({ event: 'text', turn: 'legacy', delta: '部分回复' }),
      event({ event: 'step_reset', turn: 'legacy' }),
      event({ event: 'text', turn: 'legacy', delta: '找到' }), event({ event: 'text', turn: 'legacy', delta: '了。' }),
      event({ event: 'tool_finished', turn: 'reload', call_id: 't2', name: 'other', is_error: true, output: '失败' }));
    expect(state.items[0]).toMatchObject({ text: '找到了。', steps: [{ step: 1, note: '先翻阅。', reasoning: '找记录',
      tools: [{ status: 'done', duration_ms: 30, output: '记录' }] }] });
    expect(state.items[1]).toMatchObject({ steps: [{ step: 1, tools: [{ status: 'error', output: '失败' }] }] });
  });

  it('keeps partial text on cancellation and marks unfinished tools and queued messages', () => {
    const state = reduce(started('m1'), enqueue('m2'), enqueue('m3'),
      event({ event: 'tool_started', turn: 'm1', call_id: 'tc', name: 'memory', arguments: '{}', at: at - 120 }),
      event({ event: 'text', turn: 'm1', delta: '进行中' }),
      cancelled('m1'), cancelled('m2'));
    expect(state.items).toMatchObject([
      { key: 'turn:m1', state: 'cancelled', text: '进行中', finishedAt: at,
        steps: [{ status: 'interrupted', duration_ms: 120, tools: [{ status: 'interrupted', is_error: true, duration_ms: 120 }] }] },
      { key: 'owner:m2', state: 'cancelled' },
      { key: 'owner:m3', state: 'queued' },
    ]);
  });

  it('closes an earlier running step when a newer step starts without step_finished', () => {
    const state = reduce(started('m1'),
      event({ event: 'step_started', turn: 'm1', step: 1, at }),
      event({ event: 'tool_started', turn: 'm1', step: 1, at: at + 20, call_id: 't1', name: 'lookup', arguments: '{}' }),
      event({ event: 'step_started', turn: 'm1', step: 2, at: at + 100 }));
    expect(state.items[0]).toMatchObject({ steps: [
      { step: 1, status: 'done', finished_at: at + 100, duration_ms: 100,
        tools: [{ status: 'interrupted', is_error: true, duration_ms: 80 }] },
      { step: 2, status: 'running', started_at: at + 100 },
    ] });
  });

  it('marks active steps and tools interrupted on disconnect and retains earlier results', () => {
    const state = reduce(started('m1'),
      event({ event: 'step_started', turn: 'm1', step: 1, at }),
      event({ event: 'step_finished', turn: 'm1', step: 1, at: at + 10, duration_ms: 10, status: 'done' }),
      event({ event: 'step_started', turn: 'm1', step: 2, at: at + 20 }),
      event({ event: 'tool_started', turn: 'm1', step: 2, at: at + 40, call_id: 't', name: 'lookup', arguments: '{}' }),
      { type: 'disconnect', at: at + 100 });
    expect(state.items[0]).toMatchObject({ finishedAt: at + 100, state: 'interrupted', error: '已断开', steps: [
      { step: 1, status: 'done', duration_ms: 10 },
      { step: 2, status: 'interrupted', duration_ms: 80, tools: [{ status: 'interrupted', duration_ms: 60 }] },
    ] });
  });
  it('keeps a delta received during reload and recovers the other running reply from state', () => {
    const state = reduce(event({ event: 'text', turn: 'm1', delta: '收到' }),
      { type: 'state', activity: { ...initialConversation.activity, busy: true, turns: ['m1', 'm2'] }, since: 1, at },
      event({ event: 'text', turn: 'm2', delta: '同步' }));
    expect(state.items).toMatchObject([
      { key: 'turn:m1', text: '收到', state: 'running' },
      { key: 'turn:m2', text: '同步', state: 'running' },
    ]);
  });

  it('opens, updates and closes a prompt without admitting a stale restore', () => {
    const state = reduce(event({ event: 'prompt', ...prompt }));
    expect(state.prompts.p1).toMatchObject({ open: true, hint: '回复' });
    const updated = conversationReducer(state, event({ event: 'prompt_updated', prompt_id: 'p1', html: '选中了', buttons: [] }));
    expect(updated.prompts.p1).toMatchObject({ open: true, html: '选中了', hint: '回复', source: { task: 4 } });
    expect(updated.items).toHaveLength(1);
    const closed = conversationReducer(updated, event({ event: 'prompt_closed', prompt_id: 'p1', html: '结束' }));
    const restored = conversationReducer(closed, { type: 'prompts', prompts: [prompt], at });
    expect(restored.prompts.p1).toMatchObject({ open: false, html: '结束', buttons: [] });
  });

  it('restores pending prompts and retains their content when abandoned', () => {
    const state = reduce({ type: 'prompts', prompts: [prompt], at },
      event({ event: 'prompt_closed', prompt_id: 'p1', html: null }));
    expect(state.prompts.p1).toMatchObject({ open: false, abandoned: true, html: prompt.html });
  });

  it('restores prompt source when an update arrives before its snapshot', () => {
    const state = reduce(event({ event: 'prompt_updated', prompt_id: 'p1', html: '更新', buttons: [] }),
      { type: 'prompts', prompts: [prompt], at });
    expect(state.items).toHaveLength(1);
    expect(state.prompts.p1).toMatchObject({ html: '更新', source: { task: 4 } });
  });

  it('prevents a stale activity snapshot from overriding live updates', () => {
    const activity = { busy: true, queued: 2, sleeping: false, tasks_running: 1, turns: ['m1'] };
    const state = reduce(event({ event: 'activity', ...activity }, 12),
      { type: 'state', activity: { ...activity, queued: 0, turns: [] }, since: 11, at },
      event({ event: 'text', turn: 'm1', delta: '重载后的回复内容' }, 13));
    expect(state.activity).toMatchObject(activity);
    expect(state.items[0]).toMatchObject({ key: 'turn:m1', text: '重载后的回复内容' });
  });

  it('deduplicates history pages by global entry ID and keeps in-flight replies', () => {
    const item = (id: number) => ({ id, at, role: 'owner', text: '旧消息' } as const);
    const state = reduce(started('m2'), { type: 'history', items: [item(20), item(100)], more: true },
      { type: 'history', items: [item(3), item(20)], more: false });
    expect(state.history?.items.map(({ id }) => id)).toEqual([3, 20, 100]);
    expect(state.history?.more).toBe(false);
    expect(state.items[0]).toMatchObject({ key: 'turn:m2', state: 'running' });
  });
});

it('links recent desktop task deliveries once using their visible keys and persisted numbers', () => {
  const state = reduce({ type: 'history', more: false, items: [
    { id: 1, at, text: '[Task #1] 旧结果', role: 'cortana', source: 'task' },
    { id: 2, at, text: '[Task #2] 普通消息', role: 'owner' },
    { id: 3, at, text: '刚刚投递', role: 'cortana', task: 3, source: 'task' },
  ] }, event({ event: 'message', kind: 'task', text: '刚刚投递', task: 3, at }, 7),
  event({ event: 'message', kind: 'notice', text: '通知', at }, 8));
  expect(recentResults(state)).toEqual([
    { key: 'event:7', at, body: '刚刚投递', taskId: 3 },
    { key: 'history:1', at, body: '旧结果', taskId: 1 },
  ]);
});

it('routes late parallel tool results to mid-step stage replies without duplicating steps or fabricating tool order', () => {
  const inFlight = reduce(
    enqueue('m1'),
    started('m1'),
    event({ event: 'step_started', turn: 'm1', step: 1, at }, 2),
    event({ event: 'tool_started', turn: 'm1', step: 1, call_id: 'c1', name: 'memory_search', arguments: '{"query":"a"}', at }, 3),
    event({ event: 'tool_started', turn: 'm1', step: 1, call_id: 'c2', name: 'desktop_reply', arguments: '{"text":"阶段回复"}', at: at + 2 }, 4),
    event({ event: 'tool_started', turn: 'm1', step: 1, call_id: 'c3', name: 'read_file', arguments: '{"path":"a.md"}', at: at + 4 }, 5),
    enqueue('m2'),
    enqueue('other'),
    started('other'),
    event({ event: 'interjected', turn: 'm1', message_id: 'm2' }, 6),
  );
  // While step 1 tools are still running, Turn(m1) stays above interjected Owner(m2).
  expect(inFlight.items.map((item) => item.key)).toEqual([
    'owner:m1', 'turn:m1', 'owner:m2', 'owner:other', 'turn:other',
  ]);

  // Mid-step desktop_reply arrives BEFORE parallel sibling tools finish; it claims Step 1 in-place,
  // while a second reply in the same step does not duplicate Step 1.
  const withStageReplies = [
    event({ event: 'message', kind: 'reply', turn: 'm1', text: '阶段回复一', history_id: 21, at: at + 10 }, 7),
    event({ event: 'tool_finished', turn: 'm1', step: 1, call_id: 'c2', name: 'desktop_reply', is_error: false, output: 'sent', at: at + 11 }, 8),
    event({ event: 'message', kind: 'reply', turn: 'm1', text: '同批补充说明', history_id: 22, at: at + 12 }, 9),
  ].reduce(conversationReducer, inFlight);

  expect(withStageReplies.items.map((item) => item.key)).toEqual([
    'owner:m1', 'event:7', 'event:9', 'turn:m1', 'owner:m2', 'owner:other', 'turn:other',
  ]);
  expect(withStageReplies.items[1]).toMatchObject({
    type: 'message',
    state: 'running',
    steps: [{
      step: 1,
      status: 'running',
      tools: [
        { call_id: 'c1', name: 'memory_search', status: 'running' },
        { call_id: 'c2', name: 'desktop_reply', status: 'done', output: 'sent' },
        { call_id: 'c3', name: 'read_file', status: 'running' },
      ],
    }],
  });
  expect(withStageReplies.items[2]).toMatchObject({ type: 'message' });
  expect(withStageReplies.items[2]).not.toHaveProperty('steps');

  // Late sibling tool completions and step_finished(1) still find Step 1 on event:7;
  // step_started(2) then starts fresh after interjected Owner(m2) without moving or repeating Step 1.
  const postInterject = [
    event({ event: 'tool_finished', turn: 'm1', step: 1, call_id: 'c3', name: 'read_file', is_error: false, output: 'doc', at: at + 18 }, 10),
    event({ event: 'tool_finished', turn: 'm1', call_id: 'c1', name: 'memory_search', is_error: false, output: 'ok', at: at + 20 }, 11),
    event({ event: 'step_finished', turn: 'm1', step: 1, status: 'done', at: at + 20, duration_ms: 20 }, 12),
    event({ event: 'step_started', turn: 'm1', step: 2, at: at + 30 }, 13),
    event({ event: 'message_saved', message_id: 'm1', role: 'owner', history_id: 20 }, 14),
    event({ event: 'message_saved', message_id: 'm1', role: 'cortana', history_id: 25 }, 15),
    event({ event: 'turn_finished', turn: 'm1', text: '最终结论', cancelled: false, error: null }, 16, at + 50),
  ].reduce(conversationReducer, withStageReplies);

  expect(postInterject.items.map((item) => item.key)).toEqual([
    'owner:m1', 'event:7', 'event:9', 'owner:m2', 'owner:other', 'turn:other', 'turn:m1',
  ]);
  expect(postInterject.items[1]).toMatchObject({
    type: 'message',
    state: 'done',
    finishedAt: at + 20,
    steps: [{
      step: 1,
      status: 'done',
      tools: [
        { call_id: 'c1', status: 'done', output: 'ok' },
        { call_id: 'c2', status: 'done', output: 'sent' },
        { call_id: 'c3', status: 'done', output: 'doc' },
      ],
    }],
  });
  expect(postInterject.items[6]).toMatchObject({
    type: 'turn',
    key: 'turn:m1',
    historyId: 25,
    state: 'done',
    text: '最终结论',
    steps: [{ step: 2, status: 'done' }],
  });
});

it('freezes pre-interjection progress in place across multiple interjections and concurrent slow turns', () => {
  const segmented = reduce(
    enqueue('m1'),
    started('m1'),
    event({ event: 'message_saved', message_id: 'm1', role: 'owner', history_id: 30 }, 1),
    event({ event: 'step_started', turn: 'm1', step: 1, at }, 2),
    event({ event: 'tool_started', turn: 'm1', step: 1, call_id: 's1', name: 'shell', arguments: '{"cmd":"ls"}', at }, 3),
    enqueue('ij1'),
    enqueue('slow'),
    started('slow'),
    event({ event: 'step_started', turn: 'slow', step: 1, at: at + 5 }, 4),
    event({ event: 'tool_started', turn: 'slow', step: 1, call_id: 'slow1', name: 'shell', arguments: '{"cmd":"sleep"}', at: at + 5 }, 5),
    event({ event: 'interjected', turn: 'm1', message_id: 'ij1' }, 6),
    event({ event: 'tool_finished', turn: 'm1', step: 1, call_id: 's1', name: 'shell', is_error: false, output: 'a\nb', at: at + 15 }, 7),
    event({ event: 'step_finished', turn: 'm1', step: 1, status: 'done', at: at + 15, duration_ms: 15 }, 8),
    event({ event: 'message_saved', message_id: 'ij1', role: 'owner', history_id: 32 }, 9),
    event({ event: 'step_started', turn: 'm1', step: 2, at: at + 20 }, 10),
    event({ event: 'tool_started', turn: 'm1', step: 2, call_id: 's2', name: 'read_file', arguments: '{"path":"a"}', at: at + 22 }, 11),
    enqueue('ij2'),
    event({ event: 'interjected', turn: 'm1', message_id: 'ij2' }, 12),
    event({ event: 'tool_finished', turn: 'm1', step: 2, call_id: 's2', name: 'read_file', is_error: false, output: 'body', at: at + 30 }, 13),
    event({ event: 'step_finished', turn: 'm1', step: 2, status: 'done', at: at + 30, duration_ms: 10 }, 14),
    event({ event: 'message_saved', message_id: 'ij2', role: 'owner', history_id: 34 }, 15),
    event({ event: 'step_started', turn: 'm1', step: 3, at: at + 35 }, 16),
    event({ event: 'text', turn: 'm1', step: 3, delta: '综合两次插话后的答复' }, 17),
    event({ event: 'message_saved', message_id: 'm1', role: 'cortana', history_id: 36 }, 18),
    event({ event: 'turn_finished', turn: 'm1', text: '综合两次插话后的答复', cancelled: false, error: null }, 19, at + 45),
    { type: 'history', more: false, items: [
      { id: 10, at: at - 100, role: 'cortana', text: '更早历史' },
      { id: 30, at, role: 'owner', text: 'm1' },
      { id: 31, at: at + 15, role: 'cortana', text: '', source: 'progress', replyable: false },
      { id: 32, at: at + 16, role: 'owner', text: 'ij1', interjected: true },
      { id: 33, at: at + 30, role: 'cortana', text: '', source: 'progress', replyable: false },
      { id: 34, at: at + 31, role: 'owner', text: 'ij2', interjected: true },
      { id: 36, at: at + 45, role: 'cortana', text: '综合两次插话后的答复' },
    ] },
  );

  expect(segmented.items.map((item) => item.key)).toEqual([
    'owner:m1',
    'turn:m1:seg:1',
    'owner:ij1',
    'owner:slow',
    'turn:slow',
    'turn:m1:seg:2',
    'owner:ij2',
    'turn:m1',
  ]);
  expect(segmented.items[1]).toMatchObject({
    type: 'turn',
    segment: 'progress',
    state: 'done',
    steps: [{ step: 1, status: 'done', tools: [{ call_id: 's1', status: 'done' }] }],
  });
  // Concurrent slow turn started at+5 remains in its chronological slot before Step 2 (at+20) and stays running.
  expect(segmented.items[4]).toMatchObject({
    type: 'turn',
    key: 'turn:slow',
    state: 'running',
    steps: [{ step: 1, status: 'running', tools: [{ call_id: 'slow1', status: 'running' }] }],
  });
  expect(segmented.items[5]).toMatchObject({
    type: 'turn',
    segment: 'progress',
    state: 'done',
    steps: [{ step: 2, status: 'done', tools: [{ call_id: 's2', status: 'done' }] }],
  });
  expect(segmented.items[7]).toMatchObject({
    type: 'turn',
    historyId: 36,
    state: 'done',
    text: '综合两次插话后的答复',
    steps: [{ step: 3, status: 'done' }],
  });
  expect(visibleHistory(segmented.history, segmented.items).map((item) => item.id)).toEqual([10]);
});

it('interrupts running tools inside claimed stage-reply segments on cancel or disconnect', () => {
  const midStep = reduce(
    enqueue('m1'),
    started('m1'),
    event({ event: 'step_started', turn: 'm1', step: 1, at }, 2),
    event({ event: 'tool_started', turn: 'm1', step: 1, call_id: 'c1', name: 'shell', arguments: '{}', at }, 3),
    event({ event: 'message', kind: 'reply', turn: 'm1', text: '正在执行长任务', at: at + 5 }, 4),
  );
  const stopped = conversationReducer(midStep, cancelled('m1'));
  expect(stopped.items[1]).toMatchObject({
    type: 'message',
    state: 'cancelled',
    steps: [{ step: 1, status: 'interrupted', tools: [{ call_id: 'c1', status: 'interrupted', is_error: true }] }],
  });

  const disconnected = conversationReducer(midStep, { type: 'disconnect', at: at + 30 });
  expect(disconnected.items[1]).toMatchObject({
    type: 'message',
    state: 'interrupted',
    error: '已断开',
    steps: [{ step: 1, status: 'interrupted', tools: [{ call_id: 'c1', status: 'interrupted', is_error: true }] }],
  });
});

it('places post-claim continuation steps after interleaved concurrent turns while updating claimed steps in place', () => {
  const interleaved = reduce(
    enqueue('m1'),
    started('m1'),
    event({ event: 'step_started', turn: 'm1', step: 1, at }, 2),
    event({ event: 'tool_started', turn: 'm1', step: 1, call_id: 'r1', name: 'reply', arguments: '{}', at }, 3),
    event({ event: 'tool_started', turn: 'm1', step: 1, call_id: 's1', name: 'shell', arguments: '{}', at }, 4),
    event({ event: 'tool_finished', turn: 'm1', step: 1, call_id: 'r1', name: 'reply', is_error: false, output: 'ok', at: at + 2 }, 5),
    event({ event: 'message', kind: 'reply', turn: 'm1', text: '阶段一汇报', at: at + 3 }, 6),
    // Concurrent independent turn runs while m1 step 1 shell is still pending.
    enqueue('q1'),
    started('q1'),
    event({ event: 'turn_finished', turn: 'q1', text: '并发回复完毕', cancelled: false, error: null }, 8),
    // Now m1's step 1 shell completes in place, and step 2 starts chronologically after q1.
    event({ event: 'tool_finished', turn: 'm1', step: 1, call_id: 's1', name: 'shell', is_error: false, output: 'done', at: at + 15 }, 9),
    event({ event: 'step_finished', turn: 'm1', step: 1, status: 'done', duration_ms: 15, at: at + 15 }, 10),
    event({ event: 'step_started', turn: 'm1', step: 2, at: at + 20 }, 11),
    event({ event: 'turn_finished', turn: 'm1', text: '最终汇总', cancelled: false, error: null }, 12),
  );
  expect(interleaved.items.map((item) => item.key)).toEqual([
    'owner:m1',
    'event:6',
    'owner:q1',
    'turn:q1',
    'turn:m1',
  ]);
  expect(interleaved.items[1]).toMatchObject({
    type: 'message',
    state: 'done',
    steps: [{ step: 1, status: 'done', tools: [{ call_id: 'r1', status: 'done' }, { call_id: 's1', status: 'done' }] }],
  });
  expect(interleaved.items[4]).toMatchObject({
    type: 'turn',
    state: 'done',
    text: '最终汇总',
    steps: [{ step: 2, status: 'done' }],
  });
});
