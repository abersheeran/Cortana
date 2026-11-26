import { turnKey } from '../shared/protocol.js';
import type { Activity, HistoryItem, OwnerMessage, Prompt, ProtocolEvent, Result, TopicStatus } from '../shared/protocol.js';

export interface ToolActivity {
  id: string;
  name: string;
  status: 'running' | 'done' | 'error' | 'interrupted';
  args?: string;
  output?: string;
}

export type ChatItem =
  | { type: 'owner'; key: string; id: string; at: number; text: string; topic?: number; movable?: boolean; state: 'queued' | 'started' | 'interjected' | 'failed'; error?: string }
  | { type: 'turn'; key: string; id: string; at: number; topic: number; text: string; reasoning: string; tools: ToolActivity[]; state: 'running' | 'done' | 'cancelled' | 'error'; error?: string }
  | { type: 'message'; key: string; at: number; topic: number | null; message: OwnerMessage }
  | { type: 'prompt'; key: string; id: string; at: number; topic: number | null };

type Turn = Extract<ChatItem, { type: 'turn' }>;
type Owner = Extract<ChatItem, { type: 'owner' }>;
export type PromptCard = Prompt & { open: boolean; abandoned?: boolean };
export type HistoryPage = Result<'history'>;
type TopicUpdate = TopicStatus & { sequence: number };

export interface Conversation {
  history: ReadonlyMap<number | null, HistoryPage>;
  topics: ReadonlyMap<number, TopicUpdate>;
  items: ChatItem[];
  prompts: Record<string, PromptCard>;
  activity: Activity;
  lastActivity: number;
}

export const initialConversation: Conversation = {
  history: new Map(), topics: new Map(), items: [], prompts: {},
  activity: { busy: false, queued: 0, sleeping: false, tasks_running: 0, turns: [] },
  lastActivity: 0,
};

export type ChatAction =
  | { type: 'reset' }
  | { type: 'enqueue'; id: string; text: string; at: number; topic?: number }
  | { type: 'rejected'; id: string; error: string }
  | { type: 'event'; event: ProtocolEvent; sequence: number; at: number }
  | { type: 'history'; topic: number | null; items: HistoryItem[]; more: boolean }
  | { type: 'topics'; topics: TopicStatus[]; since: number }
  | { type: 'prompts'; prompts: Prompt[]; at: number }
  | { type: 'state'; activity: Activity; since: number; at: number }
  | { type: 'disconnect' };

export const ownerKey = (id: string) => 'owner:' + id;
export const promptKey = (id: string) => 'prompt:' + id;

function withOwner(state: Conversation, id: string, patch: Partial<Owner>) {
  return state.items.map((item) => item.type === 'owner' && item.id === id ? { ...item, ...patch } : item);
}

function newTurn(id: string, topic: number, at: number): Turn {
  return { type: 'turn', key: turnKey(id, topic), id, topic, at, text: '', reasoning: '', tools: [], state: 'running' };
}

function withActiveTurn(state: Conversation, id: string, update: (turn: Turn) => Turn): Conversation {
  const index = state.items.findLastIndex((item) => item.type === 'turn' && item.id === id && item.state === 'running' &&
    state.activity.turns.some(({ turn, topic }) => turn === id && topic === item.topic));
  const turn = state.items[index];
  if (turn?.type !== 'turn') return state;
  const items = state.items.slice();
  items[index] = update(turn);
  return { ...state, items };
}

function withActivity(state: Conversation, activity: Activity, sequence: number, at: number): Conversation {
  // A renderer reload can miss turn_started for turns that are still running.
  const missing = activity.turns.filter(({ turn, topic }) => !state.items.some((item) => item.key === turnKey(turn, topic)));
  const items = missing.length ? [...state.items, ...missing.map(({ turn, topic }) => newTurn(turn, topic, at))] : state.items;
  return { ...state, activity, lastActivity: sequence, items };
}

function withPrompt(state: Conversation, prompt: PromptCard, at: number) {
  const id = prompt.prompt_id;
  const key = promptKey(id);
  const previous = Object.hasOwn(state.prompts, id) ? state.prompts[id] : undefined;
  const items = !previous ? [...state.items, { type: 'prompt' as const, key, id, at, topic: prompt.topic }]
    : previous.topic === prompt.topic ? state.items
    : state.items.map((item) => item.type === 'prompt' && item.key === key ? { ...item, topic: prompt.topic } : item);
  return { ...state, items, prompts: { ...state.prompts, [id]: prompt } };
}

function interrupted(tools: ToolActivity[]): ToolActivity[] {
  return tools.map((tool) => tool.status === 'running' ? { ...tool, status: 'interrupted' } : tool);
}

export function conversationReducer(state: Conversation, action: ChatAction): Conversation {
  switch (action.type) {
    case 'reset': return initialConversation;
    case 'enqueue': {
      const { id, text, at, topic } = action;
      return { ...state, items: [...state.items, { type: 'owner', key: ownerKey(id), id, text, at, topic, state: 'queued' }] };
    }
    case 'rejected':
      return { ...state, items: withOwner(state, action.id, { state: 'failed', error: action.error }) };
    case 'history': {
      const history = new Map(state.history);
      const entries = new Map(history.get(action.topic)?.items.map((item) => [item.id, item]));
      for (const item of action.items) entries.set(item.id, item);
      history.set(action.topic, { items: [...entries.values()].sort((a, b) => a.id - b.id), more: action.more });
      return { ...state, history };
    }
    case 'topics': {
      const topics = new Map(state.topics);
      const listed = new Set(action.topics.map(({ id }) => id));
      for (const topic of topics.values()) {
        if (topic.sequence <= action.since && !listed.has(topic.id)) {
          topics.set(topic.id, { ...topic, state: 'dormant', queued: 0, turn: null });
        }
      }
      for (const topic of action.topics) {
        if ((topics.get(topic.id)?.sequence ?? 0) <= action.since) {
          topics.set(topic.id, { ...topic, sequence: action.since });
        }
      }
      return { ...state, topics };
    }
    case 'prompts':
      return action.prompts.reduce((current, prompt) => {
        if (Object.hasOwn(current.prompts, prompt.prompt_id)) {
          const existing = current.prompts[prompt.prompt_id];
          return withPrompt(current, {
            ...existing, hint: existing.open ? prompt.hint : '',
            topic: prompt.topic, topic_title: prompt.topic_title, source: prompt.source,
          }, action.at);
        }
        return withPrompt(current, { ...prompt, open: true }, action.at);
      }, state);
    case 'state':
      return state.lastActivity > action.since ? state : withActivity(state, action.activity, action.since, action.at);
    case 'disconnect':
      return {
        ...state, activity: initialConversation.activity,
        prompts: Object.fromEntries(Object.entries(state.prompts).map(([id, prompt]) => [
          id, prompt.open ? { ...prompt, buttons: [], open: false, abandoned: true } : prompt,
        ])),
        items: state.items.map((item) => {
          if (item.type === 'turn' && item.state === 'running') {
            return { ...item, state: 'error', error: '后端已断开', tools: interrupted(item.tools) };
          }
          if (item.type === 'owner' && item.state === 'queued') return { ...item, state: 'failed', error: '后端已断开' };
          return item;
        }),
      };
    case 'event': return handleEvent(state, action.event, action.sequence, action.at);
  }
}

function handleEvent(state: Conversation, event: ProtocolEvent, sequence: number, at: number): Conversation {
  switch (event.event) {
    case 'activity':
      return withActivity(state, event, sequence, at);
    case 'routed': {
      const topics = new Map(state.topics);
      const known = topics.get(event.topic);
      topics.set(event.topic, known && known.state !== 'dormant' ? { ...known, sequence } : {
        id: event.topic, title: known?.title ?? event.title, state: 'idle', last_at: at, queued: 0, turn: null, sequence,
      });
      return {
        ...state, topics, items: withOwner(state, event.message_id, {
          topic: event.topic, movable: event.how !== 'command',
          ...(event.how === 'moved' ? { state: 'queued', error: undefined } : {}),
        }),
      };
    }
    case 'topic': {
      const { event: _, ...status } = event;
      return { ...state, topics: new Map(state.topics).set(status.id, { ...status, sequence }) };
    }
    case 'turn_started': {
      const turn = newTurn(event.turn, event.topic, at);
      const items = withOwner(state, event.turn, { state: 'started', topic: event.topic });
      const turns = state.activity.turns.filter((active) => active.topic !== event.topic);
      return {
        ...state, items: [...items.filter((item) => item.key !== turn.key), turn],
        activity: { ...state.activity, busy: true, turns: [...turns, { turn: event.turn, topic: event.topic }] },
        lastActivity: sequence,
      };
    }
    case 'interjected':
      return { ...state, items: withOwner(state, event.message_id, { state: 'interjected', topic: event.topic }) };
    case 'text':
      return withActiveTurn(state, event.turn, (turn) => ({ ...turn, text: turn.text + event.delta }));
    case 'reasoning':
      return withActiveTurn(state, event.turn, (turn) => ({ ...turn, reasoning: turn.reasoning + event.delta }));
    case 'tool_started': {
      const tool: ToolActivity = { id: event.call_id, name: event.name, args: event.arguments, status: 'running' };
      return withActiveTurn(state, event.turn, (turn) => ({ ...turn, tools: [...turn.tools, tool] }));
    }
    case 'tool_finished':
      return withActiveTurn(state, event.turn, (turn) => {
        const tool = turn.tools.find((entry) => entry.id === event.call_id);
        const finished: ToolActivity = {
          ...tool, id: event.call_id, name: event.name, status: event.is_error ? 'error' : 'done', output: event.output,
        };
        const tools = tool ? turn.tools.map((entry) => entry === tool ? finished : entry) : [...turn.tools, finished];
        return { ...turn, tools };
      });
    case 'turn_finished': {
      const key = turnKey(event.turn, event.topic);
      const turn = state.items.find((item): item is Turn => item.type === 'turn' && item.key === key)
        ?? newTurn(event.turn, event.topic, at);
      const finished: Turn = {
        ...turn, at, text: event.text ?? turn.text, tools: interrupted(turn.tools),
        state: event.cancelled ? 'cancelled' : event.error ? 'error' : 'done', error: event.error ?? undefined,
      };
      const items = state.items.filter((item) => item.key !== key).map((item) =>
        item.type === 'owner' && item.id === event.turn && item.topic === event.topic && item.state === 'queued'
          ? { ...item, state: 'started' as const } : item);
      const turns = state.activity.turns.filter((active) => active.turn !== event.turn || active.topic !== event.topic);
      return {
        ...state, items: [...items, finished],
        activity: { ...state.activity, busy: turns.length > 0, turns },
        lastActivity: sequence,
      };
    }
    case 'message':
      return { ...state, items: [...state.items, {
        type: 'message', key: 'event:' + sequence, at: event.at, topic: event.topic, message: event,
      }] };
    case 'prompt':
      return withPrompt(state, { ...event, open: true }, at);
    case 'prompt_updated':
    case 'prompt_closed': {
      const existing = Object.hasOwn(state.prompts, event.prompt_id) ? state.prompts[event.prompt_id] : undefined;
      const context = existing ?? { topic: null, topic_title: null, source: null };
      return event.event === 'prompt_updated'
        ? (existing && !existing.open ? state : withPrompt(state, { ...context, ...event, hint: existing?.hint ?? '', open: true }, at))
        : withPrompt(state, {
          ...context, prompt_id: event.prompt_id, html: event.html ?? existing?.html ?? '',
          hint: '', buttons: [], open: false, abandoned: event.html === null,
        }, at);
    }
    default: return state;
  }
}
