import { useCallback, useEffect, useRef, useState } from 'react';
import { api } from '../api';
import { Badge, Empty, ErrorLine, Icon, Markdown, useResource, type Notify } from '../components';
import { errorText, noteLink, type NoteLocation } from '../format';

type Note = { path: string; bytes: number };
type TreeItem = { name: string; path: string; children?: TreeItem[] };

function fileTree(notes: Note[]) {
  const root: TreeItem[] = [];
  for (const { path } of notes) {
    const parts = path.split('/');
    let children = root;
    for (const [index, name] of parts.entries()) {
      const partialPath = parts.slice(0, index + 1).join('/');
      if (index === parts.length - 1) children.push({ name, path: partialPath });
      else {
        let directory = children.find((item) => item.path === partialPath);
        if (!directory) {
          directory = { name, path: partialPath, children: [] };
          children.push(directory);
        }
        children = directory.children!;
      }
    }
  }
  return root;
}

function Tree({ items, selected, onSelect }: { items: TreeItem[]; selected?: string; onSelect: (path: string) => void }) {
  return <ul className="file-tree">{items.map((item) => <li key={item.path}>
    {item.children ? <><div className="folder-label"><Icon name="folder" /> {item.name}</div>
      <Tree items={item.children} selected={selected} onSelect={onSelect} /></> :
      <button className="file-link" aria-current={selected === item.path ? 'true' : undefined} title={item.path}
        onClick={() => onSelect(item.path)}><Icon name="file" /><span>{item.name}</span>
        {item.path === 'SHORT-TERM.md' && <Badge tone="warning">未核实</Badge>}</button>}
  </li>)}</ul>;
}

export interface SleepControl {
  pending: boolean;
  summary: string | null;
  error: string;
  run: () => void;
}

export function MemoryScreen({ sleeping, sleep, notify }: { sleeping: boolean; sleep: SleepControl; notify: Notify }) {
  const [draft, setDraft] = useState('');
  const [query, setQuery] = useState('');
  const [location, setLocation] = useState<NoteLocation | null>(null);
  const [linkError, setLinkError] = useState('');
  const reader = useRef<HTMLElement>(null);
  const path = location?.path;
  const loadList = useCallback(() => api.memoryList(query), [query]);
  const loadNote = useCallback(() => path ? api.memoryRead(path) : Promise.resolve(''), [path]);
  const list = useResource(loadList);
  const note = useResource(loadNote, undefined, !!path);
  const wasSleeping = useRef(sleeping || sleep.pending);
  const working = sleeping || sleep.pending;

  useEffect(() => {
    const timer = window.setTimeout(() => setQuery(draft.trim()), 160);
    return () => window.clearTimeout(timer);
  }, [draft]);
  useEffect(() => {
    if (!location && list.data?.length) setLocation({ path: list.data[0].path });
  }, [list.data, location]);
  useEffect(() => {
    if (wasSleeping.current && !working) {
      void list.refresh();
      if (path) void note.refresh();
    }
    wasSleeping.current = working;
  }, [working, list.refresh, note.refresh, path]);
  useEffect(() => {
    if (reader.current) reader.current.scrollTop = 0;
  }, [path]);

  const openLink = useCallback((href: string) => {
    if (!path) return;
    const target = noteLink(path, href);
    if (target) {
      setLinkError('');
      setLocation(target);
    } else setLinkError('此链接指向记忆目录之外。');
  }, [path]);

  return <div className="pane-scroll"><div className="pane memory-pane">
    <div className="list-toolbar">
      <label className="search-input"><Icon name="search" /><input aria-label="搜索记忆"
        placeholder="搜索笔记名称或内容" value={draft} onChange={(event) => setDraft(event.target.value)} /></label>
      <div className="actions">
        <button className="button" onClick={() => void api.reveal({ kind: 'memory', path })
          .catch((error) => notify(errorText(error), true))}><Icon name="folder" /> 在访达中显示</button>
        <button className="button primary" disabled={working} onClick={sleep.run}>{working ? '正在整理…' : '立即整理记忆'}</button>
      </div>
    </div>
    <ErrorLine>{sleep.error}</ErrorLine>
    {sleep.summary !== null && <details className="surface sleep-summary" open>
      <summary>记忆整理结果</summary><Markdown text={sleep.summary} />
    </details>}
    <div className="split surface">
      <aside className="split-nav" aria-label="记忆笔记">
        <h2>笔记</h2>
        <ErrorLine>{list.error}</ErrorLine>
        {list.loading && !list.data && <Empty>载入笔记…</Empty>}
        {list.data && !list.data.length && <Empty>{query ? '没有匹配的笔记。' : '记忆目录中还没有笔记。'}</Empty>}
        {list.data && <Tree items={fileTree(list.data)} selected={path} onSelect={(path) => {
          setLinkError('');
          setLocation({ path });
        }} />}
      </aside>
      <section className="split-reader note-reader" ref={reader} aria-label="笔记内容">
        {path && <header className="reader-title"><span className="path">{path}</span>
          {path === 'SHORT-TERM.md' && <Badge tone="warning">未核实</Badge>}</header>}
        <ErrorLine>{note.error || linkError}</ErrorLine>
        {note.loading && note.data === null && <Empty>载入内容…</Empty>}
        {note.data != null && <Markdown text={note.data} onRelative={openLink} fragment={location?.fragment} />}
        {!path && !list.loading && <Empty>选择一份笔记阅读。</Empty>}
      </section>
    </div>
  </div></div>;
}
