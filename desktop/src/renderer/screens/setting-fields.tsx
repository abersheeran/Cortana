import { useEffect, useId, useRef, useState, type ReactNode } from 'react';
import type { ConfigTable, ConfigValue } from '../../shared/desktop.js';
import { api } from '../api';
import { ErrorLine, Icon } from '../components';
import { fieldIssue, fieldPath, isTable, tableAt, valueAt, type Field, type Group } from '../configuration';

type Change = (path: string[], value: ConfigValue | undefined) => void;

export function EditDialog({ title, children, onCancel, onApply, action = '完成' }: {
  title: string; children: ReactNode; onCancel: () => void; onApply: () => void; action?: string;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  const id = useId();
  useEffect(() => { ref.current?.showModal(); }, []);
  return <dialog className="confirm edit-dialog" aria-labelledby={id} ref={ref}
    onCancel={(event) => { event.preventDefault(); onCancel(); }}>
    <form autoComplete="off" onSubmit={(event) => { event.preventDefault(); onApply(); }}>
      <h2 id={id}>{title}</h2>
      {children}
      <footer className="actions end">
        <button type="button" className="button quiet" onClick={onCancel}>取消</button>
        <button className="button primary" type="submit">{action}</button>
      </footer>
    </form>
  </dialog>;
}

function PairDialog({ title, extra, name, entries, onCancel, onSave }: {
  title: string; extra: boolean; name: string; entries: ConfigTable;
  onCancel: () => void; onSave: (key: string, value: ConfigValue) => void;
}) {
  const old = name ? entries[name] : undefined;
  const [key, setKey] = useState(name);
  const [kind, setKind] = useState<string>(old == null ? 'string' : typeof old);
  const [value, setValue] = useState(old == null ? '' : typeof old === 'string' ? old : JSON.stringify(old, null, 2));
  const [error, setError] = useState('');
  const secret = !extra || old === null || /key|secret|token$|password|authorization/i.test(key) && !/max_tokens$/i.test(key);
  const save = () => {
    const clean = key.trim();
    if (!clean || /[\x00-\x1f]/.test(clean)) return setError('请输入有效的名称。');
    if (clean !== name && Object.hasOwn(entries, clean)) return setError('这个名称已在使用。');
    if (old === null && !value) return setError('请填写新的值。要保留原值，请选择取消。');
    if (kind === 'string') return onSave(clean, value);
    try {
      const parsed: unknown = JSON.parse(value);
      if (parsed === null || typeof parsed !== kind ||
        (typeof parsed === 'number' && (!Number.isFinite(parsed) || Number.isInteger(parsed) && !Number.isSafeInteger(parsed)))) {
        throw new Error();
      }
      onSave(clean, parsed as ConfigValue);
    } catch {
      setError(kind === 'number' ? '请填写有效的数字。' : '请使用有效的 JSON 对象或数组。');
    }
  };
  return <EditDialog title={(name ? '编辑' : '添加') + title} onApply={save} onCancel={onCancel}>
    <div className="edit-pair-name">
      <label>名称<input aria-label={title + '名称'} autoFocus={!name} disabled={!!name} value={key} spellCheck={false}
        placeholder={extra ? '例如 temperature' : title === '请求头' ? '例如 Authorization' : '例如 PATH'}
        onChange={(e) => setKey(e.target.value)} /></label>
      {extra && <label>类型<select value={kind} onChange={(e) => {
        setKind(e.target.value);
        setValue(e.target.value === 'boolean' ? 'true' : '');
      }}>
        <option value="string">文本</option><option value="number">数字</option>
        <option value="boolean">布尔值</option><option value="object">JSON</option>
      </select></label>}
    </div>
    <label>值
      {kind === 'object' ? <textarea aria-label={title + '值'} autoFocus={!!name} value={value} rows={5} spellCheck={false}
        placeholder="输入 JSON 对象或数组" onChange={(e) => setValue(e.target.value)} />
        : kind === 'boolean' ? <select aria-label={title + '值'} value={value} onChange={(e) => setValue(e.target.value)}>
          <option value="true">true</option><option value="false">false</option>
        </select>
        : <input aria-label={title + '值'} autoFocus={!!name} value={value} spellCheck={false}
          type={secret ? 'password' : 'text'} autoComplete="new-password"
          placeholder={old === null ? '输入新值以替换已保存的内容' : kind === 'number' ? '例如 0.7' : '输入内容'}
          onChange={(e) => setValue(e.target.value)} />}
    </label>
    <ErrorLine>{error}</ErrorLine>
  </EditDialog>;
}

function Pairs({ entries, field, path, change }: { entries: ConfigTable; field: Field; path: string[]; change: Change }) {
  const [editing, setEditing] = useState<string>();
  const extra = field.kind === 'extra';
  const title = extra ? '参数' : field.label;
  return <div className="config-pairs">
    {Object.entries(entries).map(([name, value]) => {
      const hidden = value === null || !extra || /api[_-]?key|secret|token$|password|authorization/i.test(name);
      return <div key={name} className="config-pair">
        <button type="button" className="pair-edit" aria-label={'编辑' + title + ' ' + name} onClick={() => setEditing(name)}>
          <code>{name}</code><span>{hidden ? value === null ? '已设置' : '待保存' :
            typeof value === 'string' ? value || '空文本' : JSON.stringify(value)}</span>
          <Icon name="edit" />
        </button>
        <button type="button" className="button quiet icon-button" title={'移除' + title + ' ' + name}
          aria-label={'移除' + title + ' ' + name} onClick={() => change([...path, name], undefined)}><Icon name="close" /></button>
      </div>;
    })}
    <button className="button config-add" type="button" onClick={() => setEditing('')}><Icon name="plus" />添加{title}</button>
    {editing !== undefined && <PairDialog title={title} extra={extra} name={editing} entries={entries}
      onCancel={() => setEditing(undefined)} onSave={(key, value) => {
        change([...path, key], value);
        setEditing(undefined);
      }} />}
  </div>;
}

function ListEditor({ items, field, onChange }: { items: string[]; field: Field; onChange: (next: string[]) => void }) {
  const list = useRef<HTMLDivElement>(null);
  const add = () => {
    onChange([...items, '']);
    requestAnimationFrame(() => list.current?.querySelector<HTMLTextAreaElement>('.config-list-item:last-of-type textarea')?.focus());
  };
  return <div className="config-list" ref={list}>
    {items.map((item, index) => <div className="config-list-item" key={index}>
      <textarea aria-label={field.label + ' ' + (index + 1)} autoComplete="off" spellCheck={false} rows={1}
        value={item} placeholder={field.hint} onChange={(e) => onChange(items.with(index, e.target.value))}
        onKeyDown={(e) => {
          if (!e.nativeEvent.isComposing && e.keyCode !== 229 && !e.shiftKey && e.key === 'Enter') {
            e.preventDefault();
            add();
          }
        }} />
      <button className="button quiet icon-button" aria-label={'移除' + field.label + ' ' + (index + 1)}
        type="button" onClick={() => onChange(items.filter((_, i) => i !== index))}><Icon name="close" /></button>
    </div>)}
    <button className="button config-add" type="button" onClick={add}><Icon name="plus" />添加{field.label}</button>
  </div>;
}

function Editor({ data, original, group, field, defaultPrompt, change }: {
  data: ConfigTable; original: ConfigTable; group: Group; field: Field; defaultPrompt: string; change: Change;
}) {
  const id = useId();
  const path = fieldPath(group, field, original);
  const [pickerError, setPickerError] = useState('');
  const current = valueAt(data, path);
  const before = valueAt(original, path);
  const modified = JSON.stringify(current) !== JSON.stringify(before);
  const set = (value: ConfigValue | undefined) => change(path, value);
  const mode = field.kind;
  const label = field.label;
  const secret = mode === 'secret' || current === null || before === null;
  const inherited = current === undefined;
  const issue = modified && fieldIssue(field, current);
  const groupData = tableAt(data, group.path);
  const judge = group.path.length === 1 && (group.path[0] === 'topic' || group.path[0] === 'shell');
  const typeSafe = judge && (groupData.provider === 'typesafe' || groupData.provider === undefined &&
    /^jev(?:-|$)/i.test(String(groupData.model ?? groupData.judge_model ?? '')));
  const hint = typeSafe && field.key === 'model' ? 'jev-latest' :
    typeSafe && field.key === 'base_url' ? 'https://api.typesafe.ai/v1' : field.hint;
  const isList = mode === 'list' || mode === 'pairs' || mode === 'extra';
  const wide = mode === 'prompt' || isList || secret || (mode === 'text' && field.key !== 'timezone');
  const control = { id, 'aria-label': label, 'aria-describedby': field.help ? id + '-help' : undefined, 'aria-invalid': !!issue };
  const reset = (caption: string, action: () => void) =>
    <button className="button quiet field-reset" type="button" onClick={action} aria-label={caption + ' · ' + label} title={caption}>
      <Icon name="undo" />{caption}
    </button>;

  let input: ReactNode;
  if (mode === 'switch') {
    const checked = typeof current === 'boolean' ? current : !!field.enabled;
    input = <input {...control} type="checkbox" role="switch" checked={checked}
      onChange={(e) => set(before === undefined && e.target.checked === field.enabled ? undefined : e.target.checked)} />;
  } else if (mode === 'select') {
    const selected = field.key === 'type' ? current === 'streamable-http' ? 'http' : current || 'stdio' : current;
    const defaultValue = field.key === 'approval' && before === 'auto' ? before : undefined;
    input = <select {...control} value={field.options?.some(([value]) => value === selected) ? String(selected) : ''}
      onChange={(e) => set(e.target.value || defaultValue)}>
      {field.options?.map(([value, title]) => <option key={value} value={value}>{title}</option>)}
    </select>;
  } else if (mode === 'list' && current === null) {
    input = <div className="actions">
      <span className="meta grow">参数可能包含凭据，已隐藏整组内容。</span>
      <button className="button" type="button" onClick={() => set([''])}>替换参数</button>
      <button className="button quiet" type="button" onClick={() => set(undefined)}>移除参数</button>
    </div>;
  } else if (mode === 'list') {
    const empty = Array.isArray(before) && before.length === 0 ? before : undefined;
    input = <ListEditor field={field} items={Array.isArray(current) ? current as string[] : []}
      onChange={(items) => set(items.length ? items : empty)} />;
  } else if (mode === 'pairs' || mode === 'extra') {
    input = <Pairs entries={isTable(current) ? current : {}} field={field} path={path} change={change} />;
  } else if (mode === 'prompt') {
    input = <textarea {...control} className="role-prompt" rows={7} spellCheck={false}
      value={typeof current === 'string' ? current : defaultPrompt} onChange={(e) => set(e.target.value)} />;
  } else if (field.key === 'data_dir' || field.key === 'cwd') {
    input = <div className="config-secret">
      <input {...control} type="text" spellCheck={false} placeholder={hint} value={typeof current === 'string' ? current : ''}
        onChange={(e) => { setPickerError(''); set(e.target.value || undefined); }} />
      <button type="button" className="button" title={'选择' + label} aria-label={'选择' + label} onClick={async () => {
        setPickerError('');
        try {
          const directory = await api.pickDirectory();
          if (directory) set(directory);
        } catch { setPickerError('无法打开目录选择器，可以直接输入路径。'); }
      }}><Icon name="folder" />选择</button>
    </div>;
  } else if (secret) {
    input = <div className="config-secret">
      <input {...control} type="password" spellCheck={false} autoComplete="new-password"
        value={typeof current === 'string' ? current : ''}
        placeholder={current === null ? '已设置 · 输入新值即可更换' : before === null ? '保存后移除' : '未设置'}
        onChange={(e) => set(e.target.value || before)} />
      {current === null && <button type="button" className="button quiet" aria-label={'移除' + label}
        onClick={() => set(undefined)}>移除</button>}
    </div>;
  } else {
    input = <input {...control} type="text" inputMode={mode === 'number' ? 'numeric' : undefined} placeholder={hint}
      value={typeof current === 'string' || typeof current === 'number' ? current : ''} spellCheck={false}
      onChange={(event) => {
        const raw = event.target.value;
        if (mode === 'number' && /^\d+$/.test(raw) && Number.isSafeInteger(Number(raw))) set(Number(raw));
        else set(raw || undefined);
      }} />;
  }
  return <div className={'config-field' + (wide ? ' full' : '') + (wide && !isList && mode !== 'prompt' ? ' inline' : '') +
    (mode === 'switch' ? ' setting-row' : '')}
    data-field={path.join('.')} data-changed={modified || undefined}>
    <div className="field-info">
      <div className="field-title">{isList ? <strong>{label}</strong> : <label htmlFor={id}>{label}</label>}
        {modified ? reset('撤销', () => set(before)) :
          (mode === 'prompt' || mode === 'extra') && !inherited ? reset('恢复默认', () => set(undefined)) : null}
      </div>
      {field.help && <p className="meta" id={id + '-help'}>{typeSafe && field.key === 'api_key' ? '使用 TypeSafe 的密钥。' : field.help}</p>}
    </div>
    {input}
    <ErrorLine>{pickerError || issue}</ErrorLine>
  </div>;
}

export function FieldGroups({ groups, ...editor }: {
  groups: Group[]; data: ConfigTable; original: ConfigTable; defaultPrompt: string; change: Change;
}) {
  return groups.map((group) => <section className="surface config-group" key={group.title} aria-label={group.title}>
    {(group.fields.length > 1 || group.detail) && <header><h3>{group.title}</h3>
      {group.detail && <p className="meta">{group.detail}</p>}</header>}
    {group.fields.map((field) => <Editor key={field.key} {...editor} field={field} group={group} />)}
  </section>);
}
