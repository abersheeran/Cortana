import { revealLabel } from '../platform';
import {
  Fragment, createContext, memo, useCallback, useContext, useEffect, useId, useLayoutEffect, useMemo, useRef, useState,
  type DragEvent, type FormEvent, type KeyboardEvent, type ReactNode, type RefObject,
} from 'react';
import { maxAttachments, type Answer, type HistoryItem, type PublicAttachment, type ReplyReference, type TurnTrace } from '../../shared/protocol.js';
import { api } from '../api';
import { incomingFiles, type DraftAttachment } from '../attachments';
import { CopyButton, duringComposition, ErrorLine, Icon, LocalFileContext, Markdown, PresenceMark, PromptHtml, useMinWidth, type OpenLocalFile } from '../components';
import { promptKey, taskResultText, turnStartedAt, visibleHistory, type ChatItem, type Conversation, type HistoryPage, type Owner, type PromptCard, type Turn } from '../conversation';
import { errorText, fileSize, localTime } from '../format';
import { runningTaskCount, type TasksState } from '../tasks';
import type { useMessageDraft } from '../use-desktop';
import { TaskStarters } from './work';
import { ActivityRail, StopRepliesButton } from './activity';
import { needsMacPermissions, PermissionHint } from './permissions';
import { hasProgress, TaskTraceLoader, TurnProgress } from './progress';

const commands = [
  { command: '/dream', label: '整理记忆' },
  { command: '/mcp', label: '查看 MCP 状态' },
  { command: '/mcp prompts', label: '查看服务器提示词' },
  { command: '/skill', label: '查看已安装的 skill' },
  { command: '/stop', label: '停止当前正在进行的回复' },
];

type MessageDraft = ReturnType<typeof useMessageDraft>;

interface ReplyOrigin {
  id?: number;
  key?: string;
  text: string;
}

const ReplyActions = createContext<{
  select?: (target: ReplyReference) => void;
  locate: (id: number) => void;
  locateOrigin: (origin: ReplyOrigin) => void;
  selectedId?: number;
  peekaboo?: string;
} | null>(null);

function replyPreview(text: string) {
  const chars = Array.from(text.slice(0, 401));
  return chars.length > 200 ? chars.slice(0, 200).join('') + '…' : text;
}

function ownerOriginPreview(owner: Owner) {
  const preview = [owner.text, ...(owner.attachments ?? []).map((file) => '[附件] ' + file.name)].filter(Boolean).join('\n');
  return replyPreview(preview);
}

function ReplyButton({ id, role, text, attachments }: {
  id?: number; role: ReplyReference['role']; text: string; attachments?: PublicAttachment[];
}) {
  const actions = useContext(ReplyActions);
  const select = actions?.select;
  if (!select || !id || (!text.trim() && !attachments?.length)) return null;
  const choose = () => {
    const preview = [text, ...(attachments ?? []).map((file) => '[附件] ' + file.name)].filter(Boolean).join('\n');
    select({ id, role, text: replyPreview(preview) });
  };
  const selected = actions.selectedId === id;
  return <button type="button" className="button quiet icon-button reply-button" aria-label="回复此消息"
    aria-pressed={selected} title={selected ? '取消回复' : '回复此消息'} onClick={choose}><Icon name="reply" /></button>;
}

function Quote({ target }: { target: ReplyReference }) {
  const actions = useContext(ReplyActions);
  const author = target.role === 'owner' ? '你' : 'Cortana';
  return <button type="button" className="reply-quote" title={'定位原消息 · ' + target.text}
    aria-label={`定位原消息 · ${author} · ${target.text}`} onClick={() => actions?.locate(target.id)}>
    <Icon name="reply" /><strong>{author}</strong><span dir="auto">{target.text}</span>
  </button>;
}

function Composer({ busy, disabled, featureMenuOpen, value, box, onSend }: {
  busy: boolean; disabled: boolean; featureMenuOpen: boolean; value: MessageDraft; box: RefObject<HTMLTextAreaElement | null>;
  onSend: (text: string, attachments: DraftAttachment[]) => Promise<boolean>;
}) {
  const { text: draft, setText: setDraft, replyTo, setReplyTo, files, sending, error: sendError, setError: setSendError } = value;
  const [menuOpen, setMenuOpen] = useState(false);
  const [selection, setSelection] = useState(-1);
  const composing = useRef(false);
  const menu = useRef<HTMLDivElement>(null);
  const toggle = useRef<HTMLButtonElement>(null);
  const menuId = useId();
  const hasFiles = files.drafts.length > 0;
  const choices = !hasFiles && !replyTo && draft.startsWith('/') ? commands.filter(({ command }) => command.startsWith(draft)) : [];
  const showMenu = menuOpen && choices.length > 0 && !disabled && !sending && !featureMenuOpen;
  const canSend = !disabled && !sending && !files.importing && (!!draft.trim() || hasFiles);
  const canEditFiles = !disabled && !sending && !files.importing;

  useEffect(() => {
    if (featureMenuOpen) setMenuOpen(false);
  }, [featureMenuOpen]);

  useEffect(() => {
    if (!showMenu) return;
    const outside = (event: PointerEvent) => {
      const target = event.target as Node;
      if (!menu.current?.contains(target) && !toggle.current?.contains(target) && target !== box.current) setMenuOpen(false);
    };
    const blur = () => setMenuOpen(false);
    document.addEventListener('pointerdown', outside);
    window.addEventListener('blur', blur);
    return () => {
      document.removeEventListener('pointerdown', outside);
      window.removeEventListener('blur', blur);
    };
  }, [box, showMenu]);

  useLayoutEffect(() => {
    if (showMenu && selection >= 0) menu.current?.children[selection]?.scrollIntoView?.({ block: 'nearest' });
  }, [showMenu, selection]);

  const useChoice = (index: number) => {
    setDraft(choices[index].command);
    setMenuOpen(false);
    setSelection(-1);
    box.current?.focus();
  };

  const clear = () => {
    setDraft('');
    setReplyTo(undefined);
    setMenuOpen(false);
    setSelection(-1);
  };

  const cancelReply = () => {
    setReplyTo(undefined);
    setMenuOpen(false);
    setSendError('');
    box.current?.focus();
  };

  const submit = (event?: FormEvent) => {
    event?.preventDefault();
    if (!canSend || files.locked.current || composing.current) return;
    setSendError('');
    if (replyTo && !hasFiles && /^\/(?:(?:stop|dream)$|(?:start|mcp|skill)(?:\s|$))/.test(draft.trim())) {
      setSendError('使用应用命令前，请先取消回复。');
      return;
    }
    if (!hasFiles && !replyTo) {
      clear();
      void onSend(draft, []);
      return;
    }
    void onSend(draft, files.drafts).then((sent) => {
      if (sent) {
        clear();
        files.clear();
      } else {
        setSendError(replyTo ? '回复未发送，草稿已保留。' : '附件发送失败，可以重试。');
      }
    });
  };

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (duringComposition(event, composing.current)) return;
    if (event.key === 'Escape' && showMenu) {
      event.preventDefault();
      setMenuOpen(false);
      return;
    }
    if (event.key === 'Escape' && replyTo) {
      event.preventDefault();
      cancelReply();
      return;
    }
    if (showMenu && (event.key === 'ArrowDown' || event.key === 'ArrowUp')) {
      event.preventDefault();
      const step = event.key === 'ArrowDown' ? 1 : -1;
      setSelection((index) => index < 0 ? (step === 1 ? 0 : choices.length - 1) : (index + step + choices.length) % choices.length);
      return;
    }
    if (showMenu && !event.shiftKey && (event.key === 'Tab' || (event.key === 'Enter' && selection >= 0))) {
      event.preventDefault();
      useChoice(Math.max(0, selection));
      return;
    }
    if (event.key === 'Enter' && !event.shiftKey && !event.metaKey && !event.ctrlKey && !event.altKey) {
      event.preventDefault();
      submit();
    }
  };

  return <form className="composer" aria-label="发送消息" onSubmit={submit}>
    {showMenu && <div className="command-menu" ref={menu} id={menuId} aria-label="应用命令" role="listbox">
      {choices.map(({ command, label }, index) => <button type="button" role="option" aria-selected={index === selection}
        id={menuId + '-' + index} tabIndex={-1} key={command} onClick={() => useChoice(index)}>
        <code>{command}</code><span>{label}</span>
      </button>)}
    </div>}
    <div className={'composer-field' + (hasFiles || draft.includes('\n') ? ' expanded' : '')}>
      {replyTo && <div className="reply-draft" role="group" aria-label="正在回复" aria-live="polite">
        <Quote target={replyTo} />
        <button className="button quiet icon-button" type="button" aria-label="取消回复" title="取消回复 · Esc"
          disabled={sending} onClick={cancelReply}><Icon name="close" /></button>
      </div>}
      {hasFiles && <ul className="composer-attachments" aria-label="待发送的附件">
        {files.drafts.map(({ id, info, thumbnail }) => <li className="attachment-draft" key={id}>
          <AttachmentFace info={info} thumbnail={thumbnail} />
          <button className="button quiet icon-button attachment-remove" type="button" disabled={!canEditFiles}
            aria-label={`移除附件 ${info.name}`} title="移除附件" onClick={() => files.remove(id)}><Icon name="close" /></button>
        </li>)}
      </ul>}
      <div className="composer-actions">
        <button type="button" className="button quiet icon-button" title="添加附件" aria-label="添加附件"
          disabled={!canEditFiles || files.drafts.length >= maxAttachments}
          onClick={() => void files.pick().then(() => box.current?.focus())}><Icon name="plus" /></button>
        <button type="button" ref={toggle} className="button quiet icon-button" title="应用命令" aria-label="应用命令"
          aria-expanded={showMenu} aria-controls={showMenu ? menuId : undefined}
          disabled={!canEditFiles || !!replyTo || hasFiles || (!!draft.trim() && !choices.length)} onClick={() => {
            if (!draft.trim()) setDraft('/');
            setMenuOpen(!showMenu);
            setSelection(-1);
            box.current?.focus();
          }}><Icon name="slash" /></button>
      </div>
      <textarea ref={box} autoFocus={!!draft || !!replyTo} aria-label="消息"
        placeholder={replyTo ? '写下回复…' : busy ? '想补充什么？' : '给 Cortana 发消息…'}
        title="Enter 发送，Shift+Enter 换行"
        aria-controls={showMenu ? menuId : undefined}
        aria-activedescendant={showMenu && selection >= 0 ? menuId + '-' + selection : undefined}
        value={draft} disabled={disabled || sending} rows={1}
        onKeyDown={onKeyDown}
        onPaste={(event) => {
          const inputs = incomingFiles(event.clipboardData, api.pathForFile, true);
          if (!inputs.length) return;
          event.preventDefault();
          if (canEditFiles) void files.receive(inputs);
        }}
        onCompositionStart={() => { composing.current = true; }}
        onCompositionEnd={() => { composing.current = false; }}
        onChange={(event) => {
          const value = event.target.value;
          setDraft(value);
          setSendError('');
          setMenuOpen(value.startsWith('/'));
          setSelection(-1);
        }} />
      <button className="button primary send-button" type="submit" disabled={!canSend}
        aria-label={sending ? '发送中…' : replyTo ? '发送回复' : busy ? '插话' : '发送'}
        title={replyTo ? '发送回复 · Enter' : busy ? '插话 · Enter' : '发送 · Enter'}>
        <Icon name="send" />
      </button>
    </div>
    <ErrorLine>{[...files.errors, sendError].filter(Boolean).join(' ')}</ErrorLine>
  </form>;
}

function Time({ at, timezone }: { at: number; timezone: string }) {
  return <time dateTime={new Date(at).toISOString()}>{localTime(at, timezone).time}</time>;
}

function AttachmentFace({ info, thumbnail }: { info: PublicAttachment; thumbnail?: string }) {
  const [failed, setFailed] = useState('');
  return <>
    <span className="attachment-icon">
      {thumbnail && thumbnail !== failed
        ? <img src={thumbnail} alt="" loading="lazy" draggable={false} onError={() => setFailed(thumbnail)} />
        : <Icon name="file" />}
    </span>
    <span className="attachment-label">
      <bdi className="attachment-name">{info.name}</bdi>
      {info.size !== undefined && <span className="attachment-size">{fileSize(info.size)}</span>}
    </span>
  </>;
}

function OwnerAttachment({ info }: { info: PublicAttachment }) {
  const [preview, setPreview] = useState<{ path: string; url: string }>();
  const [error, setError] = useState('');
  const path = info.path;
  useEffect(() => {
    if (!path || !info.is_image) return;
    let active = true;
    void api.attachmentPreview(path).then((url) => {
      if (active && url) setPreview({ path, url });
    }).catch(() => {});
    return () => { active = false; };
  }, [path, info.is_image]);
  const face = <AttachmentFace info={info} thumbnail={preview?.path === path ? preview?.url : undefined} />;
  return <li className="owner-attachment">
    {path ? <button className="attachment-card" type="button" title={info.name}
      aria-label={`${revealLabel} ${info.name}`}
      onClick={() => void api.revealAttachment(path).then(() => setError('')).catch((error) => setError(errorText(error)))}>
      {face}
    </button> : <span className="attachment-card" title={info.name}>{face}</span>}
    <ErrorLine>{error || info.note}</ErrorLine>
  </li>;
}

function OwnerMessage({ text, at, timezone, id, status, error, attachments, historyId, replyTo }: {
  text: string; at: number; timezone: string; id: string; status?: string; error?: string; attachments?: PublicAttachment[];
  historyId?: number; replyTo?: ReplyReference;
}) {
  const content = <>
    {text.trim() && <p className="owner-text">{text}</p>}
    {!!attachments?.length && <ul className="owner-attachments" aria-label="附件">
      {attachments.map((info, index) => <OwnerAttachment info={info} key={index} />)}
    </ul>}
  </>;
  return <article className="message owner" id={id} data-history-id={historyId} aria-label="你">
    {replyTo ? <div className="owner-reply"><Quote target={replyTo} />{content}</div> : content}
    <footer className="message-meta">
      {text.trim() && <CopyButton text={text} label="复制此消息" iconOnly />}
      <ReplyButton id={historyId} role="owner" text={text} attachments={attachments} />
      {status && <span role="status">{status}</span>}
      <Time at={at} timezone={timezone} />
    </footer>
    <ErrorLine>{error}</ErrorLine>
  </article>;
}

function Reply({ id, at, timezone, text, task, taskReplyId, taskResult = false, children, historyId, trace, inReplyTo }: {
  id: string; at: number; timezone: string; text: string; task?: number | null; taskReplyId?: number | null;
  taskResult?: boolean; children?: ReactNode; historyId?: number; trace?: TurnTrace; inReplyTo?: ReplyOrigin;
}) {
  const onLocalFile = useContext(LocalFileContext);
  const actions = useContext(ReplyActions);
  const { body, taskId } = taskResult ? taskResultText(text, task) : { body: text, taskId: null };
  return <article className="message assistant" id={id} data-history-id={historyId} aria-label={taskResult ? '后台任务结果' : 'Cortana 回复'}>
    {taskResult && <header className="task-origin"><Icon name="result" />
      {taskId == null ? '后台任务' : '后台任务 · #' + taskId}</header>}
    {!taskResult && inReplyTo && <button type="button" className="reply-origin"
      title={'定位原请求 · ' + inReplyTo.text}
      aria-label={'回应原请求 · ' + inReplyTo.text}
      onClick={() => actions?.locateOrigin(inReplyTo)}>
      <Icon name="reply" /><strong>回应</strong><span dir="auto">{inReplyTo.text}</span>
    </button>}
    {children}
    {taskResult && taskId != null && <TaskTraceLoader taskId={taskId} replyId={taskReplyId}
      onlyIfSingle={taskReplyId == null} timezone={timezone} />}
    {body && <Markdown text={body} onLocalFile={onLocalFile} />}
    {trace?.status !== 'running' && needsMacPermissions(body, trace?.steps, actions?.peekaboo) &&
      <PermissionHint onReply={historyId && text.trim() && actions?.select && !actions.selectedId
        ? () => actions.select?.({ id: historyId, role: 'cortana', text: replyPreview(text) })
        : undefined} />}
    <footer className="message-meta">
      <Time at={at} timezone={timezone} />
      <ReplyButton id={historyId} role="cortana" text={text} />
      {body && <CopyButton text={body} label="复制此消息" iconOnly />}
    </footer>
  </article>;
}

const Message = memo(function Message({ item, timezone, prompt, hasPendingPrompt, onOpenPrompts, inReplyTo }: {
  item: ChatItem; timezone: string; prompt?: PromptCard; hasPendingPrompt: boolean; onOpenPrompts: (id: string) => void;
  inReplyTo?: ReplyOrigin;
}) {
  const onLocalFile = useContext(LocalFileContext);
  switch (item.type) {
    case 'owner': {
      const status = { queued: '排队中', interjected: '已插话', cancelled: '已停止', started: '', failed: '' }[item.state];
      return <OwnerMessage id={item.key} text={item.text} at={item.at} timezone={timezone}
        historyId={item.historyId} replyTo={item.replyTo} status={status} error={item.error} attachments={item.attachments} />;
    }
    case 'turn': {
      if (item.state === 'done' && !item.text && !hasProgress(item.steps)) return null;
      const startedAt = turnStartedAt(item);
      const status = { running: 'running', done: 'ok', cancelled: 'interrupted', interrupted: 'interrupted', error: 'error' } as const;
      const trace: TurnTrace = { status: status[item.state], steps: item.steps,
        started_at: startedAt, finished_at: item.finishedAt,
        duration_ms: item.finishedAt === undefined ? undefined : Math.max(0, item.finishedAt - startedAt) };
      return <Reply id={item.key} at={item.at} timezone={timezone} text={item.text} trace={trace} inReplyTo={inReplyTo}
        historyId={item.state === 'done' ? item.historyId : undefined}>
        <TurnProgress trace={trace} timezone={timezone} waiting={hasPendingPrompt} replying={!!item.text}
          stopped={item.state === 'cancelled'} />
        <ErrorLine>{item.error}</ErrorLine>
      </Reply>;
    }
    case 'message':
      if (item.message.kind === 'notice') {
        return <aside className="chat-notice" role="status" id={item.key}><Markdown text={item.message.text} onLocalFile={onLocalFile} /></aside>;
      }
      return <Reply id={item.key} at={item.at} timezone={timezone} text={item.message.text} historyId={item.message.history_id}
        inReplyTo={inReplyTo} task={item.message.task} taskReplyId={item.message.task_reply_id} taskResult={item.message.kind === 'task'} />;
    case 'prompt':
      if (!prompt) return null;
      if (prompt.open) return <button type="button" className="button quiet inline-prompt waiting" id={item.key}
        onClick={() => onOpenPrompts(item.id)}><Icon name="shield" />等待确认 · 查看请求</button>;
      return <details className="inline-prompt" id={item.key} aria-label="已结束的请求">
        <summary><Icon name="check" />{prompt.abandoned ? '请求已结束' : '已处理'}</summary>
        {prompt.html && <PromptHtml html={prompt.html} />}
      </details>;
  }
});

const HistoryMessage = memo(function HistoryMessage({ item, timezone }: { item: HistoryItem; timezone: string }) {
  const props = { id: 'history:' + item.id, text: item.text, at: item.at, timezone, historyId: item.replyable === false ? undefined : item.id };
  if (item.role === 'owner') return <OwnerMessage {...props} attachments={item.attachments} replyTo={item.reply_to} />;
  const legacy: TurnTrace | undefined = item.source !== 'reply' && item.source !== 'task' && item.tools?.length
    ? { status: 'ok', steps: [{ step: 1, status: 'done',
      tools: item.tools.map((tool, index) => ({ ...tool, call_id: String(index), status: tool.is_error ? 'error' : 'done' })),
    }] } : undefined;
  const trace = item.trace ?? legacy;
  const origin = item.in_reply_to ? { id: item.in_reply_to.id, text: item.in_reply_to.text } : undefined;
  return <Reply {...props} trace={trace} inReplyTo={origin} task={item.task} taskReplyId={item.task_reply_id} taskResult={item.source === 'task'}>
    {trace && <TurnProgress trace={trace} timezone={timezone} />}
  </Reply>;
});

function dated(days: Set<string>, day: string, key: string, content: ReactNode) {
  const divider = !days.has(day);
  days.add(day);
  return <Fragment key={key}>{divider && <p className="day-divider"><span>{day}</span></p>}{content}</Fragment>;
}

export function ChatScreen({ chat, draft, presence, presenceLabel, timezone, history, historyError, restoreError, loadOlder, loadHistory,
  send, answer, answering, target, clearTarget, readingPosition, menuButton, featureMenuOpen, sleepPending,
  canStop, stopping, onStopAll, onStopTurn, onTasks, onMemory, tasksState, tasksError, refreshTasks,
  onLocalFile, fileViewerDocked = false, canReply = false, peekaboo }: {
  readingPosition?: RefObject<{ key: string; offset: number } | null>;
  draft: MessageDraft; presence?: string; presenceLabel?: string; onSearch?: () => void;
  onLocalFile?: OpenLocalFile; fileViewerDocked?: boolean;
  chat: Conversation; timezone: string; history?: HistoryPage; historyError: string; restoreError: string;
  loadOlder: (limit?: number) => Promise<boolean>; loadHistory: () => Promise<unknown>;
  canReply?: boolean;
  peekaboo?: string;
  send: (text: string, attachments?: DraftAttachment[], replyTo?: ReplyReference) => Promise<boolean>;
  answer: (id: string, value: Answer) => Promise<void>;
  answering: string[]; target: { key: string } | null; clearTarget: () => void;
  menuButton: ReactNode; featureMenuOpen: boolean; sleepPending: boolean; canStop: boolean; stopping: boolean;
  onStopAll: () => void; onStopTurn: (id: string) => void; onTasks: (task?: number) => void; onMemory: () => void;
  tasksState?: TasksState; tasksError?: string; refreshTasks?: () => Promise<unknown>;
}) {
  const scroll = useRef<HTMLElement>(null);
  const sticky = useRef(true);
  const metrics = useRef({ width: 0, height: 0, scrollTop: 0 });
  const anchor = useRef<{ first: number; height: number; top: number } | null>(null);
  const [paging, setPaging] = useState(false);
  const [showJump, setShowJump] = useState(false);
  const [dropping, setDropping] = useState(false);
  const dragDepth = useRef(0);
  const box = useRef<HTMLTextAreaElement>(null);
  const { files, sending, setSending, replyTo, setReplyTo, setError } = draft;
  const submittingDraft = useRef(false);
  const [locating, setLocating] = useState<number>();
  const pending = useMemo(() => Object.values(chat.prompts).filter((prompt) => prompt.open), [chat.prompts]);
  const waitingTurns = useMemo(() => new Set(pending.flatMap(({ source }) =>
    source && 'turn' in source ? [source.turn] : [])), [pending]);
  const runningTurns: Turn[] = [];
  const queuedOwners: Owner[] = [];
  const owners = new Map<string, Owner>();
  for (const item of chat.items) {
    if (item.type === 'turn' && item.state === 'running') runningTurns.push(item);
    if (item.type === 'owner') {
      owners.set(item.id, item);
      if (item.state === 'queued') queuedOwners.push(item);
    }
  }
  const queuedCount = Math.max(chat.activity.queued, queuedOwners.length);
  const runningTasks = runningTaskCount(tasksState, chat.activity.tasks_running);
  const organizingMemory = chat.activity.sleeping || sleepPending;
  const busy = chat.activity.busy || runningTurns.length > 0 || queuedCount > 0;
  const hasActivity = pending.length > 0 || runningTurns.length > 0 || queuedCount > 0 || runningTasks > 0 || organizingMemory;
  const narrow = !useMinWidth(900) || fileViewerDocked;
  const [railOverride, setRailOverride] = useState<boolean | null>(null);
  const railOpen = hasActivity && (railOverride ?? (!narrow || pending.length > 0));
  const docked = railOpen && !narrow;
  const overlay = railOpen && narrow;
  const previousPrompts = useRef(new Set<string>());
  const promptsRef = useRef<HTMLElement>(null);
  const activityToggle = useRef<HTMLButtonElement>(null);
  const focusPromptsOnOpen = useRef<string | null>(null);
  const focusToggleOnClose = useRef(false);

  useLayoutEffect(() => {
    if (!hasActivity || pending.some(({ prompt_id }) => !previousPrompts.current.has(prompt_id))) setRailOverride(null);
    previousPrompts.current = new Set(pending.map(({ prompt_id }) => prompt_id));
  }, [hasActivity, pending]);

  const focusPrompts = useCallback((id: string) => {
    const section = promptsRef.current;
    const card = section && section.querySelectorAll('.prompt-card').length > 1
      ? document.getElementById('approval:' + id) : section;
    card?.focus({ preventScroll: true });
    card?.scrollIntoView?.({ block: 'start' });
  }, []);
  const openPrompts = useCallback((id: string) => {
    if (promptsRef.current) focusPrompts(id);
    else {
      focusPromptsOnOpen.current = id;
      setRailOverride(true);
    }
  }, [focusPrompts]);
  const closeRail = useCallback((restoreFocus = true) => {
    focusToggleOnClose.current = restoreFocus;
    setRailOverride(false);
  }, []);

  useLayoutEffect(() => {
    if (railOpen && focusPromptsOnOpen.current) {
      focusPrompts(focusPromptsOnOpen.current);
      focusPromptsOnOpen.current = null;
    }
    if (!railOpen && focusToggleOnClose.current) {
      focusToggleOnClose.current = false;
      activityToggle.current?.focus();
    }
  }, [focusPrompts, railOpen]);

  useEffect(() => {
    if (!narrow || !railOpen || featureMenuOpen) return;
    const escape = (event: globalThis.KeyboardEvent) => {
      if (event.key !== 'Escape' || event.defaultPrevented || event.repeat || event.isComposing || event.keyCode === 229 ||
        document.querySelector('dialog[open], .file-viewer.overlay')) return;
      event.preventDefault();
      closeRail(!!document.activeElement?.closest('.activity-rail'));
    };
    window.addEventListener('keydown', escape);
    return () => window.removeEventListener('keydown', escape);
  }, [closeRail, featureMenuOpen, narrow, railOpen]);

  const syncMetrics = (node: HTMLElement) => {
    metrics.current = { width: node.clientWidth, height: node.clientHeight, scrollTop: node.scrollTop };
  };
  const pinToBottom = (node: HTMLElement) => {
    node.scrollTop = node.scrollHeight;
    syncMetrics(node);
  };

  // Keep a message and its viewport offset, since line wrapping can change between visits.
  useLayoutEffect(() => {
    const node = scroll.current;
    if (!node || !readingPosition) return;
    const saved = readingPosition.current;
    const message = saved && document.getElementById(saved.key);
    if (message && node.contains(message)) {
      node.scrollTop += message.getBoundingClientRect().top - node.getBoundingClientRect().top - saved.offset;
      sticky.current = node.scrollHeight - node.clientHeight - node.scrollTop < 64;
      setShowJump(!sticky.current);
    }
    readingPosition.current = null;
    return () => {
      if (sticky.current) return;
      const top = node.getBoundingClientRect().top;
      const visibleTop = top + (parseFloat(getComputedStyle(node).scrollPaddingTop) || 0);
      for (const child of node.children) {
        if (!child.id) continue;
        const rect = child.getBoundingClientRect();
        if (rect.bottom > visibleTop) {
          readingPosition.current = { key: child.id, offset: rect.top - top };
          break;
        }
      }
    };
  }, [readingPosition]);

  const earlier = async (limit?: number) => {
    const node = scroll.current;
    const first = history?.items[0]?.id;
    if (!node || !history?.more || first == null || anchor.current || paging) return;
    anchor.current = { first, height: node.scrollHeight, top: node.scrollTop };
    setPaging(true);
    const loaded = await loadOlder(limit);
    if (!loaded) {
      anchor.current = null;
      setLocating(undefined);
    }
    setPaging(false);
  };

  useLayoutEffect(() => {
    const node = scroll.current;
    if (!node) return;
    if (anchor.current) {
      if (history?.items[0]?.id !== anchor.current.first) {
        node.scrollTop = anchor.current.top + node.scrollHeight - anchor.current.height;
        anchor.current = null;
      }
      syncMetrics(node);
    } else if (sticky.current) {
      pinToBottom(node);
    } else {
      syncMetrics(node);
    }
  }, [history, chat.items, chat.prompts, docked]);

  useEffect(() => {
    const node = scroll.current;
    if (!node) return;
    if (typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(() => {
      // Keep outgoing bubbles flush with the composer even with always-visible macOS scrollbars.
      node.style.setProperty('--scrollbar', (node.offsetWidth - node.clientWidth) + 'px');
      if (sticky.current) {
        pinToBottom(node);
        setShowJump(false);
      } else {
        syncMetrics(node);
      }
    });
    observer.observe(node);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    if (!target || !history) return;
    const request = pending.find(({ prompt_id }) => promptKey(prompt_id) === target.key);
    if (request) {
      openPrompts(request.prompt_id);
      clearTarget();
      return;
    }
    const element = document.getElementById(target.key);
    if (element) {
      sticky.current = false;
      element.scrollIntoView({ block: 'nearest' });
      if (scroll.current) syncMetrics(scroll.current);
      element.classList.add('notification-target');
      window.setTimeout(() => element.classList.remove('notification-target'), 2000);
      clearTarget();
    }
  }, [target, chat.items, history, clearTarget, pending, openPrompts]);

  const replies = useMemo(() => ({
    peekaboo,
    selectedId: replyTo?.id,
    select: canReply && !sending ? (reference: ReplyReference) => {
      setError('');
      setReplyTo((current) => current?.id === reference.id ? undefined : reference);
      box.current?.focus({ preventScroll: true });
    } : undefined,
    locate: (id: number) => {
      if (overlay) closeRail(false);
      setLocating(id);
    },
    locateOrigin: (origin: ReplyOrigin) => {
      if (overlay) closeRail(false);
      if (origin.key) {
        const live = document.getElementById(origin.key);
        if (live && scroll.current?.contains(live)) {
          sticky.current = false;
          live.scrollIntoView({ block: 'center' });
          syncMetrics(scroll.current);
          live.classList.add('notification-target');
          window.setTimeout(() => live.classList.remove('notification-target'), 2000);
          return;
        }
      }
      if (origin.id != null) setLocating(origin.id);
    },
  }), [canReply, sending, replyTo?.id, setReplyTo, setError, overlay, closeRail, peekaboo]);

  useEffect(() => {
    if (!locating || !history || paging || !scroll.current) return;
    const original = scroll.current.querySelector<HTMLElement>(`[data-history-id="${locating}"]`);
    if (!original && history.more && history.items[0]?.id > locating) {
      void earlier(200);
      return;
    }
    setLocating(undefined);
    if (!original) {
      setError('原消息暂时不可见。');
      return;
    }
    sticky.current = false;
    original.scrollIntoView({ block: 'center' });
    syncMetrics(scroll.current);
    original.classList.add('notification-target');
    window.setTimeout(() => original.classList.remove('notification-target'), 2000);
  }, [locating, history, paging, setError]);

  const scrollToEnd = () => {
    setLocating(undefined);
    sticky.current = true;
    if (scroll.current) pinToBottom(scroll.current);
    setShowJump(false);
  };
  const jumpToTurn = (id: string) => {
    const turn = document.getElementById(id);
    if (!turn) return;
    if (overlay) closeRail(false);
    sticky.current = false;
    const reducedMotion = window.matchMedia?.('(prefers-reduced-motion: reduce)')?.matches;
    turn.scrollIntoView?.({ block: 'nearest', behavior: reducedMotion ? 'auto' : 'smooth' });
  };
  const submit = async (text: string, attachments: DraftAttachment[]) => {
    if (!replyTo && !attachments.length && text.trim() === '/stop') {
      onStopAll();
      return true;
    }
    if (sending || submittingDraft.current) return false;
    scrollToEnd();
    if (!attachments.length && !replyTo) return send(text);
    submittingDraft.current = true;
    setSending(true);
    try {
      return await send(text, attachments, replyTo);
    } finally {
      submittingDraft.current = false;
      setSending(false);
    }
  };

  const saved = useMemo(() => visibleHistory(history, chat.items), [history, chat.items]);
  const empty = !!history && !saved.length && !chat.items.length && !historyError && !restoreError;
  const welcome = empty && !overlay;
  // Streaming a reply must not rebuild every saved row or format every historic date.
  const earlierRows = useMemo(() => {
    const days = new Set<string>();
    const rows = saved.map((item) => dated(days, localTime(item.at, timezone).day,
      'history:' + item.id, <HistoryMessage item={item} timezone={timezone} />));
    return { days, rows };
  }, [saved, timezone]);
  const liveRows = useMemo(() => {
    const days = new Set(earlierRows.days);
    let activeOwnerKey: string | null = null;
    for (const item of saved) {
      if (item.role === 'owner') activeOwnerKey = 'history:' + item.id;
      else if (item.source === 'task') activeOwnerKey = null;
    }
    const turnOwners = new Map<string, Owner>();
    return chat.items.map((item) => {
      let origin: ReplyOrigin | undefined;
      if (item.type === 'owner') {
        if (item.state === 'interjected' && item.interjectedTurn) turnOwners.set(item.interjectedTurn, item);
        else turnOwners.set(item.id, item);
        activeOwnerKey = item.key;
      } else if (item.type === 'message') {
        if (item.message.kind === 'task') activeOwnerKey = null;
        else if (item.message.kind === 'reply' && item.message.turn) {
          const owner = turnOwners.get(item.message.turn);
          const preview = owner ? ownerOriginPreview(owner) : '';
          if (owner && preview.trim() && activeOwnerKey !== owner.key) {
            origin = { id: owner.historyId, key: owner.key, text: preview };
          }
        }
      } else if (item.type === 'turn') {
        const owner = turnOwners.get(item.id);
        const preview = owner ? ownerOriginPreview(owner) : '';
        if (owner && preview.trim() && activeOwnerKey !== owner.key) {
          origin = { id: owner.historyId, key: owner.key, text: preview };
        }
      }
      return dated(days, localTime(item.at, timezone).day, item.key,
        <Message item={item} timezone={timezone} inReplyTo={origin}
          prompt={item.type === 'prompt' ? chat.prompts[item.id] : undefined}
          hasPendingPrompt={item.type === 'turn' && waitingTurns.has(item.id)} onOpenPrompts={openPrompts} />);
    });
  }, [earlierRows, saved, chat.items, chat.prompts, timezone, waitingTurns, openPrompts]);

  const dragFiles = (event: DragEvent) => event.dataTransfer.types.includes('Files');
  const activityLabel = pending.length > 0 ? `等你确认 ${pending.length}`
    : runningTurns.length > 0 || queuedCount > 0 ? [
      runningTurns.length > 0 && `${runningTurns.length} 条回复中`, queuedCount > 0 && `${queuedCount} 条排队`,
    ].filter(Boolean).join(' · ')
    : runningTasks > 0 ? `${runningTasks} 项任务运行中` : '整理记忆中';

  return <LocalFileContext value={onLocalFile}><ReplyActions value={replies}><div className={'chat-surface' +
    (docked ? ' has-rail' : overlay ? ' has-overlay' : '') + (welcome ? ' welcome' : '') + (replyTo ? ' has-reply' : '')}
    onDragEnter={(event) => {
      if (!dragFiles(event)) return;
      event.preventDefault();
      dragDepth.current++;
      if (history && !sending && !submittingDraft.current) setDropping(true);
    }}
    onDragOver={(event) => {
      if (!dragFiles(event)) return;
      event.preventDefault();
      event.dataTransfer.dropEffect = history && !sending && !submittingDraft.current ? 'copy' : 'none';
    }}
    onDragLeave={() => {
      dragDepth.current = Math.max(0, dragDepth.current - 1);
      if (!dragDepth.current) setDropping(false);
    }}
    onDrop={(event) => {
      if (!dragFiles(event)) return;
      event.preventDefault();
      dragDepth.current = 0;
      setDropping(false);
      if (history && !sending && !submittingDraft.current) void files.receive(incomingFiles(event.dataTransfer, api.pathForFile, false));
    }}>
    <header className="chat-topbar">
      {menuButton}
      <div className="chat-title">
        <PresenceMark small state={presence} /><strong>Cortana</strong>
        {presenceLabel && <span className="presence-status" data-presence={presence}>{presenceLabel}</span>}
      </div>
      {hasActivity && !railOpen && <div className="chat-topbar-activity">
        <button type="button" className={'button activity-pill' + (pending.length ? ' warning' : '')}
          ref={activityToggle} aria-label="展开右侧活动栏" aria-description={activityLabel} aria-expanded={false}
          title={activityLabel} onClick={() => setRailOverride(true)}><Icon name="panelRight" /><span>{activityLabel}</span></button>
        {canStop && <StopRepliesButton compact stopping={stopping} onStop={onStopAll} />}
      </div>}
    </header>
    <section className={'chat-scroll' + (empty ? ' is-empty' : '')}
      aria-label="对话消息" ref={scroll} tabIndex={0} onScroll={(event) => {
        const node = event.currentTarget;
        const prev = metrics.current;
        const atBottom = node.scrollHeight - node.clientHeight - node.scrollTop < 64;
        const resized = node.clientHeight < prev.height || node.clientWidth !== prev.width;
        if (sticky.current && !atBottom && resized && Math.abs(node.scrollTop - prev.scrollTop) <= 1) {
          pinToBottom(node);
          setShowJump(false);
          return;
        }
        syncMetrics(node);
        sticky.current = atBottom;
        setShowJump(!atBottom);
        if (node.scrollTop <= 32 && !atBottom) void earlier();
      }}>
      {history?.more && <button className="button quiet history-load" disabled={paging} onClick={() => void earlier()}>
        {paging ? '载入中…' : '加载更早消息'}
      </button>}
      {!history && !historyError && <p className="empty-state" role="status">载入对话…</p>}
      {empty && <header className="chat-empty">
        <PresenceMark /><h2>今天想做点什么？</h2>
      </header>}
      {historyError && <div className="actions"><ErrorLine>{historyError}</ErrorLine>
        <button className="button" onClick={() => void loadHistory()}>重新载入记录</button></div>}
      <ErrorLine>{restoreError}</ErrorLine>
      {earlierRows.rows}
      {liveRows}
    </section>
    <footer className="chat-bottom">
      {locating ? <button className="button jump-latest" aria-label="取消定位原消息" onClick={() => setLocating(undefined)}>
        正在定位…<Icon name="close" />
      </button> : showJump && <button className="button jump-latest" onClick={scrollToEnd}>回到底部<Icon name="down" /></button>}
      <Composer busy={busy} disabled={!history} featureMenuOpen={featureMenuOpen} value={draft} box={box} onSend={submit} />
      {welcome && !draft.text && !files.drafts.length && <TaskStarters onChoose={(text) => {
        draft.setText(text);
        box.current?.focus();
      }} />}
    </footer>
    <ActivityRail open={railOpen} pending={pending} promptsRef={promptsRef} answer={answer} answering={answering}
      replies={{ runningTurns, queuedOwners, queuedCount, owners, waitingTurns }} runningTasks={runningTasks} organizingMemory={organizingMemory}
      canStop={canStop} stopping={stopping} onStopAll={onStopAll} onStopTurn={onStopTurn} onJump={jumpToTurn}
      onTasks={onTasks} onMemory={onMemory} onCollapse={() => closeRail()}
      timezone={timezone} tasksState={tasksState} tasksError={tasksError} refreshTasks={refreshTasks} />
    {dropping && <div className="attachment-drop" role="status"><Icon name="paperclip" />释放以添加附件</div>}
  </div></ReplyActions></LocalFileContext>;
}
