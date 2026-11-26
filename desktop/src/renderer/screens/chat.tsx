import {
  Fragment, useEffect, useLayoutEffect, useRef, useState,
  type FormEvent, type KeyboardEvent, type ReactNode,
} from 'react';
import type { Answer, HistoryItem, StopTarget, TopicStatus, TopicTarget } from '../../shared/protocol.js';
import { Badge, CopyButton, ErrorLine, Icon, Markdown, PresenceMark, PromptHtml, TopicTag } from '../components';
import { promptKey, type ChatItem, type Conversation, type HistoryPage, type PromptCard, type ToolActivity } from '../conversation';
import { errorText, localTime, topicLabel } from '../format';

const commands = [
  { command: '/new', label: '新建话题' },
  { command: '/stop', label: '停止当前话题或全部话题' },
  { command: '/topics', label: '刷新话题' },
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

function Composer({ busy, disabled, topics, target, targetTitle, selectTarget, onSend }: {
  busy: boolean; disabled: boolean; topics: TopicStatus[]; target: TopicTarget; targetTitle?: string;
  selectTarget: (target: TopicTarget) => void; onSend: (text: string) => void;
}) {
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
      <select className="topic-select" aria-label="目标话题" value={target} disabled={disabled} onChange={(event) => {
        const value = event.currentTarget.value;
        selectTarget(value === 'auto' || value === 'new' ? value : Number(value));
      }}>
        <option value="auto">自动</option>
        {topics.map(({ id, title }) => <option key={id} value={id}>{topicLabel(id, title)}</option>)}
        {typeof target === 'number' && !topics.some(({ id }) => id === target) &&
          <option value={target}>{topicLabel(target, targetTitle)}</option>}
        <option value="new">新话题</option>
      </select>
      <span className="composer-help">{busy ? '忙碌时也可以发消息' : <><kbd>↵</kbd> 发送 <span className="shortcut-divider">·</span> <kbd>⇧ ↵</kbd> 换行</>}</span>
      <button className="button primary send-button" type="submit" disabled={!canSend}>
        {busy ? '插话' : '发送'} <Icon name="send" />
      </button>
    </div>
  </form>;
}

function TopicBar({ topics, activeTopic, selectTopic, stop, error }: {
  topics: TopicStatus[]; activeTopic: number | null; selectTopic: (topic: number | null) => void;
  stop: (target: StopTarget) => void; error: string;
}) {
  return <div className="chat-column">
    <nav className="topic-bar" aria-label="话题">
      <button className="topic-pill" aria-pressed={activeTopic === null} onClick={() => selectTopic(null)}>全部</button>
      {topics.map(({ id, title, state }) => {
        const working = state === 'running' || state === 'queued';
        const label = topicLabel(id, title);
        return <div key={id} className={`topic-pill-group topic-color-${id % 6}`}>
          <button className="topic-pill" aria-label={label} aria-pressed={activeTopic === id} title={label}
            onClick={() => selectTopic(activeTopic === id ? null : id)}>
            {working && <span className="topic-state" data-state={state} role="img" aria-label={state === 'running' ? '运行中' : '排队中'} />}
            <span className="topic-pill-title">{label}</span>
          </button>
          {working && <button className="topic-stop" aria-label={`停止 ${label}`} title={`停止 ${label}`}
            onClick={() => stop({ topic: id })}><Icon name="stop" /></button>}
        </div>;
      })}
    </nav>
    <ErrorLine>{error}</ErrorLine>
  </div>;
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
    {(prompt.topic != null || prompt.topic_title || (prompt.source && 'task' in prompt.source)) &&
      <div className="prompt-tags tags">
        <TopicTag topic={prompt.topic} title={prompt.topic_title} />
        {prompt.source && 'task' in prompt.source && <Badge>任务 #{prompt.source.task}</Badge>}
      </div>}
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

function Bubble({ title, at, timezone, text, owner = false, tone = '', keyName, topic, topicTitle, actions, children }: {
  title: string; at: number; timezone: string; text: string; owner?: boolean; tone?: string;
  keyName: string; topic?: number | null; topicTitle?: string; actions?: ReactNode; children?: ReactNode;
}) {
  return <article className={`message ${owner ? 'owner' : 'assistant'} ${tone}`} id={keyName}>
    {!owner && (tone === 'task'
      ? <span className="message-symbol"><Icon name="tasks" /></span>
      : tone === 'notice' ? <span className="message-symbol"><Icon name="mcp" /></span> : <PresenceMark small />)}
    <div className="message-content">
      <div className="message-head">
        <span>{title}</span><TopicTag topic={topic} title={topicTitle} />
        <time dateTime={new Date(at).toISOString()}>{localTime(at, timezone).time}</time>
        {actions}
        {text && <CopyButton text={text} label="复制此消息" iconOnly />}
      </div>
      {children}
    </div>
  </article>;
}

type Retopic = (messageId: string, topic: number | 'new') => Promise<unknown>;

function OwnerBubble({ item, timezone, title, topics, retopic }: {
  item: Extract<ChatItem, { type: 'owner' }>; timezone: string; title?: string; topics: TopicStatus[]; retopic: Retopic;
}) {
  const [open, setOpen] = useState(false);
  const [moving, setMoving] = useState(false);
  const [error, setError] = useState('');
  const canMove = item.movable && item.state !== 'failed';
  const move = async (topic: number | 'new') => {
    setOpen(false);
    setMoving(true);
    setError('');
    try {
      await retopic(item.id, topic);
    } catch (reason) {
      setError(errorText(reason));
    } finally {
      setMoving(false);
    }
  };
  return <Bubble title="你" at={item.at} timezone={timezone} text={item.text} owner keyName={item.key}
    topic={item.topic} topicTitle={title} actions={canMove && <button className="button quiet retopic-toggle"
      aria-expanded={open} disabled={moving} onClick={() => setOpen(!open)}>移到话题</button>}>
    <div className="owner-text">{item.text}</div>
    {open && canMove && <div className="retopic-options actions" role="group" aria-label="移到话题">
      {topics.filter(({ id }) => id !== item.topic).map(({ id, title }) =>
        <button key={id} className="button" onClick={() => void move(id)}>{topicLabel(id, title)}</button>)}
      <button className="button" onClick={() => void move('new')}>作为新话题</button>
    </div>}
    {item.state === 'queued' && <span className="message-meta">排队中</span>}
    {item.state === 'interjected' && <span className="message-meta">已插话</span>}
    <ErrorLine>{item.error || error}</ErrorLine>
  </Bubble>;
}

function Message({ item, timezone, title, prompt, hasPendingPrompt, topics, retopic }: {
  item: ChatItem; timezone: string; title?: string; prompt?: PromptCard; hasPendingPrompt: boolean;
  topics: TopicStatus[]; retopic: Retopic;
}) {
  switch (item.type) {
    case 'owner':
      return <OwnerBubble item={item} timezone={timezone} title={title} topics={topics} retopic={retopic} />;
    case 'turn':
      if ((item.state === 'done' || (item.state === 'running' && hasPendingPrompt)) &&
          !item.text && !item.reasoning && !item.tools.length) return null;
      return <Bubble title="Cortana" at={item.at} timezone={timezone} text={item.text} keyName={item.key}
        topic={item.topic} topicTitle={title}>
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
      const sender = message.kind === 'task'
        ? (message.task == null ? '任务结果' : `任务 #${message.task} 的结果`)
        : message.kind === 'reply' ? 'Cortana · 中途回复' : '通知';
      return <Bubble title={sender} at={item.at} timezone={timezone} text={message.text} tone={message.kind} keyName={item.key}
        topic={item.topic} topicTitle={title}>
        <Markdown text={message.text} />
      </Bubble>;
    }
    case 'prompt':
      return prompt && <div className="inline-prompt" id={item.key}>
        {prompt.open ? <div className="prompt-caption"><Icon name="shield" /><span>等待确认 · 见下方</span>
          <TopicTag topic={item.topic} title={title ?? prompt.topic_title} /></div>
          : <section className="prompt-card closed" aria-label="已结束的请求">
            <div className="prompt-caption"><Icon name="check" /><span>{prompt.abandoned ? '请求已结束' : '已处理'}</span>
              <TopicTag topic={item.topic} title={title ?? prompt.topic_title} /></div>
            <PromptHtml html={prompt.html} />
          </section>}
      </div>;
  }
}

function HistoryMessage({ item, timezone, topicTitle }: { item: HistoryItem; timezone: string; topicTitle?: string }) {
  const owner = item.role === 'owner';
  const title = owner ? '你' : item.source === 'task' ? '任务结果' : item.source === 'reply' ? 'Cortana · 中途回复' : 'Cortana';
  const tools = (item.tools ?? []).map((tool, index): ToolActivity => ({
    id: String(index), name: tool.name, status: tool.is_error ? 'error' : 'done',
  }));
  return <Bubble title={title} at={item.at} timezone={timezone} text={item.text} owner={owner}
    tone={item.source} keyName={'history:' + item.id} topic={item.topic} topicTitle={topicTitle}>
    <Tools tools={tools} />
    {owner ? <div className="owner-text">{item.text}</div> : <Markdown text={item.text} />}
  </Bubble>;
}

export function ChatScreen({ chat, timezone, history, historyError, restoreError, loadOlder, loadHistory,
  topics, topicError, activeTopic, selectTopic, composerTarget, setComposerTarget,
  send, stop, retopic, refreshTopics, answer, answering, target, clearTarget }: {
  chat: Conversation; timezone: string; history?: HistoryPage; historyError: string; restoreError: string;
  loadOlder: () => Promise<boolean>; loadHistory: () => Promise<unknown>;
  topics: TopicStatus[]; topicError: string; activeTopic: number | null; selectTopic: (topic: number | null) => void;
  composerTarget: TopicTarget; setComposerTarget: (target: TopicTarget) => void;
  send: (text: string, targetOverride?: TopicTarget) => Promise<boolean>; stop: (target?: StopTarget) => void;
  retopic: Retopic; refreshTopics: () => Promise<void>; answer: (id: string, value: Answer) => Promise<void>;
  answering: string[]; target: { key: string } | null; clearTarget: () => void;
}) {
  const scroll = useRef<HTMLDivElement>(null);
  const sticky = useRef(true);
  const anchor = useRef<{ first: number | undefined; height: number; top: number } | null>(null);
  const viewRevision = useRef(0);
  const [paging, setPaging] = useState(false);
  const [showJump, setShowJump] = useState(false);
  const pending = Object.values(chat.prompts).filter((prompt) => prompt.open);
  const selected = activeTopic === null ? undefined : chat.topics.get(activeTopic);
  const barTopics = selected?.state === 'dormant' ? [...topics, selected] : topics;
  const targetTopic = composerTarget === 'auto' && topics.length === 1 ? topics[0].id : composerTarget;
  const busy = chat.activity.turns.some(({ topic }) => topic === targetTopic);
  const all = activeTopic === null;
  const items = chat.items.filter((item) => all || item.topic === activeTopic);
  const titleFor = (topic: number | null | undefined) => topic == null ? undefined : chat.topics.get(topic)?.title;

  const earlier = async () => {
    const node = scroll.current;
    if (!node || !history?.more || anchor.current || paging) return;
    const view = viewRevision.current;
    anchor.current = { first: history.items[0]?.id, height: node.scrollHeight, top: node.scrollTop };
    setPaging(true);
    const loaded = await loadOlder();
    if (view !== viewRevision.current) return;
    if (!loaded) anchor.current = null;
    setPaging(false);
  };

  useLayoutEffect(() => {
    viewRevision.current++;
    anchor.current = null;
    sticky.current = true;
    setPaging(false);
    setShowJump(false);
  }, [activeTopic]);

  useLayoutEffect(() => {
    const node = scroll.current;
    if (!node) return;
    if (anchor.current) {
      if (history?.items[0]?.id !== anchor.current.first) {
        node.scrollTop = anchor.current.top + node.scrollHeight - anchor.current.height;
        anchor.current = null;
      }
    } else if (sticky.current) node.scrollTop = node.scrollHeight;
  }, [history, chat.items, chat.prompts, activeTopic]);

  useEffect(() => {
    if (!target || !history) return;
    const element = document.getElementById(target.key);
    if (element) {
      sticky.current = false;
      element.scrollIntoView({ block: 'nearest' });
      element.classList.add('notification-target');
      window.setTimeout(() => element.classList.remove('notification-target'), 2000);
      clearTarget();
    }
  }, [target, chat.items, history, clearTarget]);

  const scrollToEnd = () => {
    sticky.current = true;
    if (scroll.current) scroll.current.scrollTop = scroll.current.scrollHeight;
    setShowJump(false);
  };

  const submit = (text: string) => {
    const command = text.trim();
    if (command === '/topics') {
      void refreshTopics();
    } else if (command === '/stop') {
      stop(all ? undefined : { topic: activeTopic });
    } else if (command === '/new') {
      setComposerTarget('new');
    } else {
      scrollToEnd();
      const newText = /^\/new\s+([\s\S]+)$/.exec(command)?.[1];
      if (newText !== undefined) void send(newText, 'new');
      else void send(text);
    }
  };

  const eventSignatures = new Set(items.flatMap((item) => item.type === 'message'
    ? [JSON.stringify([item.topic, item.at, item.message.kind, item.message.text])] : []));
  const visibleHistory = (history?.items ?? []).filter((item) =>
    !item.source || !eventSignatures.has(JSON.stringify([item.topic, item.at, item.source, item.text])));
  let previousDay = '';
  const dated = (at: number, key: string, content: ReactNode) => {
    const { day } = localTime(at, timezone);
    const divider = day !== previousDay;
    previousDay = day;
    return <Fragment key={key}>{divider && <div className="day-divider"><span>{day}</span></div>}{content}</Fragment>;
  };

  return <div className="chat-screen">
    <TopicBar topics={barTopics} activeTopic={activeTopic} selectTopic={selectTopic} stop={stop} error={topicError} />
    <div className="chat-scroll" ref={scroll} onScroll={(event) => {
      const node = event.currentTarget;
      sticky.current = node.scrollHeight - node.clientHeight - node.scrollTop < 64;
      setShowJump(!sticky.current);
      if (node.scrollTop <= 32 && !sticky.current) void earlier();
    }}>
      <div className="chat-column" aria-label="对话消息">
        {history?.more && <div className="history-load"><button className="button quiet" disabled={paging}
          onClick={() => void earlier()}>{paging ? '载入中…' : '加载更早消息'}</button></div>}
        {!history && !historyError && <p className="empty-state">载入对话…</p>}
        {history && !visibleHistory.length && !items.length && !historyError && <div className="chat-empty">
          <PresenceMark /><p>{all ? '发条消息，开始和 Cortana 对话。' : '这个话题还没有消息。'}</p>
        </div>}
        {historyError && <div className="actions"><ErrorLine>{historyError}</ErrorLine>
          <button className="button" onClick={() => void loadHistory()}>重新载入记录</button></div>}
        <ErrorLine>{restoreError}</ErrorLine>
        {visibleHistory.map((item) => dated(item.at, 'history:' + item.id,
          <HistoryMessage item={item} timezone={timezone} topicTitle={titleFor(item.topic)} />))}
        {items.map((item) => dated(item.at, item.key, <Message item={item} timezone={timezone}
          title={titleFor(item.topic)} topics={topics} retopic={retopic}
          prompt={item.type === 'prompt' ? chat.prompts[item.id] : undefined}
          hasPendingPrompt={item.type === 'turn' && pending.some(({ topic, source }) =>
            topic === item.topic && source && 'turn' in source && source.turn === item.id)} />))}
      </div>
    </div>
    <div className="chat-bottom">
      <div className="chat-column">
        {showJump && <button className="button jump-latest" onClick={scrollToEnd}>回到最新消息 <Icon name="down" /></button>}
        {!!pending.length && <aside className="prompt-tray" aria-label="待确认托盘">
          <h2><Icon name="shield" /> 等你确认 <Badge tone="accent">{pending.length}</Badge></h2>
          {pending.map((prompt) => <OpenPromptCard key={promptKey(prompt.prompt_id)}
            prompt={{ ...prompt, topic_title: titleFor(prompt.topic) ?? prompt.topic_title }}
            answer={answer} disabled={answering.includes(prompt.prompt_id)} />)}
        </aside>}
        <Composer busy={busy} disabled={!chat.history.has(null)} topics={topics}
          target={composerTarget} targetTitle={typeof composerTarget === 'number' ? titleFor(composerTarget) : undefined}
          selectTarget={setComposerTarget} onSend={submit} />
      </div>
    </div>
  </div>;
}
