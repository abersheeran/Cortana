import { useCallback, useEffect, useRef, useState, type FormEvent } from 'react';
import type { TranscriptEntry, TranscriptHit } from '../../shared/protocol.js';
import { api } from '../api';
import { Badge, Empty, ErrorLine, Icon, Markdown, useResource } from '../components';
import { dateTime, errorText, tapeLabel } from '../format';

const pageSize = 50;
const loadTapes = () => api.request('tapes');
type Position = { tape: string; from?: number; limit?: number; focus?: number };

function Highlight({ text, query }: { text: string; query: string }) {
  const words = query.trim().split(/\s+/).filter(Boolean).sort((a, b) => b.length - a.length);
  if (!words.length) return text;
  const escaped = words.map((word) => word.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'));
  return text.split(new RegExp('(' + escaped.join('|') + ')', 'giu')).map((part, index) =>
    index % 2 ? <mark key={index}>{part}</mark> : part);
}

function Entry({ entry, timezone, focus }: { entry: TranscriptEntry; timezone: string; focus: boolean }) {
  if (entry.kind === 'anchor') return <div className={`topic-divider ${focus ? 'highlight-entry' : ''}`} data-entry={entry.id}>
    <span>新话题</span>
  </div>;
  const name = entry.kind === 'event' ? entry.name || '事件'
    : entry.role === 'user' ? '你' : entry.role === 'assistant' ? 'Cortana' : entry.name || '工具';
  return <article data-entry={entry.id} className={`record-entry ${focus ? 'highlight-entry' : ''}`}>
    <div className="row-heading"><strong>{name}</strong><span className="meta">{dateTime(entry.at, timezone)}</span>
      {entry.is_error && <Badge tone="danger">出错</Badge>}</div>
    {entry.kind === 'event' || entry.role === 'tool' ? <pre>{entry.text}</pre> : <Markdown text={entry.text} />}
  </article>;
}

export function RecordsScreen({ timezone }: { timezone: string }) {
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

  const loadPage = useCallback(() => api.request('transcript_read', {
    tape: position?.tape ?? '', from: position?.from, limit: position?.limit ?? pageSize,
  }), [position]);
  const page = useResource(loadPage, undefined, !!position);

  useEffect(() => {
    if (!position && tapes.data?.tapes.length) setPosition({ tape: tapes.data.tapes[0].name });
  }, [position, tapes.data]);
  useEffect(() => {
    const focus = position?.focus;
    if (!page.data || !reader.current) return;
    if (focus != null) reader.current.querySelector(`[data-entry="${focus}"]`)?.scrollIntoView({ block: 'nearest' });
    else reader.current.scrollTop = 0;
  }, [page.data, position]);

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    const value = query.trim();
    if (!value) return;
    const request = ++searchRequest.current;
    setSearching(true);
    setSearchError('');
    try {
      const { hits } = await api.request('transcript_search', {
        query: value, tape: scoped ? position?.tape : undefined, limit: 50,
      });
      if (searchRequest.current === request) setSearch({ query: value, hits });
    } catch (error) {
      if (searchRequest.current === request) setSearchError(errorText(error));
    } finally {
      if (searchRequest.current === request) setSearching(false);
    }
  };

  const entries = page.data?.entries ?? [];
  const earlier = () => {
    if (!position || !entries.length) return;
    const first = entries[0].id;
    // The store assigns consecutive positive IDs per tape. "from" is inclusive.
    const from = Math.max(1, first - pageSize);
    if (first > from) setPosition({ tape: position.tape, from, limit: first - from });
  };

  return <div className="pane-scroll"><div className="pane records-pane">
    <form className="record-search" onSubmit={(event) => void submit(event)}>
      <label className="search-input"><Icon name="search" /><input aria-label="搜索记录" placeholder="搜索对话与任务原文"
        value={query} onChange={(event) => setQuery(event.target.value)} /></label>
      <button className="button primary" disabled={!query.trim() || searching} type="submit">{searching ? '搜索中…' : '搜索'}</button>
      <label className="check-label"><input type="checkbox" checked={scoped} disabled={!position}
        onChange={(event) => setScoped(event.target.checked)} /> 仅当前来源</label>
    </form>
    <ErrorLine>{searchError}</ErrorLine>
    {search && <section className="surface search-results" aria-label="搜索结果">
      <div className="list-toolbar"><strong>搜索结果 · {search.hits.length}</strong>
        <button className="button quiet" onClick={() => { setSearch(null); setQuery(''); }}>清除</button></div>
      {!search.hits.length && <Empty>没有匹配的记录。</Empty>}
      {search.hits.map((hit) => <button className="hit" key={hit.tape + ':' + hit.id} onClick={() => {
        if (hit.role == null) setShowEvents(true);
        setPosition({ tape: hit.tape, from: Math.max(1, hit.id - 6), focus: hit.id });
      }}><span className="meta">{tapeLabel(hit.tape)} · {dateTime(hit.at, timezone)}</span>
        <span><Highlight text={hit.text} query={search.query} /></span></button>)}
    </section>}
    <div className="split surface">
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
          <strong>{tapeLabel(position.tape)}</strong>
          <label className="check-label"><input type="checkbox" checked={showEvents} onChange={(event) => setShowEvents(event.target.checked)} /> 显示事件</label>
        </header>}
        <ErrorLine>{page.error}</ErrorLine>
        {page.loading && !page.data && <Empty>载入记录…</Empty>}
        {page.data && !entries.length && <Empty>这段记录没有条目。</Empty>}
        {entries.filter((entry) => entry.kind !== 'event' || showEvents).map((entry) =>
          <Entry entry={entry} timezone={timezone} focus={position?.focus === entry.id} key={entry.id} />)}
        {page.data && !!entries.length && <div className="pager">
          <button className="button" disabled={!page.data.more_before || page.loading} onClick={earlier}>更早</button>
          <span className="meta">第 {entries[0].id}–{entries.at(-1)!.id} 条</span>
          <button className="button" disabled={!page.data.more_after || page.loading} onClick={() => position &&
            setPosition({ tape: position.tape, from: entries.at(-1)!.id + 1 })}>较新</button>
        </div>}
      </section>
    </div>
  </div></div>;
}
