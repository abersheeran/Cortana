import { useCallback, useEffect, useMemo, useRef, useState, type FormEvent, type MouseEvent, type RefObject } from 'react';
import { toolFiles } from '../../shared/local-files.js';
import type { RecordToolCall, StepToolTrace, TranscriptEntry, TranscriptHit, TranscriptHitSection } from '../../shared/protocol.js';
import { api } from '../api';
import { Badge, CopyButton, Empty, ErrorLine, HeaderActions, Icon, LocalFileContext, Markdown, useMinWidth, useResource, type OpenLocalFile } from '../components';
import { dateTime, errorText, fileSize, formatDuration, formatJsonDisplay, highlightPattern, localTime, tapeLabel } from '../format';
import { shortcut } from '../platform';
import { recallInfo, summarizeRecall } from './recall';

const pageSize = 50;
const loadTapes = () => api.request('tapes');
type Position = {
  tape: string;
  from?: number;
  before?: number;
  around?: number;
  focus?: number;
  focusCallId?: string;
  focusSection?: TranscriptHitSection;
  jumpSeq?: number;
};

function Highlight({ text, query }: { text: string; query: string }) {
  const pattern = highlightPattern(query);
  return pattern ? text.split(pattern).map((part, index) =>
    index % 2 ? <mark key={index}>{part}</mark> : part) : text;
}

function toStepTool(call: RecordToolCall): StepToolTrace {
  return {
    call_id: call.call_id,
    name: call.name,
    summary: call.summary,
    arguments: call.arguments,
    output: call.output,
    status: call.status === 'pending' ? 'running' : call.status,
    is_error: call.is_error,
    duration_ms: call.duration_ms,
    finished_at: call.finished_at,
  };
}

function matchesFocus(entry: TranscriptEntry, focus: number | undefined) {
  return focus != null && (entry.id === focus || !!entry.result_ids?.includes(focus));
}

function callMatchedSnippet(call: RecordToolCall, query: string): string | null {
  const pattern = highlightPattern(query);
  if (!pattern) return null;
  for (const field of [call.summary, call.output, call.arguments]) {
    if (!field || !pattern.test(field)) continue;
    const line = field.split(/\r?\n/).find((row) => highlightPattern(query)?.test(row)) ?? field;
    const trimmed = line.trim();
    return trimmed.length > 140 ? trimmed.slice(0, 140) + '…' : trimmed;
  }
  return null;
}

function entryTitle(entry: TranscriptEntry) {
  if (entry.kind === 'event') return `事件 · ${entry.name || '系统'}`;
  if (entry.role === 'user') return '你';
  if (entry.role === 'tool') return `工具结果 · ${entry.name || 'tool'}`;
  if (entry.source === 'task') return entry.task != null ? `后台任务 · #${entry.task}` : '后台任务';
  return 'Cortana';
}

function hitBadgeInfo(hit: TranscriptHit): { label: string; tool: string | null } {
  if (hit.section === 'tool_call') return { label: '工具参数', tool: hit.name };
  if (hit.section === 'tool_result' || hit.role === 'tool') {
    return { label: hit.is_error ? '工具报错' : '工具结果', tool: hit.name };
  }
  if (hit.section === 'user' || hit.role === 'user') return { label: '你的消息', tool: null };
  if (hit.section === 'reply') return { label: 'Cortana 回复', tool: null };
  if (hit.section === 'anchor') return { label: '上下文整理', tool: null };
  if (hit.section === 'event' || hit.role == null) return { label: '事件', tool: hit.name };
  if (hit.role === 'assistant') {
    return hit.name ? { label: '工具步骤', tool: hit.name } : { label: 'Cortana 回复', tool: null };
  }
  return { label: '记录', tool: hit.name };
}

function scrollPreToMark(pre: HTMLElement, mark: HTMLElement) {
  if (pre.scrollHeight <= pre.clientHeight) return;
  const preRect = pre.getBoundingClientRect();
  const markRect = mark.getBoundingClientRect();
  if (preRect.height <= 0) return;
  const offsetTop = markRect.top - preRect.top + pre.scrollTop;
  pre.scrollTop = Math.max(0, offsetTop - Math.max(16, (pre.clientHeight - markRect.height) / 2));
}

function scrollPaneToTarget(
  pane: HTMLElement,
  target: HTMLElement,
  topLimit: number,
  bottomLimit: number,
) {
  if (pane.scrollHeight <= pane.clientHeight) return;
  const rect = target.getBoundingClientRect();
  if (rect.height <= 0 && rect.width <= 0) return;
  const pad = 12;
  const visibleTop = topLimit + pad;
  const visibleBottom = bottomLimit - pad;
  if (visibleBottom <= visibleTop) return;
  if (rect.top >= visibleTop && rect.bottom <= visibleBottom) return;
  const visibleHeight = visibleBottom - visibleTop;
  if (rect.height <= visibleHeight) {
    const desiredTop = visibleTop + Math.min(24, (visibleHeight - rect.height) / 2);
    pane.scrollTop = Math.max(0, pane.scrollTop + (rect.top - desiredTop));
  } else {
    pane.scrollTop = Math.max(0, pane.scrollTop + (rect.top - visibleTop));
  }
}

function focusDeepHighlight(
  pane: HTMLElement,
  scope: HTMLElement,
  focusedCallId: string | undefined,
  focusSection: TranscriptHitSection | undefined,
  topLimit: number,
  bottomLimit: number,
) {
  const callEl = focusedCallId
    ? Array.from(scope.querySelectorAll<HTMLElement>('.inspector-call'))
      .find((node) => node.dataset.callId === focusedCallId) ?? null
    : null;
  const searchRoot = callEl ?? scope;
  const preferredPre = focusSection === 'tool_result'
    ? searchRoot.querySelector<HTMLElement>('pre[aria-label="结果"]')
    : focusSection === 'tool_call'
      ? searchRoot.querySelector<HTMLElement>('pre[aria-label="参数"]')
      : null;
  const markEl = preferredPre?.querySelector<HTMLElement>('mark')
    ?? callEl?.querySelector<HTMLElement>('mark')
    ?? scope.querySelector<HTMLElement>('mark');
  if (markEl) {
    const pre = markEl.closest<HTMLElement>('pre.step-io, pre.record-raw-preview');
    if (pre) scrollPreToMark(pre, markEl);
  }
  if (callEl && markEl) {
    const visibleTop = topLimit + 8;
    const visibleBottom = bottomLimit - 12;
    if (visibleBottom > visibleTop && pane.scrollHeight > pane.clientHeight) {
      const callRect = callEl.getBoundingClientRect();
      const markRect = markEl.getBoundingClientRect();
      if (callRect.top >= visibleTop && markRect.top >= visibleTop && markRect.bottom <= visibleBottom) return;
      let shift = callRect.top - visibleTop;
      const targetBottom = Math.min(callRect.bottom, markRect.bottom + 18);
      if (targetBottom - shift > visibleBottom) shift += (targetBottom - shift) - visibleBottom;
      if (markRect.top - shift < visibleTop) shift = markRect.top - visibleTop;
      pane.scrollTop = Math.max(0, pane.scrollTop + shift);
      return;
    }
  }
  const target = markEl ?? callEl;
  if (target) scrollPaneToTarget(pane, target, topLimit, bottomLimit);
}

function CallInspector({ call, focused = false, query, onLocalFile }: {
  call: RecordToolCall; focused?: boolean; query: string; onLocalFile?: OpenLocalFile;
}) {
  const stepTool = useMemo(() => toStepTool(call), [call]);
  const recall = useMemo(() => recallInfo(stepTool), [stepTool]);
  const file = useMemo(() => {
    const resolved = toolFiles(call);
    return resolved.summary ?? resolved.argument;
  }, [call]);
  const formattedArgs = useMemo(() => call.arguments ? formatJsonDisplay(call.arguments) : '', [call.arguments]);
  const formattedOutput = useMemo(() => call.output ? formatJsonDisplay(call.output) : '', [call.output]);
  const statusLabel = call.status === 'error' || call.is_error ? '出错' : call.status === 'pending' ? '未完成' : '完成';

  return <section className="inspector-call" data-call-id={call.call_id}
    data-focused-call={focused ? 'true' : undefined} data-status={call.status}>
    <header className="step-io-head inspector-call-head">
      <code className="record-tool-name"><Highlight text={call.name} query={query} /></code>
      { recall && <Badge tone={recall.state === 'error' ? 'danger' : recall.state === 'found' ? 'accent' : ''}>{recall.label}</Badge> }
      <Badge tone={call.is_error ? 'danger' : call.status === 'pending' ? 'warning' : ''}>{statusLabel}</Badge>
      {call.duration_ms != null && <span className="meta inspector-call-duration">{formatDuration(call.duration_ms)}</span>}
      {file && onLocalFile && <button type="button" className="button quiet record-file-btn"
        title={'在 Cortana 中打开：' + file.path} onClick={() => onLocalFile(file.path, file.fragment)}>
        <Icon name="file" /><span>{call.summary || file.path}</span>
      </button>}
    </header>
    {!file && call.summary && <p className="inspector-call-summary"><Highlight text={call.summary} query={query} /></p>}
    {formattedArgs && <>
      <header className="step-io-head">
        <span className="step-io-label">参数</span>
        <CopyButton text={call.arguments!} label="复制参数" iconOnly />
      </header>
      <pre className="step-io" aria-label="参数"><Highlight text={formattedArgs} query={query} /></pre>
    </>}
    {formattedOutput && <>
      <header className="step-io-head">
        <span className="step-io-label">结果</span>
        <CopyButton text={call.output!} label="复制结果" iconOnly />
      </header>
      <pre className="step-io" aria-label="结果"><Highlight text={formattedOutput} query={query} /></pre>
    </>}
  </section>;
}

function InspectorContent({ entry, focusedCallId, query, inline = false, onLocalFile }: {
  entry: TranscriptEntry; focusedCallId?: string; query: string; inline?: boolean; onLocalFile?: OpenLocalFile;
}) {
  const formattedRaw = useMemo(
    () => (entry.kind === 'event' || entry.role === 'tool') && entry.text ? formatJsonDisplay(entry.text) : '',
    [entry.kind, entry.role, entry.text],
  );
  const showBody = entry.text.trim() && (!inline || entry.kind === 'event' || entry.role === 'tool');
  return <>
    {entry.calls?.map((call) => <CallInspector key={call.call_id} call={call}
      focused={focusedCallId === call.call_id} query={query} onLocalFile={onLocalFile} />)}
    {!!entry.attachments?.length && !inline && <ul className="record-attachments" aria-label="记录附件">
      {entry.attachments.map((item, index) => <li key={index}>
        <code>{item.name}</code>
        {item.size != null && <span className="meta">{fileSize(item.size)}</span>}
      </li>)}
    </ul>}
    {showBody && <section className="inspector-call inspector-text">
      <header className="step-io-head">
        <span className="step-io-label">{entry.kind === 'event' ? '事件负载' : entry.role === 'tool' ? '工具输出' : '消息正文'}</span>
        <CopyButton text={entry.text} label="复制内容" iconOnly />
      </header>
      {entry.kind === 'event' || entry.role === 'tool'
        ? <pre className="step-io"><Highlight text={formattedRaw} query={query} /></pre>
        : <Markdown text={entry.text} highlight={query} onLocalFile={onLocalFile} />}
    </section>}
  </>;
}

function compactStamp(ms: number, timezone: string) {
  const { day, time } = localTime(ms, timezone);
  const shortDay = day.split('年').at(-1)?.replace('月', '/').replace('日', '') ?? day;
  return `${shortDay} ${time}`;
}

function Entry({ entry, timezone, focus, focusedCallId, selected, wideInspector, inlineDetail, query, onSelect, onLocalFile }: {
  entry: TranscriptEntry; timezone: string; focus: boolean; focusedCallId?: string; selected: boolean;
  wideInspector: boolean; inlineDetail: boolean; query: string;
  onSelect: (entry: TranscriptEntry) => void; onLocalFile?: OpenLocalFile;
}) {
  if (entry.kind === 'anchor') {
    return <div className={'record-divider' + (focus ? ' highlight-entry' : '')} data-entry={entry.id}>
      <span>{entry.name === 'compact' ? '上下文整理' : '上下文分隔'}</span>
      {entry.name === 'compact' && entry.text.trim() && <small className="record-compact-note">
        <Highlight text={entry.text} query={query} />
      </small>}
    </div>;
  }

  const calls = entry.calls ?? [];
  const stepTools = useMemo(() => calls.map(toStepTool), [calls]);
  const recall = useMemo(() => stepTools.length ? summarizeRecall(stepTools) : undefined, [stepTools]);
  const stepDuration = useMemo(() => {
    if (entry.duration_ms != null) return entry.duration_ms;
    if (calls.length === 1) return calls[0].duration_ms;
    let max: number | undefined;
    for (const call of calls) {
      if (call.duration_ms != null) max = max == null ? call.duration_ms : Math.max(max, call.duration_ms);
    }
    return max;
  }, [entry.duration_ms, calls]);
  const hasStructuredDetail = calls.length > 0 || entry.role === 'tool' || entry.kind === 'event';
  const roleKind = entry.kind === 'event' ? 'event' : entry.role ?? 'system';
  const formattedRaw = useMemo(
    () => (entry.kind === 'event' || entry.role === 'tool') && entry.text ? formatJsonDisplay(entry.text) : '',
    [entry.kind, entry.role, entry.text],
  );

  const handleCardClick = (event: MouseEvent<HTMLElement>) => {
    const target = event.target;
    if (target instanceof Element && target.closest('a, button, input, summary, pre')) return;
    const selection = window.getSelection?.();
    if (selection && !selection.isCollapsed) return;
    onSelect(entry);
  };

  return <article data-entry={entry.id} data-role={roleKind} data-selected={selected || undefined}
    className={'record-entry' + (focus ? ' highlight-entry' : '') + (selected ? ' selected-entry' : '')}
    onClick={handleCardClick}>
    <header className="row-heading record-entry-head">
      <strong className="record-role">{entryTitle(entry)}</strong>
      {entry.interjected && <Badge>插话</Badge>}
      {entry.source === 'approval' && <Badge tone="warning">审批答复</Badge>}
      {entry.source === 'resume' && <Badge>续跑</Badge>}
      {recall && <Badge tone={recall.state === 'error' ? 'danger' : recall.state === 'found' ? 'accent' : ''}>{recall.label}</Badge>}
      {calls.length > 0 && <Badge>{calls.length} 次工具调用</Badge>}
      {entry.is_error && <Badge tone="danger">出错</Badge>}
      {stepDuration != null && <span className="meta" title={calls.length > 1 ? '本批工具总耗时' : undefined}>
        {calls.length > 1 ? `共 ${formatDuration(stepDuration)}` : formatDuration(stepDuration)}
      </span>}
      <span className="record-entry-tail">
        <time className="meta record-time" title={dateTime(entry.at, timezone)} dateTime={new Date(entry.at).toISOString()}>
          {compactStamp(entry.at, timezone)}
        </time>
        {hasStructuredDetail && (!wideInspector || !selected) && <button type="button" className="button quiet record-inspect-btn"
          aria-pressed={selected} onClick={() => onSelect(entry)}>
          {inlineDetail ? '收起详情' : '详情'}
        </button>}
      </span>
    </header>
    {entry.reply_to && <p className="record-reply-ref">
      <strong>回复 {entry.reply_to.role === 'owner' ? '你' : 'Cortana'}：</strong>
      <span>{entry.reply_to.text}</span>
    </p>}
    {calls.length > 0 && <ul className="record-call-list" aria-label="步骤工具调用">
      {calls.map((call) => {
        const snippet = query ? callMatchedSnippet(call, query) : null;
        const callRecall = recallInfo(toStepTool(call));
        const label = snippet ?? call.summary ?? callRecall?.label;
        return <li className="record-call-row" key={call.call_id} data-call-id={call.call_id}
          data-focused-call={focusedCallId === call.call_id ? 'true' : undefined} data-status={call.status}>
          <span className="record-call-dot" aria-hidden="true" />
          <code className="record-tool-name"><Highlight text={call.name} query={query} /></code>
          {label && <span className="record-call-summary"><Highlight text={label} query={query} /></span>}
        </li>;
      })}
    </ul>}
    {!!entry.attachments?.length && <ul className="record-attachments" aria-label="附件">
      {entry.attachments.map((file, index) => <li key={index}>
        <code>[附件] {file.name}</code>
        {file.size != null && <span className="meta">{fileSize(file.size)}</span>}
      </li>)}
    </ul>}
    {entry.text.trim() && (entry.kind === 'event' || entry.role === 'tool'
      ? <pre className="record-raw-preview"><Highlight text={formattedRaw || entry.text} query={query} /></pre>
      : <Markdown text={entry.text} highlight={query} onLocalFile={onLocalFile} />)}
    {hasStructuredDetail && inlineDetail && <div className="record-inline-detail">
      <InspectorContent entry={entry} focusedCallId={focusedCallId} query={query} inline onLocalFile={onLocalFile} />
    </div>}
  </article>;
}

export function RecordsScreen({ timezone, actions, onLocalFile, searchRef }: {
  searchRef?: RefObject<HTMLInputElement | null>;
  timezone: string; actions: HTMLElement | null; onLocalFile?: OpenLocalFile;
}) {
  const tapes = useResource(loadTapes);
  const compact = !useMinWidth(680);
  const wideInspector = useMinWidth(980);
  const [position, setPosition] = useState<Position | null>(null);
  const [showEvents, setShowEvents] = useState(false);
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [inspectorClosed, setInspectorClosed] = useState(false);
  const [query, setQuery] = useState('');
  const [scoped, setScoped] = useState(false);
  const [search, setSearch] = useState<{ query: string; hits: TranscriptHit[] } | null>(null);
  const [searching, setSearching] = useState(false);
  const [searchError, setSearchError] = useState('');
  const searchRequest = useRef(0);
  const jumpCounter = useRef(0);
  const reader = useRef<HTMLElement>(null);
  const inspector = useRef<HTMLElement>(null);

  const loadPage = useCallback(async () => {
    const target = position!;
    const data = await api.request('transcript_read', {
      tape: target.tape, from: target.from, before: target.before, around: target.around, limit: pageSize,
    });
    return { position: target, data };
  }, [position]);
  const page = useResource(loadPage, undefined, !!position);
  const currentPage = page.data && page.data.position === position ? page.data.data : null;

  useEffect(() => {
    if (!position && tapes.data?.tapes.length) setPosition({ tape: tapes.data.tapes[0].name });
  }, [position, tapes.data]);

  const entries = currentPage?.entries ?? [];
  const entryIds = useMemo(() => new Set(entries.map((entry) => entry.id)), [entries]);
  const visible = useMemo(() => entries.filter((entry) =>
    (entry.kind !== 'event' || showEvents) &&
    !(entry.role === 'tool' && entry.paired_with != null && entryIds.has(entry.paired_with)),
  ), [entries, entryIds, showEvents]);

  const activeQuery = search?.query ?? '';
  const focusedEntry = useMemo(
    () => position?.focus != null ? visible.find((entry) => matchesFocus(entry, position.focus)) ?? null : null,
    [visible, position?.focus],
  );
  const focusedCallId = useMemo(() => {
    if (!focusedEntry) return undefined;
    if (position?.focusCallId) return position.focusCallId;
    if (position?.focus != null) {
      const byResult = focusedEntry.calls?.find((call) => call.result_id === position.focus);
      if (byResult) return byResult.call_id;
    }
    if (activeQuery && focusedEntry.calls?.length && position?.focusSection !== 'reply') {
      const pattern = highlightPattern(activeQuery);
      if (pattern) {
        const byQuery = focusedEntry.calls.find((call) =>
          [call.name, call.summary, call.arguments, call.output].some((field) => field && pattern.test(field)),
        );
        if (byQuery) return byQuery.call_id;
      }
    }
    return undefined;
  }, [focusedEntry, position?.focusCallId, position?.focus, position?.focusSection, activeQuery]);

  const selectedEntry = useMemo(() => {
    if (!visible.length) return null;
    if (selectedId != null) {
      const explicit = visible.find((entry) => entry.kind !== 'anchor' && matchesFocus(entry, selectedId));
      if (explicit) return explicit;
    }
    if (!wideInspector || inspectorClosed) return null;
    if (position?.focus != null) {
      const focused = visible.find((entry) => entry.kind !== 'anchor' && matchesFocus(entry, position.focus));
      if (focused) return focused;
    }
    return visible.findLast((entry) => !!entry.calls?.length || entry.role === 'tool' || entry.kind === 'event') ?? null;
  }, [visible, selectedId, wideInspector, inspectorClosed, position?.focus]);

  const showSideInspector = wideInspector && !!selectedEntry;

  useEffect(() => {
    if (!currentPage || !reader.current) return;
    const readerEl = reader.current;
    const focus = position?.focus;
    if (focus == null) {
      readerEl.scrollTop = 0;
      return;
    }
    const highlighted = readerEl.querySelector<HTMLElement>('.highlight-entry') ??
      readerEl.querySelector<HTMLElement>('[data-entry="' + focus + '"]');
    if (!highlighted) return;
    highlighted.scrollIntoView?.({ block: 'nearest' });

    const readerRect = readerEl.getBoundingClientRect();
    if (readerRect.height <= 0) return;
    const titleBottom = readerEl.querySelector('.reader-title')?.getBoundingClientRect().bottom ?? readerRect.top;
    const pagerTop = readerEl.querySelector('.pager')?.getBoundingClientRect().top ?? readerRect.bottom;
    const entryRect = highlighted.getBoundingClientRect();
    const fitsCompletely = entryRect.top >= titleBottom - 1 && entryRect.bottom <= pagerTop + 1;
    if (!fitsCompletely || !wideInspector) {
      focusDeepHighlight(readerEl, highlighted, focusedCallId, position?.focusSection, titleBottom, pagerTop);
    }
  }, [currentPage, position, showEvents, wideInspector, focusedCallId]);

  useEffect(() => {
    if (!showSideInspector || !inspector.current || !selectedEntry) return;
    const inspectorEl = inspector.current;
    if (!matchesFocus(selectedEntry, position?.focus)) {
      inspectorEl.scrollTop = 0;
      return;
    }
    const insRect = inspectorEl.getBoundingClientRect();
    if (insRect.height <= 0) return;
    const headerBottom = inspectorEl.querySelector('.inspector-header')?.getBoundingClientRect().bottom ?? insRect.top;
    focusDeepHighlight(inspectorEl, inspectorEl, focusedCallId, position?.focusSection, headerBottom, insRect.bottom);
  }, [showSideInspector, selectedEntry?.id, currentPage, position, focusedCallId, activeQuery]);

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    const value = query.trim();
    if (!value || searching) return;
    const request = ++searchRequest.current;
    setSearching(true);
    setSearchError('');
    try {
      const { hits } = await api.request('transcript_search', {
        query: value, tape: scoped ? position?.tape : undefined, limit: pageSize,
      });
      if (searchRequest.current === request) setSearch({ query: value, hits });
    } catch (error) {
      if (searchRequest.current === request) setSearchError(errorText(error));
    } finally {
      if (searchRequest.current === request) setSearching(false);
    }
  };

  const chooseEntry = (entry: TranscriptEntry) => {
    if (selectedEntry?.id === entry.id && (!wideInspector || selectedId === entry.id)) {
      setSelectedId(null);
      if (wideInspector) setInspectorClosed(true);
    } else {
      setSelectedId(entry.id);
      setInspectorClosed(false);
    }
  };

  const changePosition = (next: Position) => {
    setPosition(next);
    setSelectedId(next.focus ?? null);
    if (next.focus != null) setInspectorClosed(false);
  };

  const clear = () => {
    searchRequest.current++;
    setSearch(null);
    setQuery('');
    setSearching(false);
    setSearchError('');
  };

  return <LocalFileContext value={onLocalFile}><section className="pane-scroll reader-pane" aria-label="记录浏览">
    <HeaderActions target={actions}>
      <button className="button" disabled={tapes.loading || page.loading} onClick={() => {
        void tapes.refresh();
        if (position) void page.refresh();
      }}><Icon name="refresh" />刷新</button>
    </HeaderActions>
    <form className="record-search" onSubmit={(event) => void submit(event)}>
      <label className="search-input" title={'搜索记录 · ' + shortcut('F')}>
        <Icon name="search" />
        <input ref={searchRef} autoFocus aria-label="搜索记录" placeholder="搜索对话、工具调用与任务记录"
          value={query} onChange={(event) => setQuery(event.target.value)} />
      </label>
      <label className="check-label"><input type="checkbox" checked={scoped} disabled={!position}
        onChange={(event) => setScoped(event.target.checked)} />仅当前来源</label>
      <button className="button primary" disabled={!query.trim() || searching} type="submit">{searching ? '搜索中…' : '搜索'}</button>
    </form>
    <ErrorLine>{searchError}</ErrorLine>
    {search && <section className="surface search-results" aria-label="搜索结果">
      <header className="row-heading"><h2 className="grow">搜索结果 <span className="meta">{search.hits.length}</span></h2>
        <button className="button quiet" onClick={clear}>清除</button></header>
      {!search.hits.length && <Empty>没有匹配的记录。</Empty>}
      {search.hits.map((hit) => {
        const badge = hitBadgeInfo(hit);
        const key = `${hit.tape}:${hit.id}:${hit.section ?? ''}:${hit.call_id ?? ''}`;
        const current = position?.focus === hit.id
          && (position.focusCallId ?? null) === (hit.call_id ?? null)
          && (position.focusSection ?? null) === (hit.section ?? null);
        return <button type="button" className="hit" key={key} aria-current={current ? 'true' : undefined} onClick={() => {
          if (hit.role == null && hit.section === 'event') setShowEvents(true);
          else if (hit.role == null && !hit.section) setShowEvents(true);
          changePosition({
            tape: hit.tape,
            around: hit.id,
            focus: hit.id,
            focusCallId: hit.call_id,
            focusSection: hit.section,
            jumpSeq: ++jumpCounter.current,
          });
        }}>
          <span className="hit-head">
            <strong className="hit-source">{tapeLabel(hit.tape)}</strong>
            <Badge tone={hit.is_error ? 'danger' : ''}>{badge.label}</Badge>
            {badge.tool && <code className="record-tool-name"><Highlight text={badge.tool} query={search.query} /></code>}
            <time className="meta hit-time" dateTime={new Date(hit.at).toISOString()}>{dateTime(hit.at, timezone)}</time>
          </span>
          <span className="hit-snippet"><Highlight text={hit.text} query={search.query} /></span>
        </button>;
      })}
    </section>}
    <section className={'split surface record-split' + (showSideInspector ? ' has-inspector' : '')} aria-label="各来源记录">
      <aside className="split-nav" aria-label="记录来源">
        {!compact && <h2>来源</h2>}
        <ErrorLine>{tapes.error}</ErrorLine>
        {tapes.loading && !tapes.data && <Empty>载入来源…</Empty>}
        {tapes.data && !tapes.data.tapes.length && <Empty>暂无历史记录。</Empty>}
        {compact && !!tapes.data?.tapes.length ? <select aria-label="选择记录来源" value={position?.tape ?? ''}
          onChange={(event) => changePosition({ tape: event.target.value })}>
          {tapes.data.tapes.map((tape) => <option key={tape.name} value={tape.name}>
            {tapeLabel(tape.name)} · {tape.entries} 条
          </option>)}
        </select> : tapes.data?.tapes.map((tape) => <button key={tape.name} className="file-link tape-link" title={tapeLabel(tape.name)}
          aria-current={position?.tape === tape.name ? 'true' : undefined} onClick={() => changePosition({ tape: tape.name })}>
          <Icon name="records" /><span>{tapeLabel(tape.name)}</span><small>{tape.entries}</small></button>)}
      </aside>
      <section className="split-reader record-reader" ref={reader} aria-label="记录内容">
        {position && <header className="reader-title row-heading">
          <strong className="grow">{tapeLabel(position.tape)}</strong>
          <label className="check-label"><input type="checkbox" checked={showEvents} onChange={(event) => setShowEvents(event.target.checked)} />显示事件</label>
        </header>}
        <ErrorLine>{page.error}</ErrorLine>
        {!currentPage && !page.error && (page.loading || !!position) && <Empty>载入记录…</Empty>}
        {currentPage && !visible.length && <Empty>{entries.length ? '本页只有事件。' : '这段记录没有条目。'}</Empty>}
        {visible.map((entry) => {
          const isFocused = matchesFocus(entry, position?.focus);
          const isSelected = selectedEntry?.id === entry.id;
          return <Entry entry={entry} timezone={timezone} onLocalFile={onLocalFile}
            focus={isFocused} focusedCallId={isFocused ? focusedCallId : undefined}
            selected={isSelected} wideInspector={wideInspector}
            inlineDetail={!wideInspector && isSelected && selectedId != null}
            query={isFocused ? activeQuery : ''} onSelect={chooseEntry} key={entry.id} />;
        })}
        {currentPage && position && entries.length > 0 && <footer className="pager">
          <button className="button" disabled={!currentPage.more_before || page.loading}
            onClick={() => changePosition({ tape: position.tape, before: entries[0].id })}>更早</button>
          <span className="meta">本页 {visible.length} 条</span>
          <button className="button" disabled={!currentPage.more_after || page.loading}
            onClick={() => changePosition({ tape: position.tape, from: entries.at(-1)!.id + 1 })}>较新</button>
        </footer>}
      </section>
      {showSideInspector && selectedEntry && <aside className="record-inspector" ref={inspector} aria-label="轨迹详情">
        <header className="inspector-header row-heading">
          <strong className="grow">{entryTitle(selectedEntry)}</strong>
          <span className="meta">#{selectedEntry.id}</span>
          <time className="meta" dateTime={new Date(selectedEntry.at).toISOString()}>{dateTime(selectedEntry.at, timezone)}</time>
          <button type="button" className="button quiet icon-button" aria-label="关闭轨迹详情" title="关闭轨迹详情"
            onClick={() => { setSelectedId(null); setInspectorClosed(true); }}>
            <Icon name="close" />
          </button>
        </header>
        <InspectorContent entry={selectedEntry}
          focusedCallId={matchesFocus(selectedEntry, position?.focus) ? focusedCallId : undefined}
          query={matchesFocus(selectedEntry, position?.focus) ? activeQuery : ''} onLocalFile={onLocalFile} />
      </aside>}
    </section>
  </section></LocalFileContext>;
}
