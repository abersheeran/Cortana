import { turnKey } from '../shared/protocol.js';
import type { Activity, HistoryItem, OwnerMessage, Prompt, ProtocolEvent, Result } from '../shared/protocol.js';

export interface ToolActivity {
  id: string;
  name: string;
  status: 'running' | 'done' | 'error' | 'interrupted';
  args?: string;
  output?: string;
}

export type ChatItem =
  | { type: 'owner'; key: string; id: string; at: number; text: string; state: 'queued' | 'started' | 'interjected' | 'cancelled' | 'failed'; error?: string }
  | { type: 'turn'; key: string; id: string; at: number; text: string; reasoning: string; tools: ToolActivity[]; state: 'running' | 'done' | 'cancelled' | 'error'; error?: string }
  | { type: 'message'; key: string; at: number; message: OwnerMessage }
  | { type: 'prompt'; key: string; id: string; at: number };

type Turn = Extract<ChatItem, { type: 'turn' }>;
type Owner = Extract<ChatItem, { type: 'owner' }>;
export type PromptCard = Prompt & { open: boolean; abandoned?: boolean };
export type HistoryPage = Result<'history'>;

export interface Conversation {
  history?: HistoryPage;
  items: ChatItem[];
  prompts: Record<string, PromptCard>;
  activity: Activity;
  lastActivity: number;
}

export const initialConversation: Conversation = {
  items: [], prompts: {},
  activity: { busy: false, queued: 0, sleeping: false, tasks_running: 0, turns: [] },
  lastActivity: 0,
};

export type ChatAction =
  | { type: 'reset' }
  | { type: 'enqueue'; id: string; text: string; at: number }
  | { type: 'rejected'; id: string; error: string }
  | { type: 'event'; event: ProtocolEvent; sequence: number; at: number }
  | { type: 'history'; items: HistoryItem[]; more: boolean }
  | { type: 'prompts'; prompts: Prompt[]; at: number }
  | { type: 'state'; activity: Activity; since: number; at: number }
  | { type: 'disconnect' };

export const ownerKey = (id: string) => 'owner:' + id;
export const promptKey = (id: string) => 'prompt:' + id;

function withOwner(items: ChatItem[], id: string, patch: Partial<Owner>) {
  const key = ownerKey(id);
  return items.map((item) => item.type === 'owner' && item.key === key ? { ...item, ...patch } : item);
}

function newTurn(id: string, at: number): Turn {
  return { type: 'turn', key: turnKey(id), id, at, text: '', reasoning: '', tools: [], state: 'running' };
}

function withActiveTurn(state: Conversation, id: string, at: number, update: (turn: Turn) => Turn): Conversation {
  const index = state.items.findIndex((item) => item.key === turnKey(id));
  const turn = state.items[index];
  if (!turn) return { ...state, items: [...state.items, update(newTurn(id, at))] };
  if (turn.type !== 'turn' || turn.state !== 'running') return state;
  const items = state.items.slice();
  items[index] = update(turn);
  return { ...state, items };
}

function withActivity(state: Conversation, activity: Activity, sequence: number, at: number): Conversation {
  // A renderer reload can miss turn_started for turns that are still running.
  const missing = activity.turns.filter((turn) => !state.items.some((item) => item.key === turnKey(turn)));
  const items = missing.length ? [...state.items, ...missing.map((turn) => newTurn(turn, at))] : state.items;
  return { ...state, activity, lastActivity: sequence, items };
}

function withPrompt(state: Conversation, prompt: PromptCard, at: number) {
  const id = prompt.prompt_id;
  const items = Object.hasOwn(state.prompts, id) ? state.items
    : [...state.items, { type: 'prompt' as const, key: promptKey(id), id, at }];
  return { ...state, items, prompts: { ...state.prompts, [id]: prompt } };
}

function interrupted(tools: ToolActivity[]): ToolActivity[] {
  return tools.map((tool) => tool.status === 'running' ? { ...tool, status: 'interrupted' } : tool);
}

export function conversationReducer(state: Conversation, action: ChatAction): Conversation {
  switch (action.type) {
    case 'reset': return initialConversation;
    case 'enqueue': {
      const { id, text, at } = action;
      return { ...state, items: [...state.items, { type: 'owner', key: ownerKey(id), id, text, at, state: 'queued' }] };
    }
    case 'rejected':
      return { ...state, items: withOwner(state.items, action.id, { state: 'failed', error: action.error }) };
    case 'history': {
      const entries = new Map(state.history?.items.map((item) => [item.id, item]));
      for (const item of action.items) entries.set(item.id, item);
      const history = { items: [...entries.values()].sort((a, b) => a.id - b.id), more: action.more };
      return { ...state, history };
    }
    case 'prompts':
      return action.prompts.reduce((current, prompt) => {
        if (Object.hasOwn(current.prompts, prompt.prompt_id)) {
          const existing = current.prompts[prompt.prompt_id];
          return withPrompt(current, {
            ...existing, hint: existing.open ? prompt.hint : '', source: prompt.source,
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
            return { ...item, state: 'error', error: '已断开', tools: interrupted(item.tools) };
          }
          if (item.type === 'owner' && item.state === 'queued') return { ...item, state: 'failed', error: '已断开' };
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
    case 'turn_started': {
      const turn = newTurn(event.turn, at);
      const items = withOwner(state.items, event.turn, { state: 'started' });
      if (!items.some((item) => item.key === turn.key)) items.push(turn);
      const turns = [...new Set([...state.activity.turns, event.turn])];
      return { ...state, items, activity: { ...state.activity, busy: true, turns }, lastActivity: sequence };
    }
    case 'interjected':
      return { ...state, items: withOwner(state.items, event.message_id, { state: 'interjected' }) };
    case 'text':
      return withActiveTurn(state, event.turn, at, (turn) => ({ ...turn, text: turn.text + event.delta }));
    case 'reasoning':
      return withActiveTurn(state, event.turn, at, (turn) => ({ ...turn, reasoning: turn.reasoning + event.delta }));
    case 'tool_started': {
      const tool: ToolActivity = { id: event.call_id, name: event.name, args: event.arguments, status: 'running' };
      return withActiveTurn(state, event.turn, at, (turn) => ({ ...turn, tools: [...turn.tools, tool] }));
    }
    case 'tool_finished':
      return withActiveTurn(state, event.turn, at, (turn) => {
        const tool = turn.tools.findLast((entry) => entry.id === event.call_id);
        const finished: ToolActivity = {
          ...tool, id: event.call_id, name: event.name, status: event.is_error ? 'error' : 'done', output: event.output,
        };
        const tools = tool ? turn.tools.map((entry) => entry === tool ? finished : entry) : [...turn.tools, finished];
        return { ...turn, tools };
      });
    case 'turn_finished': {
      const index = state.items.findIndex((item) => item.key === turnKey(event.turn));
      const owner = state.items.find((item) => item.key === ownerKey(event.turn));
      const items = event.cancelled && owner?.type === 'owner' && owner.state === 'queued'
        ? withOwner(state.items, event.turn, { state: 'cancelled' }) : state.items.slice();
      if (index >= 0 || !event.cancelled || !owner) {
        const saved = items[index];
        const turn = saved?.type === 'turn' ? saved : newTurn(event.turn, at);
        const finished: Turn = {
          ...turn, text: event.text ?? turn.text, tools: interrupted(turn.tools),
          state: event.cancelled ? 'cancelled' : event.error ? 'error' : 'done', error: event.error ?? undefined,
        };
        if (index >= 0) items[index] = finished;
        else items.push(finished);
      }
      const turns = state.activity.turns.filter((turn) => turn !== event.turn);
      return { ...state, items, activity: { ...state.activity, busy: turns.length > 0, turns }, lastActivity: sequence };
    }
    case 'message':
      return { ...state, items: [...state.items, { type: 'message', key: 'event:' + sequence, at: event.at, message: event }] };
    case 'prompt':
      return withPrompt(state, { ...event, open: true }, at);
    case 'prompt_updated':
    case 'prompt_closed': {
      const existing = Object.hasOwn(state.prompts, event.prompt_id) ? state.prompts[event.prompt_id] : undefined;
      const context = existing ?? { source: null };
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
