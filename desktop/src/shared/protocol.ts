export interface Status {
  protocol: number;
  version: string;
  config_path: string;
  data_dir: string;
  timezone: string;
  model: string;
  tape: string;
  features: {
    claude_code: boolean;
    shell: 'auto' | 'ask' | 'allow' | null;
    mcp: boolean;
    telegram: boolean;
    sleep_idle_minutes: number;
  };
}

export interface Activity {
  busy: boolean;
  queued: number;
  sleeping: boolean;
  tasks_running: number;
}

export interface HistoryItem {
  id: number;
  at: number;
  role: 'owner' | 'cortana';
  text: string;
  tools?: { name: string; is_error: boolean }[];
  source?: 'reply' | 'task';
}

type Buttons = { label: string; data: string }[][];

export interface Prompt {
  prompt_id: string;
  html: string;
  buttons: Buttons;
  hint: string;
}

export type Answer = { button: string; text?: never } | { text: string; button?: never };

export type OwnerMessage = {
  event: 'message';
  at: number;
  text: string;
} & (
  | { kind: 'reply'; turn: string }
  | { kind: 'task'; task?: number | null }
  | { kind: 'notice' }
);

export type ProtocolEvent =
  | ({ event: 'ready' } & Status)
  | { event: 'fatal'; error: string }
  | ({ event: 'activity' } & Activity)
  | { event: 'turn_started'; turn: string }
  | { event: 'interjected'; turn: string; message_id: string }
  | { event: 'text' | 'reasoning'; turn: string; delta: string }
  | { event: 'tool_started'; turn: string; call_id: string; name: string; arguments: string }
  | { event: 'tool_finished'; turn: string; call_id: string; name: string; is_error: boolean; output: string }
  | { event: 'turn_finished'; turn: string; text: string | null; error: string | null; cancelled: boolean }
  | OwnerMessage
  | ({ event: 'prompt' } & Prompt)
  | { event: 'prompt_updated'; prompt_id: string; html: string; buttons: Buttons }
  | { event: 'prompt_closed'; prompt_id: string; html: string | null };

export const eventNames = new Set<string>([
  'ready', 'fatal', 'activity', 'turn_started', 'interjected', 'text', 'reasoning',
  'tool_started', 'tool_finished', 'turn_finished', 'message', 'prompt',
  'prompt_updated', 'prompt_closed',
] satisfies ProtocolEvent['event'][]);

export interface Task {
  id: number;
  origin: string;
  prompt: string;
  start: 'at' | 'delay' | 'now';
  every_minutes: number | null;
  created: number;
  next: number | null;
  running: boolean;
  cancellable: boolean;
}

export interface ClaudeSession {
  id: string;
  title: string;
  cwd: string;
  last_used: number;
  turns: number;
  context_tokens: number | null;
  last_request: string | null;
  last_reply: string | null;
  running: boolean;
}

export interface McpServer {
  name: string;
  description: string | null;
  transport: string;
  state: string;
  logged_in: boolean | null;
  protocol: string | null;
  tools: number;
  tools_total: number;
  dropped: number;
  prompts: number;
  has_resources: boolean;
  always_loaded: number;
  cached_at: number | null;
  changed: boolean;
  expired: boolean;
  last_error: string | null;
  denied: boolean;
  retry_in_ms: number | null;
  idle_ms: number | null;
}

export type McpStatus = { enabled: false } | {
  enabled: true;
  configured: number;
  enabled_servers: number;
  servers: McpServer[];
  mounted: string[];
  approvals: string[];
  sites: string[];
};

export interface McpPrompt {
  server: string;
  name: string;
  title: string | null;
  description: string | null;
  arguments: { name: string; description: string | null; required: boolean }[];
}

export interface Tape {
  name: string;
  entries: number;
  first_at: number;
  last_at: number;
}

export interface TranscriptHit {
  tape: string;
  id: number;
  at: number;
  role: string | null;
  name: string | null;
  text: string;
}

export interface TranscriptEntry {
  id: number;
  at: number;
  kind: 'message' | 'anchor' | 'event';
  role: 'user' | 'assistant' | 'tool' | null;
  name: string | null;
  text: string;
  is_error: boolean;
}

export interface TranscriptPage {
  entries: TranscriptEntry[];
  more_before: boolean;
  more_after: boolean;
}

type Methods = {
  send: [{ message_id: string; text: string }, object];
  stop: [undefined, { stopped: boolean }];
  history: [{ before?: number; limit?: number }, { items: HistoryItem[]; more: boolean }];
  answer: [{ prompt_id: string } & Answer, object];
  prompts: [undefined, { prompts: Prompt[] }];
  state: [undefined, Activity & { turn: string | null }];
  status: [undefined, Status];
  sleep: [undefined, { summary: string }];
  tasks: [undefined, { tasks: Task[] }];
  task_cancel: [{ id: number }, { cancelled: boolean }];
  claude_sessions: [undefined, { enabled: boolean; sessions: ClaudeSession[] }];
  mcp_status: [undefined, McpStatus];
  mcp_revoke: [{ key: string; all?: never } | { all: true; key?: never }, { removed: string[] }];
  mcp_prompts: [{ server?: string }, { prompts: McpPrompt[] }];
  tapes: [undefined, { tapes: Tape[] }];
  transcript_search: [{ query: string; tape?: string; limit?: number }, { hits: TranscriptHit[] }];
  transcript_read: [{ tape: string; from?: number; limit?: number }, TranscriptPage];
};

export type Method = keyof Methods;
export type Params<M extends Method> = Methods[M][0];
export type Result<M extends Method> = Methods[M][1];
export type RequestArgs<M extends Method> = Params<M> extends undefined ? [] : [params: Params<M>];

export const methods = {
  send: true, stop: true, history: true, answer: true, prompts: true, state: true,
  status: true, sleep: true, tasks: true, task_cancel: true, claude_sessions: true,
  mcp_status: true, mcp_revoke: true, mcp_prompts: true, tapes: true,
  transcript_search: true, transcript_read: true,
} satisfies Record<Method, true>;
