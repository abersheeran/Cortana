import { describe, expect, it } from 'vitest';
import type { Prompt, ProtocolEvent, TopicStatus } from '../src/shared/protocol';
import { conversationReducer, initialConversation, type ChatAction } from '../src/renderer/conversation';

const at = 1_700_000_000_000;
const enqueue = (id: string) => ({ type: 'enqueue', id, text: id, at } as const);
const event = (value: ProtocolEvent, sequence = 1) => ({ type: 'event', event: value, sequence, at } as const);
const reduce = (...actions: ChatAction[]) => actions.reduce(conversationReducer, initialConversation);
const prompt: Prompt = {
  prompt_id: 'p1', html: '<b>确认</b>', buttons: [[{ label: '允许', data: 'allow' }]], hint: '回复',
  topic: 2, topic_title: '工作笔记', source: { task: 4 },
};
const started = (turn: string, topic: number) => event({ event: 'turn_started', turn, topic });
const cancelled = (turn: string, topic: number) => event({ event: 'turn_finished', turn, topic, cancelled: true, text: null, error: null });
const topicOne: TopicStatus = { id: 1, title: '新话题', state: 'idle', queued: 0, turn: null, last_at: at };

describe('conversation reducer', () => {
  it('moves queued messages to started and interjected only on the corresponding event', () => {
    const state = reduce(enqueue('m1'), started('m1', 1), enqueue('m2'), enqueue('m3'),
      event({ event: 'interjected', turn: 'm1', message_id: 'm2', topic: 1 }));
    expect(state.items.filter((item) => item.type === 'owner').map(({ state }) => state)).toEqual(['started', 'interjected', 'queued']);
    expect(state.activity.turns).toEqual([{ turn: 'm1', topic: 1 }]);
    expect(state.items.find(({ key }) => key === 'owner:m2')).toMatchObject({ topic: 1 });
  });

  it('streams text, reasoning and tools across concurrent topics with independent finalization', () => {
    const state = reduce(started('m1', 1),
      event({ event: 'text', turn: 'm1', delta: '查到' }), started('m2', 2),
      event({ event: 'text', turn: 'm2', delta: '第二个话题' }),
      event({ event: 'reasoning', turn: 'm1', delta: '先检查' }),
      event({ event: 'tool_started', turn: 'm1', call_id: 'tc', name: 'memory', arguments: '{}' }),
      event({ event: 'tool_started', turn: 'm2', call_id: 'tc', name: 'second_tool', arguments: '{}' }),
      event({ event: 'text', turn: 'm1', delta: '了' }),
      event({ event: 'tool_finished', turn: 'm1', call_id: 'tc', name: 'memory', is_error: false, output: '资料' }));
    expect(state.items[0]).toMatchObject({ topic: 1, text: '查到了', reasoning: '先检查',
      tools: [{ id: 'tc', name: 'memory', args: '{}', output: '资料', status: 'done' }] });
    expect(state.items[1]).toMatchObject({ topic: 2, text: '第二个话题', reasoning: '', tools: [{ name: 'second_tool', status: 'running' }] });
    const finished = conversationReducer(state,
      event({ event: 'turn_finished', turn: 'm1', topic: 1, text: '最终回复', cancelled: false, error: null }));
    expect(finished.items.at(-1)).toMatchObject({ type: 'turn', state: 'done', text: '最终回复' });
    expect(finished.activity).toMatchObject({ busy: true, turns: [{ turn: 'm2', topic: 2 }] });
  });

  it('keeps partial text on cancellation, marks incomplete tools and leaves the queue intact', () => {
    const state = reduce(started('m1', 1), enqueue('m2'),
      event({ event: 'text', turn: 'm1', delta: '进行中' }),
      event({ event: 'tool_started', turn: 'm1', call_id: 'tc', name: 'memory', arguments: '{}' }),
      cancelled('m1', 1));
    expect(state.items.find((item) => item.type === 'turn')).toMatchObject({
      state: 'cancelled', text: '进行中', tools: [{ status: 'interrupted' }],
    });
    expect(state.items.find((item) => item.type === 'owner')).toMatchObject({ state: 'queued' });
  });

  it('moves one owner bubble and keeps the old and new assistant runs distinct', () => {
    const state = reduce(enqueue('m1'),
      event({ event: 'routed', message_id: 'm1', topic: 1, title: '旧话题', how: 'auto' }),
      started('m1', 1), event({ event: 'text', turn: 'm1', delta: '移动前' }),
      cancelled('m1', 1),
      event({ event: 'routed', message_id: 'm1', topic: 2, title: '新话题', how: 'moved' }),
      started('m1', 2), event({ event: 'text', turn: 'm1', delta: '移动后' }),
      event({ event: 'reasoning', turn: 'm1', delta: '继续核对' }),
      event({ event: 'tool_started', turn: 'm1', call_id: 'tc', name: 'memory', arguments: '{}' }));
    expect(state.items).toMatchObject([
      { type: 'owner', id: 'm1', key: 'owner:m1', topic: 2, state: 'started', movable: true },
      { type: 'turn', key: 'turn:m1:1', topic: 1, state: 'cancelled', text: '移动前', reasoning: '', tools: [] },
      { type: 'turn', key: 'turn:m1:2', topic: 2, state: 'running', text: '移动后', reasoning: '继续核对',
        tools: [{ id: 'tc', status: 'running' }] },
    ]);
    const returned = [cancelled('m1', 2),
      event({ event: 'routed', message_id: 'm1', topic: 1, title: '旧话题', how: 'moved' }),
      started('m1', 1)].reduce(conversationReducer, state);
    expect(returned.items).toHaveLength(3);
    expect(returned.items.at(-1)).toMatchObject({ key: 'turn:m1:1', state: 'running', text: '', tools: [] });
  });

  it('uses the latest topic title and keeps live updates newer than the topics request', () => {
    const state = reduce(
      event({ event: 'routed', message_id: 'm1', topic: 1, title: '新话题', how: 'explicit' }, 2),
      event({ event: 'topic', ...topicOne, title: '已生成标题' }, 3),
      event({ event: 'routed', message_id: 'm2', topic: 1, title: '新话题', how: 'auto' }, 4),
      event({ event: 'routed', message_id: 'm3', topic: 2, title: '第二个话题', how: 'explicit' }, 5),
      { type: 'topics', topics: [topicOne], since: 2 });
    expect(state.topics.get(1)).toMatchObject({ title: '已生成标题' });
    expect(state.topics.get(2)).toMatchObject({ title: '第二个话题', state: 'idle' });
    const refreshed = conversationReducer(state, { type: 'topics', topics: [{ ...topicOne, title: '已生成标题' }], since: 6 });
    expect(refreshed.topics.get(2)).toMatchObject({ title: '第二个话题', state: 'dormant' });
  });

  it('can finish the old turn after the moved turn has started without redirecting its deltas', () => {
    const state = reduce(started('m1', 2), event({ event: 'text', turn: 'm1', delta: '回复旧话题' }),
      started('m1', 1),
      event({ event: 'activity', busy: true, queued: 0, sleeping: false, tasks_running: 0,
        turns: [{ turn: 'm1', topic: 1 }, { turn: 'm1', topic: 2 }] }),
      event({ event: 'text', turn: 'm1', delta: '回复新话题' }),
      cancelled('m1', 2), event({ event: 'text', turn: 'm1', delta: '已继续' }));
    expect(state.items).toMatchObject([
      { key: 'turn:m1:1', text: '回复新话题已继续', state: 'running' },
      { key: 'turn:m1:2', text: '回复旧话题', state: 'cancelled' },
    ]);
    expect(state.activity.turns).toEqual([{ turn: 'm1', topic: 1 }]);
  });

  it('opens, updates and closes a prompt without admitting a stale restore', () => {
    const state = reduce(event({ event: 'prompt', ...prompt }));
    expect(state.prompts.p1).toMatchObject({ open: true, hint: '回复' });
    const updated = conversationReducer(state, event({ event: 'prompt_updated', prompt_id: 'p1', html: '选中了', buttons: [] }));
    expect(updated.prompts.p1).toMatchObject({ open: true, html: '选中了', hint: '回复', topic: 2, source: { task: 4 } });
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

  it('restores topic and task metadata when a prompt update arrives before its snapshot', () => {
    const state = reduce(event({ event: 'prompt_updated', prompt_id: 'p1', html: '更新', buttons: [] }),
      { type: 'prompts', prompts: [prompt], at });
    expect(state.items[0]).toMatchObject({ topic: 2 });
    expect(state.prompts.p1).toMatchObject({ html: '更新', topic: 2, topic_title: '工作笔记', source: { task: 4 } });
  });

  it('prevents a stale activity snapshot from overriding live updates', () => {
    const activity = { busy: true, queued: 2, sleeping: false, tasks_running: 1, turns: [{ turn: 'm1', topic: 1 }] };
    const state = reduce(event({ event: 'activity', ...activity }, 12),
      { type: 'state', activity: { ...activity, queued: 0, turns: [] }, since: 11, at },
      event({ event: 'text', turn: 'm1', delta: '重载后的回复内容' }, 13));
    expect(state.activity).toMatchObject(activity);
    expect(state.items[0]).toMatchObject({ key: 'turn:m1:1', text: '重载后的回复内容' });
  });

  it('merges history pages by global entry ID and keeps pagination independent per topic', () => {
    const item = (id: number, topic = 1) => ({ id, at, role: 'owner', text: '旧消息', topic } as const);
    const state = reduce(started('m2', 2), { type: 'history', topic: null, items: [item(4), item(5, 2)], more: true },
      { type: 'history', topic: 2, items: [item(1, 2), item(5, 2)], more: false },
      { type: 'history', topic: null, items: [item(3), item(4)], more: false });
    expect(state.history.get(null)?.items.map(({ id }) => id)).toEqual([3, 4, 5]);
    expect(state.history.get(2)?.items.map(({ id }) => id)).toEqual([1, 5]);
    expect(state.history.get(null)?.more).toBe(false);
    expect(state.items[0]).toMatchObject({ key: 'turn:m2:2', state: 'running' });
  });
});
