import { describe, expect, it } from 'vitest';
import type { Prompt, ProtocolEvent } from '../src/shared/protocol';
import { conversationReducer, initialConversation, type ChatAction } from '../src/renderer/conversation';

const at = 1_700_000_000_000;
const enqueue = (id: string) => ({ type: 'enqueue', id, text: id, at } as const);
const event = (value: ProtocolEvent, sequence = 1) => ({ type: 'event', event: value, sequence, at } as const);
const reduce = (...actions: ChatAction[]) => actions.reduce(conversationReducer, initialConversation);
const prompt: Prompt = {
  prompt_id: 'p1', html: '<b>确认</b>', buttons: [[{ label: '允许', data: 'allow' }]], hint: '回复',
  source: { task: 4 },
};
const started = (turn: string) => event({ event: 'turn_started', turn });
const cancelled = (turn: string) => event({ event: 'turn_finished', turn, cancelled: true, text: null, error: null });

describe('conversation reducer', () => {
  it('moves queued messages to started and interjected on their corresponding events', () => {
    const state = reduce(enqueue('m1'), started('m1'), enqueue('m2'), enqueue('m3'),
      event({ event: 'interjected', turn: 'm1', message_id: 'm2' }));
    expect(state.items.filter((item) => item.type === 'owner').map(({ state }) => state)).toEqual(['started', 'interjected', 'queued']);
    expect(state.activity.turns).toEqual(['m1']);
  });

  it('keeps concurrent streams and reused tool IDs independent, without moving the finished reply', () => {
    const state = reduce(started('m1'),
      event({ event: 'text', turn: 'm1', delta: '查到' }), started('m2'),
      event({ event: 'text', turn: 'm2', delta: '文件已整理' }),
      event({ event: 'reasoning', turn: 'm1', delta: '先检查' }),
      event({ event: 'tool_started', turn: 'm1', call_id: 'tc', name: 'memory', arguments: '{}' }),
      event({ event: 'tool_started', turn: 'm2', call_id: 'tc', name: 'second_tool', arguments: '{}' }),
      event({ event: 'text', turn: 'm1', delta: '了' }),
      event({ event: 'tool_finished', turn: 'm1', call_id: 'tc', name: 'memory', is_error: false, output: '资料' }));
    expect(state.items[0]).toMatchObject({ key: 'turn:m1', text: '查到了', reasoning: '先检查',
      tools: [{ id: 'tc', name: 'memory', args: '{}', output: '资料', status: 'done' }] });
    expect(state.items[1]).toMatchObject({ key: 'turn:m2', text: '文件已整理', tools: [{ name: 'second_tool', status: 'running' }] });
    const finished = conversationReducer(state,
      event({ event: 'turn_finished', turn: 'm1', text: '最终回复', cancelled: false, error: null }));
    expect(finished.items[0]).toMatchObject({ type: 'turn', state: 'done', text: '最终回复' });
    expect(finished.activity).toMatchObject({ busy: true, turns: ['m2'] });
    const late = conversationReducer(finished, event({ event: 'text', turn: 'm1', delta: '忽略迟到的增量' }));
    expect(late).toBe(finished);
  });

  it('keeps partial text on cancellation and marks unfinished tools and queued messages', () => {
    const state = reduce(started('m1'), enqueue('m2'), enqueue('m3'),
      event({ event: 'text', turn: 'm1', delta: '进行中' }),
      event({ event: 'tool_started', turn: 'm1', call_id: 'tc', name: 'memory', arguments: '{}' }),
      cancelled('m1'), cancelled('m2'));
    expect(state.items).toMatchObject([
      { key: 'turn:m1', state: 'cancelled', text: '进行中', tools: [{ status: 'interrupted' }] },
      { key: 'owner:m2', state: 'cancelled' },
      { key: 'owner:m3', state: 'queued' },
    ]);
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
