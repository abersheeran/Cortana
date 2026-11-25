import { describe, expect, it } from 'vitest';
import type { Prompt, ProtocolEvent } from '../src/shared/protocol';
import { conversationReducer, initialConversation, type ChatAction } from '../src/renderer/conversation';

const at = 1_700_000_000_000;
const enqueue = (id: string) => ({ type: 'enqueue', id, text: id, at } as const);
const event = (value: ProtocolEvent, sequence = 1) => ({ type: 'event', event: value, sequence, at } as const);
const reduce = (...actions: ChatAction[]) => actions.reduce(conversationReducer, initialConversation);
const prompt: Prompt = { prompt_id: 'p1', html: '<b>确认</b>', buttons: [[{ label: '允许', data: 'allow' }]], hint: '回复' };

describe('conversation reducer', () => {
  it('moves queued messages to started and interjected only on the corresponding event', () => {
    const state = reduce(enqueue('m1'), event({ event: 'turn_started', turn: 'm1' }), enqueue('m2'), enqueue('m3'),
      event({ event: 'interjected', turn: 'm1', message_id: 'm2' }));
    expect(state.items.filter((item) => item.type === 'owner').map(({ state }) => state)).toEqual(['started', 'interjected', 'queued']);
    expect(state.activeTurn).toBe('m1');
  });

  it('streams text, reasoning and a tool preview, then uses the authoritative final text', () => {
    const state = reduce(event({ event: 'turn_started', turn: 'm1' }),
      event({ event: 'text', turn: 'm1', delta: '查到' }), event({ event: 'text', turn: 'm1', delta: '了' }),
      event({ event: 'reasoning', turn: 'm1', delta: '先检查' }),
      event({ event: 'tool_started', turn: 'm1', call_id: 'tc', name: 'memory', arguments: '{}' }),
      event({ event: 'tool_finished', turn: 'm1', call_id: 'tc', name: 'memory', is_error: false, output: '资料' }));
    expect(state.items[0]).toMatchObject({ type: 'turn', text: '查到了', reasoning: '先检查',
      tools: [{ id: 'tc', name: 'memory', args: '{}', output: '资料', status: 'done' }] });
    const finished = conversationReducer(state, event({ event: 'turn_finished', turn: 'm1', text: '最终回复', cancelled: false, error: null }));
    expect(finished.items[0]).toMatchObject({ type: 'turn', state: 'done', text: '最终回复' });
    expect(finished.activeTurn).toBeNull();
  });

  it('keeps partial text on cancellation, marks incomplete tools and leaves the queue intact', () => {
    const state = reduce(event({ event: 'turn_started', turn: 'm1' }), enqueue('m2'),
      event({ event: 'text', turn: 'm1', delta: '进行中' }),
      event({ event: 'tool_started', turn: 'm1', call_id: 'tc', name: 'memory', arguments: '{}' }),
      event({ event: 'turn_finished', turn: 'm1', cancelled: true, text: null, error: null }));
    expect(state.items.find((item) => item.type === 'turn')).toMatchObject({
      state: 'cancelled', text: '进行中', tools: [{ status: 'interrupted' }],
    });
    expect(state.items.find((item) => item.type === 'owner')).toMatchObject({ state: 'queued' });
  });

  it('opens, updates and closes a prompt without admitting a stale restore', () => {
    const state = reduce(event({ event: 'prompt', ...prompt }));
    expect(state.prompts.p1).toMatchObject({ open: true, hint: '回复' });
    const updated = conversationReducer(state, event({ event: 'prompt_updated', prompt_id: 'p1', html: '选中了', buttons: [] }));
    expect(updated.prompts.p1).toMatchObject({ open: true, html: '选中了', hint: '回复' });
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

  it('prevents a stale activity snapshot from overriding live updates', () => {
    const activity = { busy: true, queued: 2, sleeping: false, tasks_running: 1 };
    const state = reduce(event({ event: 'activity', ...activity }, 12),
      { type: 'state', activity: { ...activity, queued: 0, turn: null }, since: 11 });
    expect(state.activity).toMatchObject(activity);
  });

  it('merges history pages by entry ID', () => {
    const item = (id: number) => ({ id, at, role: 'owner', text: '旧消息' } as const);
    const state = reduce({ type: 'history', items: [item(4), item(5)], more: true },
      { type: 'history', items: [item(3), item(4)], more: false });
    expect(state.history.map(({ id }) => id)).toEqual([3, 4, 5]);
    expect(state.more).toBe(false);
  });
});
