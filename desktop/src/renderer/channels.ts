import { withChannel, type Channel, type ChannelField, type Channels, type SettingValue } from '../shared/protocol.js';

type ChannelAction = { type: 'snapshot'; snapshot: Channels | null } | { type: 'event'; channel: Channel };

export function channelReducer(state: Channels | null, action: ChannelAction): Channels | null {
  return action.type === 'snapshot' ? action.snapshot : withChannel(state, action.channel);
}

export function channelNeedsAttention(channel: Channel): boolean {
  return channel.state === 'failed' || channel.state === 'conflict' || (channel.enabled && channel.state === 'external');
}

export interface FieldDraft {
  value: SettingValue;
  entry?: string;
}

export type ChannelDraft = Record<string, FieldDraft>;

function currentValue(channel: Channel, field: ChannelField): SettingValue {
  const value = Object.hasOwn(channel.settings, field.key) ? channel.settings[field.key] : undefined;
  switch (field.kind) {
    case 'secret': return '';
    case 'text': return typeof value === 'string' ? value : '';
    case 'url': return typeof value === 'string' ? value : null;
    case 'bool': return value === true;
    case 'integer': return typeof value === 'number' && Number.isSafeInteger(value) ? value : null;
    case 'integer_list':
    case 'string_list': return Array.isArray(value) ? value : [];
    default: return null;
  }
}

export function channelDraft(channel: Channel): ChannelDraft {
  return Object.fromEntries(channel.fields.map((field) => [field.key, { value: currentValue(channel, field) }]));
}

export function addListEntry(field: ChannelField, draft: FieldDraft): FieldDraft {
  const entry = draft.entry?.trim();
  if (!entry) return { ...draft, entry: '' };
  if (field.kind === 'integer_list') {
    const id = Number(entry);
    if (!/^-?\d+$/.test(entry) || !Number.isSafeInteger(id)) throw new Error('请输入整数。');
    const values = (draft.value as number[]);
    return { value: values.includes(id) ? values : [...values, id], entry: '' };
  }
  const values = (draft.value as string[]);
  return { value: values.includes(entry) ? values : [...values, entry], entry: '' };
}

export function settingsPatch(channel: Channel, draft: ChannelDraft): Record<string, SettingValue> {
  const changes: [string, SettingValue][] = [];
  for (const field of channel.fields) {
    const { key, kind, label, required } = field;
    const before = currentValue(channel, field);
    const input = draft[key] ?? { value: before };
    let after = input.value;
    switch (kind) {
      case 'secret':
        after = typeof after === 'string' ? after.trim() : '';
        if (!after && channel.settings[key + '_set'] !== true && required) throw new Error(`请输入 ${label}。`);
        if (!after) continue;
        break;
      case 'url':
        after = typeof after === 'string' ? after.trim() || null : null;
        if (after) {
          try { new URL(after); } catch { throw new Error(`请输入有效的${label}。`); }
        }
        if (!after && required) throw new Error(`请输入${label}。`);
        break;
      case 'integer': {
        const text = input.entry?.trim() ?? (typeof after === 'number' ? String(after) : '');
        if (!text) {
          if (required) throw new Error(`请输入${label}。`);
          continue;
        }
        const value = Number(text);
        if (!/^-?\d+$/.test(text) || !Number.isSafeInteger(value)) throw new Error(`${label}必须是整数。`);
        after = value;
        break;
      }
      case 'integer_list':
      case 'string_list':
        after = addListEntry(field, input).value;
        if (required && !(after as unknown[]).length) throw new Error(`请添加${label}。`);
        break;
      case 'text':
        if (required && typeof after === 'string' && !after.trim()) throw new Error(`请输入${label}。`);
        break;
      case 'bool': break;
      default: continue;
    }
    if (!channel.configured || JSON.stringify(before) !== JSON.stringify(after)) changes.push([key, after]);
  }
  return Object.fromEntries(changes);
}
