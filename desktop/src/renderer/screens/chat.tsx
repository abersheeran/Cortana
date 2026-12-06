import {
  Fragment, useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState,
  type DragEvent, type FormEvent, type KeyboardEvent, type ReactNode,
} from 'react';
import { maxAttachments, type Answer, type HistoryItem, type PublicAttachment, type TurnTrace } from '../../shared/protocol.js';
import { api } from '../api';
import { incomingFiles, useDraftAttachments, type DraftAttachment } from '../attachments';
import { Badge, CopyButton, duringComposition, ErrorLine, Icon, Markdown, PresenceMark, PromptHtml } from '../components';
import { turnStartedAt, type ChatItem, type Conversation, type HistoryPage, type Owner, type PromptCard, type Turn } from '../conversation';
import { errorText, localTime } from '../format';
import { runningTaskCount, type TasksState } from '../tasks';
import { ActivityRail, StopRepliesButton } from './activity';
import { hasProgress, TaskTraceLoader, TurnProgress } from './progress';

const commands = [
  { command: '/dream', label: '整理记忆' },
  { command: '/mcp', label: '查看 MCP 状态' },
  { command: '/mcp prompts', label: '查看服务器提示词' },
  { command: '/skill', label: '查看已安装的 skill' },
  { command: '/stop', label: '停止当前正在进行的回复' },
];

const narrowChatQuery = '(max-width: 899px)';

function useNarrowChat() {
  const [narrow, setNarrow] = useState(() => typeof window !== 'undefined' &&
    (window.matchMedia?.(narrowChatQuery)?.matches ?? window.innerWidth < 900));
  useEffect(() => {
    const media = window.matchMedia?.(narrowChatQuery);
    const measure = () => setNarrow(media?.matches ?? window.innerWidth < 900);
    measure();
    if (media?.addEventListener) {
      media.addEventListener('change', measure);
      return () => media.removeEventListener('change', measure);
    }
    window.addEventListener('resize', measure);
    return () => window.removeEventListener('resize', measure);
  }, []);
  return narrow;
}

function Composer({ busy, disabled, sending, files, onSend }: {
  busy: boolean; disabled: boolean; sending: boolean; files: ReturnType<typeof useDraftAttachments>;
  onSend: (text: string, attachments: DraftAttachment[]) => Promise<boolean>;
}) {
  const [draft, setDraft] = useState('');
  const [menuOpen, setMenuOpen] = useState(false);
  const [selection, setSelection] = useState(-1);
  const [sendError, setSendError] = useState('');
  const composing = useRef(false);
  const box = useRef<HTMLTextAreaElement>(null);
  const menu = useRef<HTMLDivElement>(null);
  const toggle = useRef<HTMLButtonElement>(null);
  const menuId = useId();
  const hasFiles = files.drafts.length > 0;
  const choices = !hasFiles && draft.startsWith('/') ? commands.filter(({ command }) => command.startsWith(draft)) : [];
  const showMenu = menuOpen && choices.length > 0 && !disabled && !sending;
  const canSend = !disabled && !sending && !files.importing && (!!draft.trim() || hasFiles);
  const canEditFiles = !disabled && !sending && !files.importing;

  useLayoutEffect(() => {
    if (!box.current) return;
    box.current.style.height = 'auto';
    box.current.style.height = Math.min(144, Math.max(40, box.current.scrollHeight)) + 'px';
  }, [draft]);

  useEffect(() => {
    if (!showMenu) return;
    const outside = (event: PointerEvent) => {
      const target = event.target as Node;
      if (!menu.current?.contains(target) && !toggle.current?.contains(target) && target !== box.current) setMenuOpen(false);
    };
    document.addEventListener('pointerdown', outside);
    return () => document.removeEventListener('pointerdown', outside);
  }, [showMenu]);

  const useChoice = (index: number) => {
    setDraft(choices[index].command);
    setMenuOpen(false);
    setSelection(-1);
    box.current?.focus();
  };

  const clear = () => {
    setDraft('');
    setMenuOpen(false);
    setSelection(-1);
  };

  const submit = (event?: FormEvent) => {
    event?.preventDefault();
    if (!canSend || files.locked.current || composing.current) return;
    setSendError('');
    if (!hasFiles) {
      clear();
      void onSend(draft, []);
      return;
    }
    void onSend(draft, files.drafts).then((sent) => {
      if (sent) {
        clear();
        files.clear();
      } else {
        setSendError('附件发送失败，可以重试。');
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
    {hasFiles && <ul className="composer-attachments" aria-label="待发送的附件">
      {files.drafts.map(({ id, info, thumbnail }) => <li className="attachment-draft" key={id}>
        <AttachmentFace info={info} thumbnail={thumbnail} />
        <button className="button quiet icon-button attachment-remove" type="button" disabled={!canEditFiles}
          aria-label={`移除附件 ${info.name}`} title="移除附件" onClick={() => files.remove(id)}><Icon name="close" /></button>
      </li>)}
    </ul>}
    <textarea ref={box} aria-label="消息" placeholder={busy ? '想补充什么？' : '给 Cortana 发消息…'}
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
    <div className="composer-actions">
      <button type="button" ref={toggle} className="button quiet icon-button" title="应用命令" aria-label="应用命令"
        aria-expanded={showMenu} aria-controls={showMenu ? menuId : undefined}
        disabled={!canEditFiles || hasFiles || (!!draft.trim() && !choices.length)} onClick={() => {
          if (!draft.trim()) setDraft('/');
          setMenuOpen(!showMenu);
          setSelection(-1);
          box.current?.focus();
        }}><Icon name="slash" /></button>
      <button type="button" className="button quiet icon-button" title="添加附件" aria-label="添加附件"
        disabled={!canEditFiles || files.drafts.length >= maxAttachments}
        onClick={() => void files.pick().then(() => box.current?.focus())}><Icon name="paperclip" /></button>
    </div>
    <span className="composer-help">{busy ? '随时补充，我会接着处理。' : 'Enter 发送 · Shift+Enter 换行 · / 指令'}</span>
    <button className="button primary send-button" type="submit" disabled={!canSend}>
      {sending ? '发送中…' : busy ? '插话' : '发送'}<Icon name="send" />
    </button>
    <ErrorLine>{[...files.errors, sendError].filter(Boolean).join(' ')}</ErrorLine>
  </form>;
}

function Time({ at, timezone }: { at: number; timezone: string }) {
  return <time dateTime={new Date(at).toISOString()}>{localTime(at, timezone).time}</time>;
}

function fileSize(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  const unit = bytes < 1024 ** 2 ? 'KiB' : bytes < 1024 ** 3 ? 'MiB' : 'GiB';
  const scale = unit === 'KiB' ? 1024 : unit === 'MiB' ? 1024 ** 2 : 1024 ** 3;
  return `${(bytes / scale).toLocaleString('zh-CN', { maximumFractionDigits: 1 })} ${unit}`;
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
      aria-label={`在访达中显示 ${info.name}`}
      onClick={() => void api.revealAttachment(path).then(() => setError('')).catch((error) => setError(errorText(error)))}>
      {face}
    </button> : <span className="attachment-card" title={info.name}>{face}</span>}
    <ErrorLine>{error || info.note}</ErrorLine>
  </li>;
}

function OwnerMessage({ text, at, timezone, id, status, error, attachments }: {
  text: string; at: number; timezone: string; id: string; status?: string; error?: string; attachments?: PublicAttachment[];
}) {
  return <article className="message owner" id={id} aria-label="你">
    {text.trim() && <p className="owner-text">{text}</p>}
    {!!attachments?.length && <ul className="owner-attachments" aria-label="附件">
      {attachments.map((info, index) => <OwnerAttachment info={info} key={index} />)}
    </ul>}
    <footer className="message-meta">
      {text.trim() && <CopyButton text={text} label="复制此消息" iconOnly />}
      {status && <span role="status">{status}</span>}
      <Time at={at} timezone={timezone} />
    </footer>
    <ErrorLine>{error}</ErrorLine>
  </article>;
}

function Reply({ id, at, timezone, text, task, taskReplyId, taskResult = false, running, children }: {
  id: string; at: number; timezone: string; text: string; task?: number | null; taskReplyId?: number | null;
  taskResult?: boolean; running?: boolean; children?: ReactNode;
}) {
  // Task results in history carry their ID in the persisted text or explicit task field.
  const prefix = taskResult ? /^\[Task #(\d+)\]\s*/.exec(text) : null;
  const body = prefix ? text.slice(prefix[0].length) : text;
  const taskId = task ?? (prefix ? Number(prefix[1]) : null);
  return <article className="message assistant" id={id} aria-label={taskResult ? '后台任务结果' : 'Cortana 回复'}>
    <header className="message-head">
      <PresenceMark small state={running ? 'busy' : 'idle'} /><span>Cortana</span>
      {taskResult && <Badge tone="accent">{taskId == null ? '后台任务' : '后台任务 · #' + taskId}</Badge>}
      {body && <CopyButton text={body} label="复制此消息" iconOnly />}
      <Time at={at} timezone={timezone} />
    </header>
    {children}
    {taskResult && taskId != null && <TaskTraceLoader taskId={taskId} replyId={taskReplyId}
      onlyIfSingle={taskReplyId == null} timezone={timezone} />}
    {body && <Markdown text={body} />}
  </article>;
}

function Message({ item, timezone, prompt, hasPendingPrompt, onOpenPrompts }: {
  item: ChatItem; timezone: string; prompt?: PromptCard; hasPendingPrompt: boolean; onOpenPrompts: () => void;
}) {
  switch (item.type) {
    case 'owner': {
      const status = { queued: '排队中', interjected: '已插话', cancelled: '已停止', started: '', failed: '' }[item.state];
      return <OwnerMessage id={item.key} text={item.text} at={item.at} timezone={timezone}
        status={status} error={item.error} attachments={item.attachments} />;
    }
    case 'turn': {
      const running = item.state === 'running';
      if (item.state === 'done' && !item.text && !hasProgress(item.steps)) return null;
      const startedAt = turnStartedAt(item);
      const status = { running: 'running', done: 'ok', cancelled: 'interrupted', interrupted: 'interrupted', error: 'error' } as const;
      const trace: TurnTrace = { status: status[item.state], steps: item.steps,
        started_at: startedAt, finished_at: item.finishedAt,
        duration_ms: item.finishedAt === undefined ? undefined : Math.max(0, item.finishedAt - startedAt) };
      return <Reply id={item.key} at={item.at} timezone={timezone} text={item.text} running={running}>
        <TurnProgress trace={trace} timezone={timezone} waiting={hasPendingPrompt} replying={!!item.text}
          stopped={item.state === 'cancelled'} />
        <ErrorLine>{item.error}</ErrorLine>
      </Reply>;
    }
    case 'message':
      if (item.message.kind === 'notice') {
        return <aside className="chat-notice" role="status" id={item.key}><Markdown text={item.message.text} /></aside>;
      }
      return <Reply id={item.key} at={item.at} timezone={timezone} text={item.message.text}
        task={item.message.task} taskReplyId={item.message.task_reply_id} taskResult={item.message.kind === 'task'} />;
    case 'prompt':
      if (!prompt) return null;
      if (prompt.open) return <button type="button" className="button quiet inline-prompt waiting" id={item.key}
        onClick={onOpenPrompts}><Icon name="shield" />等待确认 · 见右侧</button>;
      return <details className="inline-prompt" id={item.key} aria-label="已结束的请求">
        <summary><Icon name="check" />{prompt.abandoned ? '请求已结束' : '已处理'}</summary>
        {prompt.html && <PromptHtml html={prompt.html} />}
      </details>;
  }
}

function HistoryMessage({ item, timezone }: { item: HistoryItem; timezone: string }) {
  const props = { id: 'history:' + item.id, text: item.text, at: item.at, timezone };
  if (item.role === 'owner') return <OwnerMessage {...props} attachments={item.attachments} />;
  const legacy: TurnTrace | undefined = item.source !== 'reply' && item.source !== 'task' && item.tools?.length
    ? { status: 'ok', steps: [{ step: 1, status: 'done',
      tools: item.tools.map((tool, index) => ({ ...tool, call_id: String(index), status: tool.is_error ? 'error' : 'done' })),
    }] } : undefined;
  const trace = item.trace ?? legacy;
  return <Reply {...props} task={item.task} taskReplyId={item.task_reply_id} taskResult={item.source === 'task'}>
    {trace && <TurnProgress trace={trace} timezone={timezone} />}
  </Reply>;
}

export function ChatScreen({ chat, timezone, history, historyError, restoreError, loadOlder, loadHistory,
  send, answer, answering, target, clearTarget, menuButton, featureMenuOpen, sleepPending,
  canStop, stopping, onStopAll, onStopTurn, onTasks, onMemory, tasksState, tasksError, refreshTasks }: {
  chat: Conversation; timezone: string; history?: HistoryPage; historyError: string; restoreError: string;
  loadOlder: () => Promise<boolean>; loadHistory: () => Promise<unknown>;
  send: (text: string, attachments?: DraftAttachment[]) => Promise<boolean>;
  answer: (id: string, value: Answer) => Promise<void>;
  answering: string[]; target: { key: string } | null; clearTarget: () => void;
  menuButton: ReactNode; featureMenuOpen: boolean; sleepPending: boolean; canStop: boolean; stopping: boolean;
  onStopAll: () => void; onStopTurn: (id: string) => void; onTasks: () => void; onMemory: () => void;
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
  const [sending, setSending] = useState(false);
  const sendingFiles = useRef(false);
  const files = useDraftAttachments();
  const pending = useMemo(() => Object.values(chat.prompts).filter((prompt) => prompt.open), [chat.prompts]);
  const waitingTurns = new Set(pending.flatMap(({ source }) => source && 'turn' in source ? [source.turn] : []));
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
  const narrow = useNarrowChat();
  const [railOverride, setRailOverride] = useState<boolean | null>(null);
  const railOpen = hasActivity && (railOverride ?? (!narrow || pending.length > 0));
  const docked = railOpen && !narrow;
  const overlay = railOpen && narrow;
  const previousPrompts = useRef(new Set<string>());
  const promptsRef = useRef<HTMLElement>(null);
  const activityToggle = useRef<HTMLButtonElement>(null);
  const focusPromptsOnOpen = useRef(false);
  const focusToggleOnClose = useRef(false);

  useLayoutEffect(() => {
    if (!hasActivity || pending.some(({ prompt_id }) => !previousPrompts.current.has(prompt_id))) setRailOverride(null);
    previousPrompts.current = new Set(pending.map(({ prompt_id }) => prompt_id));
  }, [hasActivity, pending]);

  const focusPrompts = useCallback(() => {
    promptsRef.current?.focus({ preventScroll: true });
    promptsRef.current?.scrollIntoView?.({ block: 'start' });
  }, []);
  const openPrompts = () => {
    if (promptsRef.current) focusPrompts();
    else {
      focusPromptsOnOpen.current = true;
      setRailOverride(true);
    }
  };
  const closeRail = useCallback((restoreFocus = true) => {
    focusToggleOnClose.current = restoreFocus;
    setRailOverride(false);
  }, []);

  useLayoutEffect(() => {
    if (railOpen && focusPromptsOnOpen.current) {
      focusPromptsOnOpen.current = false;
      focusPrompts();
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
        document.querySelector('dialog[open]')) return;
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

  const earlier = async () => {
    const node = scroll.current;
    const first = history?.items[0]?.id;
    if (!node || !history?.more || first == null || anchor.current || paging) return;
    anchor.current = { first, height: node.scrollHeight, top: node.scrollTop };
    setPaging(true);
    const loaded = await loadOlder();
    if (!loaded) anchor.current = null;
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
    const element = document.getElementById(target.key);
    if (element) {
      sticky.current = false;
      element.scrollIntoView({ block: 'nearest' });
      if (scroll.current) syncMetrics(scroll.current);
      element.classList.add('notification-target');
      window.setTimeout(() => element.classList.remove('notification-target'), 2000);
      clearTarget();
    }
  }, [target, chat.items, history, clearTarget]);

  const scrollToEnd = () => {
    sticky.current = true;
    if (scroll.current) pinToBottom(scroll.current);
    setShowJump(false);
  };
  const jumpToTurn = (id: string) => {
    const turn = document.getElementById(id);
    if (!turn) return;
    sticky.current = false;
    const reducedMotion = window.matchMedia?.('(prefers-reduced-motion: reduce)')?.matches;
    turn.scrollIntoView?.({ block: 'nearest', behavior: reducedMotion ? 'auto' : 'smooth' });
  };
  const submit = async (text: string, attachments: DraftAttachment[]) => {
    if (!attachments.length && text.trim() === '/stop') {
      onStopAll();
      return true;
    }
    if (sendingFiles.current) return false;
    scrollToEnd();
    if (!attachments.length) return send(text);
    sendingFiles.current = true;
    setSending(true);
    try {
      return await send(text, attachments);
    } finally {
      sendingFiles.current = false;
      setSending(false);
    }
  };

  const eventSignatures = new Set(chat.items.flatMap((item) => item.type === 'message'
    ? [JSON.stringify([item.at, item.message.kind, item.message.text])] : []));
  const visibleHistory = (history?.items ?? []).filter((item) =>
    !item.source || !eventSignatures.has(JSON.stringify([item.at, item.source, item.text])));
  const empty = !!history && !visibleHistory.length && !chat.items.length && !historyError && !restoreError;
  const days = new Set<string>();
  const dated = (at: number, key: string, content: ReactNode) => {
    const { day } = localTime(at, timezone);
    const divider = !days.has(day);
    days.add(day);
    return <Fragment key={key}>{divider && <p className="day-divider"><span>{day}</span></p>}{content}</Fragment>;
  };

  const dragFiles = (event: DragEvent) => event.dataTransfer.types.includes('Files');
  const activityLabel = pending.length > 0 ? `等你确认 ${pending.length}`
    : runningTurns.length > 0 || queuedCount > 0 ? [
      runningTurns.length > 0 && `${runningTurns.length} 条回复中`, queuedCount > 0 && `${queuedCount} 条排队`,
    ].filter(Boolean).join(' · ')
    : runningTasks > 0 ? `${runningTasks} 项任务运行中` : '整理记忆中';

  return <div className={'chat-surface' + (docked ? ' has-rail' : overlay ? ' has-overlay' : '')}
    onDragEnter={(event) => {
      if (!dragFiles(event)) return;
      event.preventDefault();
      dragDepth.current++;
      if (history && !sendingFiles.current) setDropping(true);
    }}
    onDragOver={(event) => {
      if (!dragFiles(event)) return;
      event.preventDefault();
      event.dataTransfer.dropEffect = history && !sendingFiles.current ? 'copy' : 'none';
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
      if (history && !sendingFiles.current) void files.receive(incomingFiles(event.dataTransfer, api.pathForFile, false));
    }}>
    <header className="chat-topbar">
      {menuButton}
      {hasActivity && !railOpen && <div className="chat-topbar-activity">
        <button type="button" className={'button activity-pill' + (pending.length ? ' warning' : '')}
          ref={activityToggle} aria-label="展开右侧活动栏" aria-description={activityLabel} aria-expanded={false}
          onClick={() => setRailOverride(true)}><Icon name="panelRight" />{activityLabel}</button>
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
        <PresenceMark /><h2>我在。</h2><p>想聊些什么？</p>
      </header>}
      {historyError && <div className="actions"><ErrorLine>{historyError}</ErrorLine>
        <button className="button" onClick={() => void loadHistory()}>重新载入记录</button></div>}
      <ErrorLine>{restoreError}</ErrorLine>
      {visibleHistory.map((item) => dated(item.at, 'history:' + item.id, <HistoryMessage item={item} timezone={timezone} />))}
      {chat.items.map((item) => dated(item.at, item.key, <Message item={item} timezone={timezone}
        prompt={item.type === 'prompt' ? chat.prompts[item.id] : undefined}
        hasPendingPrompt={item.type === 'turn' && waitingTurns.has(item.id)} onOpenPrompts={openPrompts} />))}
    </section>
    <footer className="chat-bottom">
      {showJump && <button className="button jump-latest" onClick={scrollToEnd}>回到底部<Icon name="down" /></button>}
      <Composer busy={busy} disabled={!history} sending={sending} files={files} onSend={submit} />
    </footer>
    <ActivityRail open={railOpen} pending={pending} promptsRef={promptsRef} answer={answer} answering={answering}
      replies={{ runningTurns, queuedOwners, queuedCount, owners, waitingTurns }} runningTasks={runningTasks} organizingMemory={organizingMemory}
      canStop={canStop} stopping={stopping} onStopAll={onStopAll} onStopTurn={onStopTurn} onJump={jumpToTurn}
      onTasks={onTasks} onMemory={onMemory} onCollapse={() => closeRail()}
      timezone={timezone} tasksState={tasksState} tasksError={tasksError} refreshTasks={refreshTasks} />
    {dropping && <div className="attachment-drop" role="status"><Icon name="paperclip" />释放以添加附件</div>}
  </div>;
}
