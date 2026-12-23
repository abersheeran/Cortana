import { turnKey } from '../shared/protocol.js';
import type { Activity, HistoryItem, OwnerMessage, Prompt, ProtocolEvent, PublicAttachment, ReplyReference, Result, StepTrace, StepToolTrace } from '../shared/protocol.js';

export type ChatItem =
  | { type: 'owner'; key: string; id: string; at: number; text: string; attachments?: PublicAttachment[];
    historyId?: number; replyTo?: ReplyReference; interjectedTurn?: string;
    state: 'queued' | 'started' | 'interjected' | 'cancelled' | 'failed'; error?: string }
  | { type: 'turn'; key: string; id: string; at: number; text: string; textStep?: number; steps: StepTrace[];
      historyId?: number;
      state: 'running' | 'done' | 'cancelled' | 'interrupted' | 'error'; finishedAt?: number; error?: string }
  | { type: 'message'; key: string; at: number; message: OwnerMessage }
  | { type: 'prompt'; key: string; id: string; at: number };

export type Turn = Extract<ChatItem, { type: 'turn' }>;
export type Owner = Extract<ChatItem, { type: 'owner' }>;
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

/** Exclude persisted replies that have already arrived through the event stream. */
export function visibleHistory(history: HistoryPage | undefined, items: ChatItem[]) {
  const saved = history?.items ?? [];
  if (!items.length || !saved.length) return saved;
  const ids = new Set<number>();
  const legacy = new Set<string>();
  for (const item of items) {
    if (item.type === 'prompt') continue;
    const id = item.type === 'message' ? item.message.history_id : item.historyId;
    if (id != null) {
      if (id >= saved[0].id && id <= saved[saved.length - 1].id) ids.add(id);
    }
    else if (item.type === 'message') legacy.add(JSON.stringify([item.at, item.message.kind, item.message.text]));
  }
  if (!ids.size && !legacy.size) return saved;
  const shown = saved.filter((item) => !ids.has(item.id) &&
    (!item.source || !legacy.size || !legacy.has(JSON.stringify([item.at, item.source, item.text]))));
  return shown.length === saved.length ? saved : shown;
}

/** Old task replies carry the task number in a text prefix instead of a separate field. */
export function taskResultText(text: string, task?: number | null) {
  const prefix = /^\[Task #(\d+)\]\s*/.exec(text);
  return { body: prefix ? text.slice(prefix[0].length) : text, taskId: task ?? (prefix ? Number(prefix[1]) : null) };
}

/** Links refer only to task deliveries already visible on the desktop timeline. */
export function recentResults(chat: Conversation) {
  const results: { key: string; at: number; body: string; taskId: number | null }[] = [];
  const max = 5;
  for (let i = chat.items.length - 1; i >= 0 && results.length < max; i--) {
    const item = chat.items[i];
    if (item.type === 'message' && item.message.kind === 'task') {
      results.push({ key: item.key, at: item.at, ...taskResultText(item.message.text, item.message.task) });
    }
  }
  if (results.length === max) return results;
  const history = visibleHistory(chat.history, chat.items);
  for (let i = history.length - 1; i >= 0 && results.length < max; i--) {
    const item = history[i];
    if (item.source === 'task' && item.role === 'cortana') {
      results.push({ key: 'history:' + item.id, at: item.at, ...taskResultText(item.text, item.task) });
    }
  }
  return results;
}

export type ChatAction =
  | { type: 'reset' }
  | { type: 'enqueue'; id: string; text: string; at: number; attachments?: PublicAttachment[]; replyTo?: ReplyReference }
  | { type: 'attachments_saved'; id: string; attachments: PublicAttachment[] }
  | { type: 'rejected'; id: string; error: string }
  | { type: 'event'; event: ProtocolEvent; sequence: number; at: number }
  | { type: 'history'; items: HistoryItem[]; more: boolean }
  | { type: 'prompts'; prompts: Prompt[]; at: number }
  | { type: 'state'; activity: Activity; since: number; at: number }
  | { type: 'disconnect'; at: number };

export const ownerKey = (id: string) => 'owner:' + id;
export const promptKey = (id: string) => 'prompt:' + id;

export function turnStartedAt(turn: Turn) {
  return Math.min(turn.at, turn.steps[0]?.started_at ?? turn.at);
}

function withOwner(items: ChatItem[], id: string, patch: Partial<Owner>) {
  const key = ownerKey(id);
  return items.map((item) => item.type === 'owner' && item.key === key ? { ...item, ...patch } : item);
}

function newTurn(id: string, at: number): Turn {
  return { type: 'turn', key: turnKey(id), id, at, text: '', steps: [], state: 'running' };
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

function withStep(turn: Turn, number: number | undefined, startedAt: number | undefined, update: (step: StepTrace) => StepTrace): Turn {
  const step = number ?? turn.steps.at(-1)?.step ?? 1;
  const index = turn.steps.findIndex((entry) => entry.step === step);
  const steps = turn.steps.slice();
  if (index >= 0) steps[index] = update(steps[index]);
  else {
    steps.push(update({ step, started_at: startedAt, status: 'running', tools: [] }));
    steps.sort((a, b) => a.step - b.step);
  }
  return { ...turn, steps };
}

function elapsed(start: number | undefined, end: number) {
  return start !== undefined && end >= start ? end - start : undefined;
}

function interruptTools(tools: StepToolTrace[], at: number): StepToolTrace[] {
  return tools.map((tool) => tool.status === 'running' ? {
    ...tool, status: 'interrupted', is_error: true, finished_at: at, duration_ms: elapsed(tool.started_at, at),
  } : tool);
}

function finishTurn(turn: Turn, at: number, state: Exclude<Turn['state'], 'running'>, error?: string): Turn {
  return {
    ...turn, state, error, finishedAt: at,
    steps: turn.steps.map((step) => {
      const tools = interruptTools(step.tools, at);
      if (step.status !== 'running') return { ...step, tools };
      const status = state === 'error' ? 'error' : state !== 'done' || tools.some((tool) => tool.status === 'interrupted')
        ? 'interrupted' : 'done';
      return { ...step, status, tools, error: status === 'error' ? error : undefined,
        finished_at: at, duration_ms: elapsed(step.started_at, at) };
    }),
  };
}

export function conversationReducer(state: Conversation, action: ChatAction): Conversation {
  switch (action.type) {
    case 'reset': return initialConversation;
    case 'enqueue': {
      const { id, text, at, attachments } = action;
      return { ...state, items: [...state.items, { type: 'owner', key: ownerKey(id), id, text, at, state: 'queued',
        ...(action.replyTo && { replyTo: action.replyTo }),
        ...(attachments?.length ? { attachments } : {}) }] };
    }
    case 'attachments_saved':
      return { ...state, items: withOwner(state.items, action.id, { attachments: action.attachments }) };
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
            return finishTurn(item, action.at, 'interrupted', '已断开');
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
    case 'message_saved': {
      const type = event.role === 'owner' ? 'owner' : 'turn';
      return { ...state, items: state.items.map((item) => item.type === type && item.id === event.message_id
        ? { ...item, historyId: event.history_id } : item) };
    }
    case 'turn_started': {
      const turn = newTurn(event.turn, at);
      const items = withOwner(state.items, event.turn, { state: 'started' });
      if (!items.some((item) => item.key === turn.key)) items.push(turn);
      const turns = [...new Set([...state.activity.turns, event.turn])];
      return { ...state, items, activity: { ...state.activity, busy: true, turns }, lastActivity: sequence };
    }
    case 'interjected':
      return { ...state, items: withOwner(state.items, event.message_id, { state: 'interjected', interjectedTurn: event.turn }) };
    case 'step_started': {
      const next = withActiveTurn(state, event.turn, at, (turn) => {
        const closed: Turn = {
          ...turn,
          steps: turn.steps.map((step) => step.step < event.step && step.status === 'running'
            ? { ...step, status: 'done', finished_at: event.at, duration_ms: elapsed(step.started_at, event.at),
                tools: interruptTools(step.tools, event.at) }
            : step),
        };
        return withStep(closed, event.step, event.at, (step) =>
          ({ ...step, started_at: event.at, compacted: event.compacted }));
      });
      const turnIndex = next.items.findIndex((item) => item.key === turnKey(event.turn) && item.type === 'turn' && item.state === 'running');
      const lastInterjectedIndex = next.items.findLastIndex((item) => item.type === 'owner' && item.interjectedTurn === event.turn);
      if (turnIndex >= 0 && lastInterjectedIndex > turnIndex) {
        const items = next.items.slice();
        const [moved] = items.splice(turnIndex, 1);
        items.splice(lastInterjectedIndex, 0, moved);
        return { ...next, items };
      }
      return next;
    }
    case 'step_updated':
      return withActiveTurn(state, event.turn, at, (turn) => withStep(turn, event.step, undefined, (step) => ({
        ...step, llm_duration_ms: event.llm_duration_ms ?? step.llm_duration_ms, usage: event.usage ?? step.usage,
      })));
    case 'step_finished':
      return withActiveTurn(state, event.turn, at, (turn) => withStep(turn, event.step, event.at - event.duration_ms, (step) => ({
        ...step, status: event.status, finished_at: event.at, duration_ms: event.duration_ms,
        llm_duration_ms: event.llm_duration_ms ?? step.llm_duration_ms, usage: event.usage ?? step.usage, error: event.error,
        tools: interruptTools(step.tools, event.at),
      })));
    case 'text':
      return withActiveTurn(state, event.turn, at, (turn) => {
        const latest = turn.steps.at(-1);
        // On older backends, text after a tool batch is the reply unless a new step is announced.
        const textStep = event.step ?? (latest?.tools.length ? undefined : latest?.step ?? 1);
        const next = event.step === undefined ? turn : withStep(turn, event.step, at, (step) => step);
        return { ...next, text: turn.text + event.delta, textStep };
      });
    case 'reasoning':
      return withActiveTurn(state, event.turn, at, (turn) => withStep(turn, event.step, at, (step) =>
        ({ ...step, reasoning: (step.reasoning ?? '') + event.delta })));
    case 'step_reset':
      return withActiveTurn(state, event.turn, at, (turn) => {
        const latest = turn.steps.at(-1);
        if (event.step === undefined && latest?.tools.length) {
          return turn.textStep === undefined ? { ...turn, text: '' } : turn;
        }
        const stepNumber = event.step ?? latest?.step ?? 1;
        const steps = turn.steps.map((step) => step.step === stepNumber ? { ...step, reasoning: undefined } : step);
        const clearText = turn.textStep === stepNumber || (event.step === undefined && turn.textStep === undefined);
        return clearText ? { ...turn, steps, text: '', textStep: undefined } : { ...turn, steps };
      });
    case 'tool_started': {
      const startedAt = event.at ?? at;
      const tool: StepToolTrace = { call_id: event.call_id, name: event.name, arguments: event.arguments,
        arguments_truncated: event.arguments_truncated, summary: event.summary, started_at: startedAt, status: 'running' };
      return withActiveTurn(state, event.turn, at, (turn) => {
        const number = event.step ?? turn.steps.at(-1)?.step ?? 1;
        const note = turn.textStep === number ? turn.text : '';
        const next = withStep(turn, number, startedAt, (step) => ({ ...step,
          tools: [...step.tools, tool], note: note.trim() ? (step.note ?? '') + note : step.note }));
        return turn.textStep === number ? { ...next, text: '', textStep: undefined } : next;
      });
    }
    case 'tool_finished':
      return withActiveTurn(state, event.turn, at, (turn) => {
        const finishedAt = event.at ?? at;
        const number = event.step ?? turn.steps.findLast((step) =>
          step.tools.some((tool) => tool.call_id === event.call_id && tool.status === 'running'))?.step;
        return withStep(turn, number, undefined, (step) => {
          const index = step.tools.findLastIndex((tool) => tool.call_id === event.call_id && tool.status === 'running');
          const tool = step.tools[index];
          const duration = event.duration_ms ?? elapsed(tool?.started_at, finishedAt);
          const finished: StepToolTrace = { ...tool, call_id: event.call_id, name: event.name,
            status: event.is_error ? 'error' : 'done', is_error: event.is_error,
            output: event.output, output_truncated: event.output_truncated,
            started_at: tool?.started_at ?? (duration === undefined ? undefined : finishedAt - duration),
            finished_at: finishedAt, duration_ms: duration };
          const tools = step.tools.slice();
          if (index < 0) tools.push(finished);
          else tools[index] = finished;
          return { ...step, tools };
        });
      });
    case 'turn_finished': {
      const index = state.items.findIndex((item) => item.key === turnKey(event.turn));
      const owner = state.items.find((item) => item.key === ownerKey(event.turn));
      const items = event.cancelled && owner?.type === 'owner' && owner.state === 'queued'
        ? withOwner(state.items, event.turn, { state: 'cancelled' }) : state.items.slice();
      if (index >= 0 || !event.cancelled || !owner) {
        const saved = items[index];
        const turn = saved?.type === 'turn' ? saved : newTurn(event.turn, at);
        const finished = finishTurn({ ...turn, text: event.text ?? turn.text }, at,
          event.cancelled ? 'cancelled' : event.error ? 'error' : 'done', event.error ?? undefined);
        if (index >= 0) items[index] = finished;
        else items.push(finished);
      }
      const turns = state.activity.turns.filter((turn) => turn !== event.turn);
      return { ...state, items, activity: { ...state.activity, busy: turns.length > 0, turns }, lastActivity: sequence };
    }
    case 'message': {
      const entry: ChatItem = { type: 'message', key: 'event:' + sequence, at: event.at, message: event };
      if (event.kind === 'reply' && event.turn) {
        const turnIndex = state.items.findIndex((item) => item.key === turnKey(event.turn!) && item.type === 'turn' && item.state === 'running');
        if (turnIndex >= 0) {
          const items = state.items.slice();
          items.splice(turnIndex, 0, entry);
          return { ...state, items };
        }
      }
      return { ...state, items: [...state.items, entry] };
    }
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
