import {
  Fragment, useEffect, useId, useLayoutEffect, useRef, useState,
  type FormEvent, type KeyboardEvent, type ReactNode,
} from 'react';
import type { Answer, HistoryItem } from '../../shared/protocol.js';
import { Badge, CopyButton, ErrorLine, Icon, Markdown, PresenceMark, PromptHtml } from '../components';
import { promptKey, type ChatItem, type Conversation, type HistoryPage, type PromptCard, type ToolActivity } from '../conversation';
import { errorText, localTime } from '../format';

const commands = [
  { command: '/dream', label: '整理记忆' },
  { command: '/mcp', label: '查看 MCP 状态' },
  { command: '/mcp prompts', label: '查看服务器提示词' },
  { command: '/skill', label: '查看已安装的 skill' },
  { command: '/stop', label: '停止当前正在进行的回复' },
];

function duringComposition(event: KeyboardEvent, composing: boolean) {
  return composing || event.nativeEvent.isComposing || event.keyCode === 229;
}

function Composer({ busy, disabled, onSend }: {
  busy: boolean; disabled: boolean; onSend: (text: string) => void;
}) {
  const [draft, setDraft] = useState('');
  const [menuOpen, setMenuOpen] = useState(false);
  const [selection, setSelection] = useState(-1);
  const composing = useRef(false);
  const box = useRef<HTMLTextAreaElement>(null);
  const menu = useRef<HTMLDivElement>(null);
  const toggle = useRef<HTMLButtonElement>(null);
  const menuId = useId();
  const choices = draft.startsWith('/') ? commands.filter(({ command }) => command.startsWith(draft)) : [];
  const showMenu = menuOpen && choices.length > 0 && !disabled;
  const canSend = !disabled && !!draft.trim();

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

  const submit = (event?: FormEvent) => {
    event?.preventDefault();
    if (!canSend || composing.current) return;
    const text = draft;
    setDraft('');
    setMenuOpen(false);
    setSelection(-1);
    onSend(text);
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
    <textarea ref={box} aria-label="消息" placeholder={busy ? '想补充什么？' : '给 Cortana 发消息…'}
      aria-controls={showMenu ? menuId : undefined}
      aria-activedescendant={showMenu && selection >= 0 ? menuId + '-' + selection : undefined}
      value={draft} disabled={disabled} rows={1}
      onKeyDown={onKeyDown}
      onCompositionStart={() => { composing.current = true; }}
      onCompositionEnd={() => { composing.current = false; }}
      onChange={(event) => {
        const value = event.target.value;
        setDraft(value);
        setMenuOpen(value.startsWith('/'));
        setSelection(-1);
      }} />
    <button type="button" ref={toggle} className="button quiet icon-button command-toggle" title="应用命令" aria-label="应用命令"
      aria-expanded={showMenu} aria-controls={showMenu ? menuId : undefined}
      disabled={disabled || (!!draft.trim() && !choices.length)} onClick={() => {
        if (!draft.trim()) setDraft('/');
        setMenuOpen(!showMenu);
        setSelection(-1);
        box.current?.focus();
      }}><Icon name="slash" /></button>
    <span className="composer-help">{busy ? '随时补充，我会接着处理。' : 'Enter 发送 · Shift+Enter 换行 · / 指令'}</span>
    <button className="button primary send-button" type="submit" disabled={!canSend}>
      {busy ? '插话' : '发送'}<Icon name="send" />
    </button>
  </form>;
}

function OpenPromptCard({ prompt, answer, disabled }: {
  prompt: PromptCard; answer: (id: string, choice: Answer) => Promise<void>; disabled: boolean;
}) {
  const [text, setText] = useState('');
  const [error, setError] = useState('');
  const composing = useRef(false);
  const submit = (value: Answer) => {
    setError('');
    void answer(prompt.prompt_id, value).then(() => {
      if ('text' in value) setText('');
    }).catch((reason) => setError(errorText(reason)));
  };
  return <article className="prompt-card" aria-label="待确认请求" aria-busy={disabled}>
    {prompt.source && 'task' in prompt.source && <Badge tone="warning">任务 #{prompt.source.task}</Badge>}
    <PromptHtml html={prompt.html} />
    {prompt.buttons.map((row, index) => <div className="actions prompt-options" key={index}>
      {row.map((button) => <button key={button.data} type="button"
        className={'button ' + (button.data === 'allow' ? 'primary' : button.data === 'deny' ? 'quiet deny' : '')}
        disabled={disabled} onClick={() => submit({ button: button.data })}>{button.label}</button>)}
    </div>)}
    <form className="prompt-answer" onSubmit={(event) => {
      event.preventDefault();
      if (text.trim() && !disabled && !composing.current) submit({ text });
    }}>
      <input aria-label="文字答复" title={prompt.hint} placeholder={prompt.hint || '输入文字答复'}
        value={text} disabled={disabled} onChange={(event) => setText(event.target.value)}
        onCompositionStart={() => { composing.current = true; }}
        onCompositionEnd={() => { composing.current = false; }}
        onKeyDown={(event) => { if (event.key === 'Enter' && duringComposition(event, composing.current)) event.preventDefault(); }} />
      <button className="button" type="submit" disabled={disabled || !text.trim()}>回复</button>
    </form>
    <ErrorLine>{error}</ErrorLine>
  </article>;
}

const toolStatus = { running: '运行中', done: '完成', error: '出错', interrupted: '已中断' };

function Tools({ tools }: { tools: ToolActivity[] }) {
  if (!tools.length) return null;
  return <div className="tool-list" aria-label="工具调用">{tools.map((tool, index) => {
    const key = tool.id + ':' + index;
    const label = <><span className="tool-state" aria-hidden="true">{tool.status === 'done' && <Icon name="check" />}</span>
      <code>{tool.name}</code><small>{toolStatus[tool.status]}</small></>;
    if (tool.args === undefined && tool.output === undefined) {
      return <span className="tool tool-static" key={key} data-status={tool.status}>{label}</span>;
    }
    return <details className="tool" key={key} data-status={tool.status}>
      <summary>{label}</summary>
      {tool.args !== undefined && <pre aria-label="参数"><span>参数</span>{tool.args}</pre>}
      {tool.output !== undefined && <pre aria-label="输出"><span>输出</span>{tool.output}</pre>}
    </details>;
  })}</div>;
}

function Time({ at, timezone }: { at: number; timezone: string }) {
  return <time dateTime={new Date(at).toISOString()}>{localTime(at, timezone).time}</time>;
}

function OwnerMessage({ text, at, timezone, id, status, error }: {
  text: string; at: number; timezone: string; id: string; status?: string; error?: string;
}) {
  return <article className="message owner" id={id} aria-label="你">
    <p className="owner-text">{text}</p>
    <footer className="message-meta">
      <CopyButton text={text} label="复制此消息" iconOnly />
      {status && <span role="status">{status}</span>}
      <Time at={at} timezone={timezone} />
    </footer>
    <ErrorLine>{error}</ErrorLine>
  </article>;
}

function Reply({ id, at, timezone, text, task, taskResult = false, running, children }: {
  id: string; at: number; timezone: string; text: string; task?: number | null; taskResult?: boolean;
  running?: boolean; children?: ReactNode;
}) {
  // Task results in history carry their ID in the persisted text.
  const prefix = taskResult ? /^\[Task #(\d+)\]\s*/.exec(text) : null;
  const body = prefix ? text.slice(prefix[0].length) : text;
  const taskId = task ?? prefix?.[1];
  return <article className="message assistant" id={id} aria-label={taskResult ? '后台任务结果' : 'Cortana 回复'}>
    <header className="message-head">
      <PresenceMark small state={running ? 'busy' : 'idle'} /><span>Cortana</span>
      {running && body && <span className="stream-cursor" aria-label="正在回复" role="status">正在回复</span>}
      {taskResult && <Badge tone="accent">{taskId == null ? '后台任务' : '后台任务 · #' + taskId}</Badge>}
      {body && <CopyButton text={body} label="复制此消息" iconOnly />}
      <Time at={at} timezone={timezone} />
    </header>
    {children}
    {body && <Markdown text={body} />}
  </article>;
}

function Message({ item, timezone, prompt, hasPendingPrompt }: {
  item: ChatItem; timezone: string; prompt?: PromptCard; hasPendingPrompt: boolean;
}) {
  switch (item.type) {
    case 'owner': {
      const status = { queued: '排队中', interjected: '已插话', cancelled: '已停止', started: '', failed: '' }[item.state];
      return <OwnerMessage id={item.key} text={item.text} at={item.at} timezone={timezone} status={status} error={item.error} />;
    }
    case 'turn': {
      const running = item.state === 'running';
      const thinking = running && !item.text && !item.tools.some((tool) => tool.status === 'running') && !hasPendingPrompt;
      if ((item.state === 'done' || (running && hasPendingPrompt)) &&
          !item.text && !item.reasoning && !item.tools.length) return null;
      return <Reply id={item.key} at={item.at} timezone={timezone} text={item.text} running={running}>
        {item.reasoning ? <details className="reasoning">
          <summary>{thinking && <span className="thinking-dot" aria-hidden="true" />}
            {thinking ? '正在思考…' : '思考过程'}</summary>
          <p>{item.reasoning}</p>
        </details> : thinking && <p className="thinking" role="status"><span className="thinking-dot" aria-hidden="true" />正在思考…</p>}
        <Tools tools={item.tools} />
        {item.state === 'cancelled' && <Badge>已停止</Badge>}
        <ErrorLine>{item.error}</ErrorLine>
      </Reply>;
    }
    case 'message':
      if (item.message.kind === 'notice') {
        return <aside className="chat-notice" role="status" id={item.key}><Markdown text={item.message.text} /></aside>;
      }
      return <Reply id={item.key} at={item.at} timezone={timezone} text={item.message.text}
        task={item.message.task} taskResult={item.message.kind === 'task'} />;
    case 'prompt':
      if (!prompt) return null;
      if (prompt.open) return <p className="inline-prompt waiting" id={item.key}><Icon name="shield" />等待确认 · 见下方</p>;
      return <details className="inline-prompt" id={item.key} aria-label="已结束的请求">
        <summary><Icon name="check" />{prompt.abandoned ? '请求已结束' : '已处理'}</summary>
        {prompt.html && <PromptHtml html={prompt.html} />}
      </details>;
  }
}

function HistoryMessage({ item, timezone }: { item: HistoryItem; timezone: string }) {
  const props = { id: 'history:' + item.id, text: item.text, at: item.at, timezone };
  if (item.role === 'owner') return <OwnerMessage {...props} />;
  const tools = (item.tools ?? []).map((tool, index): ToolActivity => ({
    id: String(index), name: tool.name, status: tool.is_error ? 'error' : 'done',
  }));
  return <Reply {...props} taskResult={item.source === 'task'}><Tools tools={tools} /></Reply>;
}

export function ChatScreen({ chat, timezone, history, historyError, restoreError, loadOlder, loadHistory,
  send, stop, answer, answering, target, clearTarget }: {
  chat: Conversation; timezone: string; history?: HistoryPage; historyError: string; restoreError: string;
  loadOlder: () => Promise<boolean>; loadHistory: () => Promise<unknown>;
  send: (text: string) => Promise<boolean>; stop: () => void; answer: (id: string, value: Answer) => Promise<void>;
  answering: string[]; target: { key: string } | null; clearTarget: () => void;
}) {
  const scroll = useRef<HTMLElement>(null);
  const sticky = useRef(true);
  const metrics = useRef({ width: 0, height: 0, scrollTop: 0 });
  const anchor = useRef<{ first: number; height: number; top: number } | null>(null);
  const [paging, setPaging] = useState(false);
  const [showJump, setShowJump] = useState(false);
  const pending = Object.values(chat.prompts).filter((prompt) => prompt.open);
  const busy = chat.activity.busy || chat.activity.queued > 0;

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
  }, [history, chat.items, chat.prompts]);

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
  const submit = (text: string) => {
    if (text.trim() === '/stop') stop();
    else {
      scrollToEnd();
      void send(text);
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

  return <>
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
        hasPendingPrompt={item.type === 'turn' && pending.some(({ source }) => source && 'turn' in source && source.turn === item.id)} />))}
    </section>
    <footer className="chat-bottom">
      {showJump && <button className="button jump-latest" onClick={scrollToEnd}>回到底部<Icon name="down" /></button>}
      {!!pending.length && <aside className="prompt-tray" aria-label="待确认托盘">
        <h2><Icon name="shield" />等你确认<Badge tone="warning">{pending.length}</Badge></h2>
        {pending.map((prompt) => <OpenPromptCard key={promptKey(prompt.prompt_id)}
          prompt={prompt} answer={answer} disabled={answering.includes(prompt.prompt_id)} />)}
      </aside>}
      <Composer busy={busy} disabled={!history} onSend={submit} />
    </footer>
  </>;
}
