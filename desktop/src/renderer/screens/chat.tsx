import {
  Fragment, useEffect, useLayoutEffect, useRef, useState,
  type FormEvent, type KeyboardEvent, type ReactNode,
} from 'react';
import type { Answer, HistoryItem } from '../../shared/protocol.js';
import { Badge, CopyButton, ErrorLine, Icon, Markdown, PresenceMark, PromptHtml } from '../components';
import { promptKey, type ChatItem, type Conversation, type PromptCard, type ToolActivity } from '../conversation';
import { errorText, localTime } from '../format';

const commands = [
  { command: '/dream', label: '整理记忆' },
  { command: '/mcp', label: '查看 MCP 状态' },
  { command: '/mcp login ', label: '登录 · 填写服务器名称' },
  { command: '/mcp prompts', label: '查看服务器提示词' },
  { command: '/mcp revoke ', label: '撤销授权 · 填写授权名称' },
  { command: '/mcp revoke --all', label: '撤销所有 MCP 授权' },
  { command: '/skill', label: '查看已安装的 skill' },
  { command: '/skill install ', label: '安装 skill · 填写来源' },
  { command: '/skill enable ', label: '启用 skill · 填写名字' },
  { command: '/skill remove ', label: '删除 skill · 填写名字' },
];

function duringComposition(event: KeyboardEvent, composing: boolean) {
  return composing || event.nativeEvent.isComposing || event.keyCode === 229;
}

function Composer({ busy, disabled, onSend }: { busy: boolean; disabled: boolean; onSend: (text: string) => Promise<boolean> }) {
  const [draft, setDraft] = useState('');
  const [menuOpen, setMenuOpen] = useState(false);
  const [selection, setSelection] = useState(-1);
  const composing = useRef(false);
  const box = useRef<HTMLTextAreaElement>(null);
  const menu = useRef<HTMLDivElement>(null);
  const choices = draft.startsWith('/')
    ? commands.filter(({ command }) => command.startsWith(draft.trimEnd())) : [];
  const showMenu = menuOpen && choices.length > 0 && !disabled;
  const canSend = !disabled && !!draft.trim();

  useLayoutEffect(() => {
    if (!box.current) return;
    box.current.style.height = '0px';
    box.current.style.height = Math.min(156, Math.max(40, box.current.scrollHeight)) + 'px';
  }, [draft]);

  useEffect(() => {
    if (!showMenu) return;
    const outside = (event: PointerEvent) => {
      const target = event.target as Node;
      if (!menu.current?.contains(target) && target !== box.current) setMenuOpen(false);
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
    void onSend(text);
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
    if (showMenu && (event.key === 'Tab' || (event.key === 'Enter' && selection >= 0 && !event.shiftKey))) {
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
    {showMenu && <div className="command-menu" ref={menu} aria-label="应用命令">
      {choices.map(({ command, label }, index) => <button type="button" className={index === selection ? 'selected' : ''}
        key={command} onClick={() => useChoice(index)}>
        <code>{command.trimEnd()}</code><span>{label}</span>
      </button>)}
    </div>}
    <textarea ref={box} aria-label="消息" placeholder={busy ? '想补充什么？' : '给 Cortana 发消息…'}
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
    <div className="composer-bar">
      <button type="button" className="button quiet icon-button" title="应用命令" aria-label="应用命令"
        aria-expanded={showMenu} disabled={disabled} onClick={() => {
          if (!draft.startsWith('/')) setDraft('/');
          setMenuOpen(!showMenu);
          setSelection(-1);
          box.current?.focus();
        }}><Icon name="slash" /></button>
      <span className="composer-help">{busy ? '忙碌时也可以发消息' : <><kbd>↵</kbd> 发送 <span className="shortcut-divider">·</span> <kbd>⇧ ↵</kbd> 换行</>}</span>
      <button className="button primary send-button" type="submit" disabled={!canSend}>
        {busy ? '插话' : '发送'} <Icon name="send" />
      </button>
    </div>
  </form>;
}

function OpenPromptCard({ prompt, disabled, answer }: {
  prompt: PromptCard; disabled: boolean; answer: (id: string, value: Answer) => Promise<void>;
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
  return <section className="prompt-card" aria-label="待确认请求">
    <PromptHtml html={prompt.html} />
    <div className="prompt-options">{prompt.buttons.map((row, index) => <div className="actions" key={index}>
      {row.map((button) => <button key={button.data} className={`button ${button.label === '允许' ? 'primary' : ''}`}
        disabled={disabled} onClick={() => submit({ button: button.data })}>{button.label}</button>)}
    </div>)}</div>
    <form className="prompt-answer" onSubmit={(event) => {
      event.preventDefault();
      if (text.trim() && !disabled && !composing.current) submit({ text });
    }}>
      <input aria-label={prompt.hint || '给请求的文字答复'} placeholder={prompt.hint || '输入文字答复'}
        value={text} disabled={disabled} onChange={(event) => setText(event.target.value)}
        onCompositionStart={() => { composing.current = true; }}
        onCompositionEnd={() => { composing.current = false; }}
        onKeyDown={(event) => { if (event.key === 'Enter' && duringComposition(event, composing.current)) event.preventDefault(); }} />
      <button className="button" type="submit" disabled={disabled || !text.trim()}>回复</button>
    </form>
    <ErrorLine>{error}</ErrorLine>
  </section>;
}

const toolStatus = { running: '运行中', done: '完成', error: '出错', interrupted: '已中断' };

function Tools({ tools }: { tools: ToolActivity[] }) {
  if (!tools.length) return null;
  return <div className="tool-list">
    {tools.map((tool) => tool.args !== undefined || tool.output !== undefined
      ? <details className="tool" key={tool.id} data-status={tool.status}>
        <summary><span>{tool.name}</span><small>{toolStatus[tool.status]}</small></summary>
        <div className="tool-preview">
          {tool.args !== undefined && <><span>参数</span><pre>{tool.args}</pre></>}
          {tool.output !== undefined && <><span>输出</span><pre>{tool.output}</pre></>}
        </div>
      </details>
      : <span className="tool tool-static" key={tool.id} data-status={tool.status}>{tool.name}<small>{toolStatus[tool.status]}</small></span>)}
  </div>;
}

function Bubble({ title, at, timezone, text, owner = false, tone = '', keyName, children }: {
  title: string; at: number; timezone: string; text: string; owner?: boolean; tone?: string;
  keyName: string; children?: ReactNode;
}) {
  return <article className={`message ${owner ? 'owner' : 'assistant'} ${tone}`} id={keyName}>
    {!owner && (tone === 'task'
      ? <span className="message-symbol"><Icon name="tasks" /></span>
      : tone === 'notice' ? <span className="message-symbol"><Icon name="mcp" /></span> : <PresenceMark small />)}
    <div className="message-content">
      <div className="message-head">
        <span>{title}</span><time dateTime={new Date(at).toISOString()}>{localTime(at, timezone).time}</time>
        {text && <CopyButton text={text} label="复制此消息" iconOnly />}
      </div>
      {children}
    </div>
  </article>;
}

function Message({ item, timezone, prompt, hasPendingPrompt }: {
  item: ChatItem; timezone: string; prompt?: PromptCard; hasPendingPrompt: boolean;
}) {
  switch (item.type) {
    case 'owner':
      return <Bubble title="你" at={item.at} timezone={timezone} text={item.text} owner keyName={item.key}>
        <div className="owner-text">{item.text}</div>
        {item.state === 'queued' && <span className="message-meta">排队中</span>}
        {item.state === 'interjected' && <span className="message-meta">已插话</span>}
        <ErrorLine>{item.error}</ErrorLine>
      </Bubble>;
    case 'turn':
      if ((item.state === 'done' || (item.state === 'running' && hasPendingPrompt)) &&
          !item.text && !item.reasoning && !item.tools.length) return null;
      return <Bubble title="Cortana" at={item.at} timezone={timezone} text={item.text} keyName={item.key}>
        {item.reasoning && <details className="reasoning">
          <summary>思考过程</summary><div>{item.reasoning}</div>
        </details>}
        <Tools tools={item.tools} />
        {item.text && <Markdown text={item.text} />}
        {item.state === 'running' && !item.text && !item.tools.length && <span className="message-meta">思考中…</span>}
        {item.state === 'cancelled' && <Badge>已停止</Badge>}
        <ErrorLine>{item.error}</ErrorLine>
      </Bubble>;
    case 'message': {
      const { message } = item;
      const title = message.kind === 'task'
        ? (message.task == null ? '任务结果' : `任务 #${message.task} 的结果`)
        : message.kind === 'reply' ? 'Cortana · 中途回复' : '通知';
      return <Bubble title={title} at={item.at} timezone={timezone} text={message.text} tone={message.kind} keyName={item.key}>
        <Markdown text={message.text} />
      </Bubble>;
    }
    case 'prompt':
      return prompt && <div className="inline-prompt" id={item.key}>
        {prompt.open ? <div className="prompt-caption"><Icon name="shield" />等待确认 · 见下方</div>
          : <section className="prompt-card closed" aria-label="已结束的请求">
            <div className="prompt-caption"><Icon name="check" />{prompt.abandoned ? '请求已结束' : '已处理'}</div>
            <PromptHtml html={prompt.html} />
          </section>}
      </div>;
  }
}

function HistoryMessage({ item, timezone }: { item: HistoryItem; timezone: string }) {
  const owner = item.role === 'owner';
  const title = owner ? '你' : item.source === 'task' ? '任务结果' : item.source === 'reply' ? 'Cortana · 中途回复' : 'Cortana';
  const tools = (item.tools ?? []).map((tool, index): ToolActivity => ({
    id: String(index), name: tool.name, status: tool.is_error ? 'error' : 'done',
  }));
  return <Bubble title={title} at={item.at} timezone={timezone} text={item.text} owner={owner}
    tone={item.source} keyName={'history:' + item.id}>
    <Tools tools={tools} />
    {owner ? <div className="owner-text">{item.text}</div> : <Markdown text={item.text} />}
  </Bubble>;
}

export function ChatScreen({ chat, timezone, historyLoaded, historyError, loadOlder, loadHistory,
  send, answer, answering, target, clearTarget }: {
  chat: Conversation; timezone: string; historyLoaded: boolean; historyError: string;
  loadOlder: () => Promise<boolean>; loadHistory: () => Promise<void>;
  send: (text: string) => Promise<boolean>; answer: (id: string, value: Answer) => Promise<void>;
  answering: string[]; target: { key: string } | null; clearTarget: () => void;
}) {
  const scroll = useRef<HTMLDivElement>(null);
  const sticky = useRef(true);
  const anchor = useRef<{ first: number | undefined; height: number; top: number } | null>(null);
  const [paging, setPaging] = useState(false);
  const [showJump, setShowJump] = useState(false);
  const pending = Object.values(chat.prompts).filter((prompt) => prompt.open);
  const busy = chat.activity.busy || chat.activeTurn !== null;

  const earlier = async () => {
    const node = scroll.current;
    if (!node || !chat.more || anchor.current || paging) return;
    anchor.current = { first: chat.history[0]?.id, height: node.scrollHeight, top: node.scrollTop };
    setPaging(true);
    if (!await loadOlder()) anchor.current = null;
    setPaging(false);
  };

  useLayoutEffect(() => {
    const node = scroll.current;
    if (!node) return;
    if (anchor.current) {
      if (chat.history[0]?.id !== anchor.current.first) {
        node.scrollTop = anchor.current.top + node.scrollHeight - anchor.current.height;
        anchor.current = null;
      }
    } else if (sticky.current) node.scrollTop = node.scrollHeight;
  }, [chat.history, chat.items, chat.prompts, historyLoaded]);

  useEffect(() => {
    if (!target || !historyLoaded) return;
    const element = document.getElementById(target.key);
    if (element) {
      sticky.current = false;
      element.scrollIntoView({ block: 'nearest' });
      element.classList.add('notification-target');
      window.setTimeout(() => element.classList.remove('notification-target'), 2000);
      clearTarget();
    }
  }, [target, chat.items, historyLoaded, clearTarget]);

  const scrollToEnd = () => {
    sticky.current = true;
    if (scroll.current) scroll.current.scrollTop = scroll.current.scrollHeight;
    setShowJump(false);
  };

  const eventSignatures = new Set(chat.items.flatMap((item) => item.type === 'message'
    ? [JSON.stringify([item.at, item.message.kind, item.message.text])] : []));
  const visibleHistory = chat.history.filter((item) =>
    !item.source || !eventSignatures.has(JSON.stringify([item.at, item.source, item.text])));
  let previousDay = '';
  const dated = (at: number, key: string, content: ReactNode) => {
    const { day } = localTime(at, timezone);
    const divider = day !== previousDay;
    previousDay = day;
    return <Fragment key={key}>{divider && <div className="day-divider"><span>{day}</span></div>}{content}</Fragment>;
  };

  return <div className="chat-screen">
    <div className="chat-scroll" ref={scroll} onScroll={(event) => {
      const node = event.currentTarget;
      sticky.current = node.scrollHeight - node.clientHeight - node.scrollTop < 64;
      setShowJump(!sticky.current);
      if (node.scrollTop <= 32 && !sticky.current) void earlier();
    }}>
      <div className="chat-column" aria-label="对话消息">
        {chat.more && <div className="history-load"><button className="button quiet" disabled={paging}
          onClick={() => void earlier()}>{paging ? '载入中…' : '加载更早消息'}</button></div>}
        {!historyLoaded && <p className="empty-state">载入对话…</p>}
        {historyLoaded && !chat.history.length && !chat.items.length && !historyError && <div className="chat-empty">
          <PresenceMark /><p>发条消息，开始和 Cortana 对话。</p>
        </div>}
        {historyError && <div className="actions"><ErrorLine>{historyError}</ErrorLine>
          <button className="button" onClick={() => void loadHistory()}>重新载入记录</button></div>}
        {visibleHistory.map((item) => dated(item.at, 'history:' + item.id, <HistoryMessage item={item} timezone={timezone} />))}
        {chat.items.map((item) => dated(item.at, item.key, <Message item={item} timezone={timezone}
          prompt={item.type === 'prompt' ? chat.prompts[item.id] : undefined}
          hasPendingPrompt={pending.length > 0} />))}
      </div>
    </div>
    <div className="chat-bottom">
      <div className="chat-column">
        {showJump && <button className="button jump-latest" onClick={scrollToEnd}>回到最新消息 <Icon name="down" /></button>}
        {!!pending.length && <aside className="prompt-tray" aria-label="待确认托盘">
          <h2><Icon name="shield" /> 等你确认 <Badge tone="accent">{pending.length}</Badge></h2>
          {pending.map((prompt) => <OpenPromptCard key={promptKey(prompt.prompt_id)} prompt={prompt}
            answer={answer} disabled={answering.includes(prompt.prompt_id)} />)}
        </aside>}
        <Composer busy={busy} disabled={!historyLoaded} onSend={(text) => {
          scrollToEnd();
          return send(text);
        }} />
      </div>
    </div>
  </div>;
}
