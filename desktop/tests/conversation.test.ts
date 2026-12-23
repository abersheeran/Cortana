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

it('orders mid-turn replies before running turns and holds pre-interjection tool steps until post-interjection step starts', () => {
  const inFlight = reduce(
    enqueue('m1'),
    started('m1'),
    event({ event: 'step_started', turn: 'm1', step: 1, at }, 2),
    event({ event: 'tool_started', turn: 'm1', step: 1, call_id: 'c1', name: 'memory_search', arguments: '{"query":"a"}', at }, 3),
    enqueue('m2'),
    enqueue('other'),
    started('other'),
    event({ event: 'interjected', turn: 'm1', message_id: 'm2' }, 4),
  );
  // While step 1 tools are still running, Turn(m1) stays above interjected Owner(m2).
  expect(inFlight.items.map((item) => item.key)).toEqual([
    'owner:m1', 'turn:m1', 'owner:m2', 'owner:other', 'turn:other',
  ]);

  // Mid-turn desktop_reply inserts immediately before running Turn(m1).
  const withStageReply = conversationReducer(
    inFlight,
    event({ event: 'message', kind: 'reply', turn: 'm1', text: '阶段回复', at: at + 10 }, 5),
  );
  expect(withStageReply.items.map((item) => item.key)).toEqual([
    'owner:m1', 'event:5', 'turn:m1', 'owner:m2', 'owner:other', 'turn:other',
  ]);

  // Once step 2 starts after interjection, Turn(m1) moves right below Owner(m2) without crossing Turn(other).
  const postInterject = [
    event({ event: 'tool_finished', turn: 'm1', step: 1, call_id: 'c1', name: 'memory_search', is_error: false, output: 'ok', at: at + 20 }, 6),
    event({ event: 'step_finished', turn: 'm1', step: 1, status: 'done', at: at + 20, duration_ms: 20 }, 7),
    event({ event: 'step_started', turn: 'm1', step: 2, at: at + 30 }, 8),
    event({ event: 'turn_finished', turn: 'm1', text: '最终结论', cancelled: false, error: null }, 9, at + 50),
  ].reduce(conversationReducer, withStageReply);

  expect(postInterject.items.map((item) => item.key)).toEqual([
    'owner:m1', 'event:5', 'owner:m2', 'turn:m1', 'owner:other', 'turn:other',
  ]);
});
