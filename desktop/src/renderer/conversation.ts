import type { Activity, HistoryItem, OwnerMessage, Prompt, ProtocolEvent } from '../shared/protocol.js';

export interface ToolActivity {
  id: string;
  name: string;
  status: 'running' | 'done' | 'error' | 'interrupted';
  args?: string;
  output?: string;
}

export type ChatItem =
  | { type: 'owner'; key: string; id: string; at: number; text: string; state: 'queued' | 'started' | 'interjected' | 'failed'; error?: string }
  | { type: 'turn'; key: string; id: string; at: number; text: string; reasoning: string; tools: ToolActivity[]; state: 'running' | 'done' | 'cancelled' | 'error'; error?: string }
  | { type: 'message'; key: string; at: number; message: OwnerMessage }
  | { type: 'prompt'; key: string; id: string; at: number };

type Turn = Extract<ChatItem, { type: 'turn' }>;
export type PromptCard = Prompt & { open: boolean; abandoned?: boolean };

export interface Conversation {
  history: HistoryItem[];
  more: boolean;
  items: ChatItem[];
  prompts: Record<string, PromptCard>;
  activity: Activity;
  lastActivity: number;
  activeTurn: string | null;
}

export const initialConversation: Conversation = {
  history: [], more: false, items: [], prompts: {},
  activity: { busy: false, queued: 0, sleeping: false, tasks_running: 0 },
  lastActivity: 0, activeTurn: null,
};

export type ChatAction =
  | { type: 'reset' }
  | { type: 'enqueue'; id: string; text: string; at: number }
  | { type: 'rejected'; id: string; error: string }
  | { type: 'event'; event: ProtocolEvent; sequence: number; at: number }
  | { type: 'history'; items: HistoryItem[]; more: boolean }
  | { type: 'prompts'; prompts: Prompt[]; at: number }
  | { type: 'state'; activity: Activity & { turn: string | null }; since: number }
  | { type: 'disconnect' };

export const ownerKey = (id: string) => 'owner:' + id;
export const turnKey = (id: string) => 'turn:' + id;
export const promptKey = (id: string) => 'prompt:' + id;

function withOwner(state: Conversation, id: string, patch: Partial<Extract<ChatItem, { type: 'owner' }>>) {
  return state.items.map((item) => item.type === 'owner' && item.id === id ? { ...item, ...patch } : item);
}

function withTurn(state: Conversation, id: string, at: number, update: (turn: Turn) => Turn, finished = false) {
  const index = state.items.findIndex((item) => item.key === turnKey(id));
  const items = state.items.slice();
  const turn = index < 0 ? {
    type: 'turn' as const, key: turnKey(id), id, at, text: '', reasoning: '', tools: [], state: 'running' as const,
  } : items[index] as Turn;
  if (index < 0) items.push(update(turn));
  else if (finished) {
    items.splice(index, 1);
    items.push(update(turn));
  } else items[index] = update(turn);
  return { ...state, items };
}

function withPrompt(state: Conversation, prompt: PromptCard, at: number) {
  const id = prompt.prompt_id;
  const key = promptKey(id);
  const items = Object.hasOwn(state.prompts, id) ? state.items : [...state.items, { type: 'prompt' as const, key, id, at }];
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
      return { ...state, items: withOwner(state, action.id, { state: 'failed', error: action.error }) };
    case 'history': {
      const entries = new Map(state.history.map((item) => [item.id, item]));
      for (const item of action.items) entries.set(item.id, item);
      return { ...state, history: [...entries.values()].sort((a, b) => a.id - b.id), more: action.more && !!action.items.length };
    }
    case 'prompts':
      return action.prompts.reduce((current, prompt) => {
        if (Object.hasOwn(current.prompts, prompt.prompt_id)) {
          const existing = current.prompts[prompt.prompt_id];
          return existing.open && !existing.hint
            ? withPrompt(current, { ...existing, hint: prompt.hint }, action.at)
            : current;
        }
        return withPrompt(current, { ...prompt, open: true }, action.at);
      }, state);
    case 'state':
      return state.lastActivity > action.since ? state : {
        ...state, activity: action.activity, activeTurn: action.activity.turn,
      };
    case 'disconnect':
      return {
        ...state, activity: initialConversation.activity, activeTurn: null,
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
      return { ...state, activity: event, lastActivity: sequence, activeTurn: event.busy ? state.activeTurn : null };
    case 'turn_started':
      return withTurn({
        ...state, items: withOwner(state, event.turn, { state: 'started' }), activeTurn: event.turn,
        lastActivity: sequence,
      }, event.turn, at, (turn) => turn);
    case 'interjected':
      return { ...state, items: withOwner(state, event.message_id, { state: 'interjected' }) };
    case 'text':
      return withTurn(state, event.turn, at, (turn) => ({ ...turn, text: turn.text + event.delta }));
    case 'reasoning':
      return withTurn(state, event.turn, at, (turn) => ({ ...turn, reasoning: turn.reasoning + event.delta }));
    case 'tool_started': {
      const tool: ToolActivity = { id: event.call_id, name: event.name, args: event.arguments, status: 'running' };
      return withTurn(state, event.turn, at, (turn) => ({ ...turn, tools: [...turn.tools, tool] }));
    }
    case 'tool_finished':
      return withTurn(state, event.turn, at, (turn) => {
        const tool = turn.tools.find((entry) => entry.id === event.call_id);
        const finished: ToolActivity = {
          ...tool, id: event.call_id, name: event.name, status: event.is_error ? 'error' : 'done', output: event.output,
        };
        const tools = tool ? turn.tools.map((entry) => entry === tool ? finished : entry) : [...turn.tools, finished];
        return { ...turn, tools };
      });
    case 'turn_finished':
      return withTurn({
        ...state, activeTurn: state.activeTurn === event.turn ? null : state.activeTurn, lastActivity: sequence,
      }, event.turn, at, (turn) => ({
        ...turn, at, text: event.text ?? turn.text, tools: interrupted(turn.tools),
        state: event.cancelled ? 'cancelled' : event.error ? 'error' : 'done', error: event.error ?? undefined,
      }), true);
    case 'message':
      return { ...state, items: [...state.items, { type: 'message', key: 'event:' + sequence, at: event.at, message: event }] };
    case 'prompt':
      return withPrompt(state, { ...event, open: true }, at);
    case 'prompt_updated':
    case 'prompt_closed': {
      const existing = Object.hasOwn(state.prompts, event.prompt_id) ? state.prompts[event.prompt_id] : undefined;
      return event.event === 'prompt_updated'
        ? (existing && !existing.open ? state : withPrompt(state, { ...event, hint: existing?.hint ?? '', open: true }, at))
        : withPrompt(state, {
          prompt_id: event.prompt_id, html: event.html ?? existing?.html ?? '',
          hint: '', buttons: [], open: false, abandoned: event.html === null,
        }, at);
    }
    default: return state;
  }
}
