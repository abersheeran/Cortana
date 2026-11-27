import { useCallback, useEffect, useRef, useState, type FormEvent } from 'react';
import type { TranscriptEntry, TranscriptHit } from '../../shared/protocol.js';
import { api } from '../api';
import { Badge, Empty, ErrorLine, HeaderActions, Icon, Markdown, useResource } from '../components';
import { dateTime, errorText, highlightPattern, tapeLabel } from '../format';

const pageSize = 50;
const loadTapes = () => api.request('tapes');
type Position = { tape: string; from?: number; before?: number; focus?: number };

function Highlight({ text, query }: { text: string; query: string }) {
  const pattern = highlightPattern(query);
  return pattern ? text.split(pattern).map((part, index) =>
    index % 2 ? <mark key={index}>{part}</mark> : part) : text;
}

function Entry({ entry, timezone, focus, query }: {
  entry: TranscriptEntry; timezone: string; focus: boolean; query: string;
}) {
  if (entry.kind === 'anchor') {
    return <p className={'record-divider' + (focus ? ' highlight-entry' : '')} data-entry={entry.id}>
      <span>{entry.name === 'compact' ? '上下文整理' : '上下文分隔'}</span>
    </p>;
  }
  const name = entry.kind === 'event' ? entry.name || '事件'
    : entry.role === 'user' ? '你' : entry.role === 'assistant' ? 'Cortana' : entry.name || '系统';
  return <article data-entry={entry.id} className={'record-entry' + (focus ? ' highlight-entry' : '')}>
    <header className="row-heading"><strong>{name}</strong>
      <time className="meta" dateTime={new Date(entry.at).toISOString()}>{dateTime(entry.at, timezone)}</time>
      {entry.is_error && <Badge tone="danger">出错</Badge>}
    </header>
    {entry.kind === 'event' || entry.role === 'tool'
      ? <pre><Highlight text={entry.text} query={query} /></pre>
      : <Markdown text={entry.text} highlight={query} />}
  </article>;
}

export function RecordsScreen({ timezone, actions }: { timezone: string; actions: HTMLElement | null }) {
  const tapes = useResource(loadTapes);
  const [position, setPosition] = useState<Position | null>(null);
  const [showEvents, setShowEvents] = useState(false);
  const [query, setQuery] = useState('');
  const [scoped, setScoped] = useState(false);
  const [search, setSearch] = useState<{ query: string; hits: TranscriptHit[] } | null>(null);
  const [searching, setSearching] = useState(false);
  const [searchError, setSearchError] = useState('');
  const searchRequest = useRef(0);
  const reader = useRef<HTMLElement>(null);

  const loadPage = useCallback(async () => {
    const target = position!;
    const data = await api.request('transcript_read', {
      tape: target.tape, from: target.from, before: target.before, limit: pageSize,
    });
    return { position: target, data };
  }, [position]);
  const page = useResource(loadPage, undefined, !!position);
  const currentPage = page.data && page.data.position === position ? page.data.data : null;

  useEffect(() => {
    if (!position && tapes.data?.tapes.length) setPosition({ tape: tapes.data.tapes[0].name });
  }, [position, tapes.data]);
  useEffect(() => {
    if (!currentPage || !reader.current) return;
    const focus = position?.focus;
    if (focus != null) reader.current.querySelector('[data-entry="' + focus + '"]')?.scrollIntoView({ block: 'nearest' });
    else reader.current.scrollTop = 0;
  }, [currentPage, position, showEvents]);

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

  const entries = currentPage?.entries ?? [];
  const visible = entries.filter((entry) => entry.kind !== 'event' || showEvents);
  const clear = () => {
    searchRequest.current++;
    setSearch(null);
    setQuery('');
    setSearching(false);
    setSearchError('');
  };
  return <section className="pane-scroll reader-pane" aria-label="记录浏览">
    <HeaderActions target={actions}>
      <button className="button" disabled={tapes.loading || page.loading} onClick={() => {
        void tapes.refresh();
        if (position) void page.refresh();
      }}><Icon name="refresh" />刷新</button>
    </HeaderActions>
    <form className="record-search" onSubmit={(event) => void submit(event)}>
      <label className="search-input"><Icon name="search" /><input aria-label="搜索记录" placeholder="搜索对话与任务原文"
        value={query} onChange={(event) => setQuery(event.target.value)} /></label>
      <label className="check-label"><input type="checkbox" checked={scoped} disabled={!position}
        onChange={(event) => setScoped(event.target.checked)} />仅当前来源</label>
      <button className="button primary" disabled={!query.trim() || searching} type="submit">{searching ? '搜索中…' : '搜索'}</button>
    </form>
    <ErrorLine>{searchError}</ErrorLine>
    {search && <section className="surface search-results" aria-label="搜索结果">
      <header className="row-heading"><h2 className="grow">搜索结果 <span className="meta">{search.hits.length}</span></h2>
        <button className="button quiet" onClick={clear}>清除</button></header>
      {!search.hits.length && <Empty>没有匹配的记录。</Empty>}
      {search.hits.map((hit) => <button className="hit" key={hit.id} onClick={() => {
        if (hit.role == null) setShowEvents(true);
        setPosition({ tape: hit.tape, from: hit.id, focus: hit.id });
      }}><span className="meta">{tapeLabel(hit.tape)} · {dateTime(hit.at, timezone)}</span>
        <span><Highlight text={hit.text} query={search.query} /></span></button>)}
    </section>}
    <section className="split surface" aria-label="各来源记录">
      <aside className="split-nav" aria-label="记录来源">
        <h2>来源</h2>
        <ErrorLine>{tapes.error}</ErrorLine>
        {tapes.loading && !tapes.data && <Empty>载入来源…</Empty>}
        {tapes.data && !tapes.data.tapes.length && <Empty>暂无历史记录。</Empty>}
        {tapes.data?.tapes.map((tape) => <button key={tape.name} className="file-link tape-link"
          aria-current={position?.tape === tape.name ? 'true' : undefined} onClick={() => setPosition({ tape: tape.name })}>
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
        {visible.map((entry) => <Entry entry={entry} timezone={timezone} focus={position?.focus === entry.id}
          query={position?.focus === entry.id ? search?.query ?? '' : ''} key={entry.id} />)}
        {currentPage && position && entries.length > 0 && <footer className="pager">
          <button className="button" disabled={!currentPage.more_before || page.loading}
            onClick={() => setPosition({ tape: position.tape, before: entries[0].id })}>更早</button>
          <span className="meta">本页 {visible.length} 条</span>
          <button className="button" disabled={!currentPage.more_after || page.loading}
            onClick={() => setPosition({ tape: position.tape, from: entries.at(-1)!.id + 1 })}>较新</button>
        </footer>}
      </section>
    </section>
  </section>;
}
