import { useEffect, useRef, useState } from 'react';
import type { InspectedAttachment, InspectedFiles } from '../shared/desktop.js';
import { maxAttachments, maxInlineBytes, type AttachmentInput, type PublicAttachment } from '../shared/protocol.js';
import { api } from './api';
import { errorText } from './format';

export interface DraftAttachment {
  id: string;
  info: PublicAttachment;
  thumbnail?: string;
  input: { path: string } | { file: File };
}

type FileInput = { file: File; path: string };

export function incomingFiles(data: DataTransfer, pathForFile: (file: File) => string, fromClipboard: boolean): FileInput[] {
  const files = Array.from(data.files);
  if (!files.length) {
    for (const item of Array.from(data.items)) {
      const file = item.kind === 'file' ? item.getAsFile() : null;
      if (file) files.push(file);
    }
  }
  const plain = fromClipboard && !!data.getData('text/plain');
  return files.map((file) => ({ file, path: pathForFile(file) }))
    .filter(({ path }) => path || !fromClipboard || !plain);
}

export async function encodeAttachment(attachment: DraftAttachment): Promise<AttachmentInput> {
  if ('path' in attachment.input) return attachment.input;
  const { file } = attachment.input;
  if (file.size > maxInlineBytes) throw new Error('剪贴板附件不能超过 20 MiB。');
  const data_base64 = await new Promise<string>((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      if (typeof reader.result !== 'string') {
        reject(new Error('无法读取剪贴板附件。'));
        return;
      }
      const comma = reader.result.indexOf(',');
      if (comma < 0) reject(new Error('无法读取剪贴板附件。'));
      else resolve(reader.result.slice(comma + 1));
    };
    reader.onerror = reader.onabort = () => reject(new Error('无法读取剪贴板附件。'));
    reader.readAsDataURL(file);
  });
  return { name: attachment.info.name, mime_type: file.type || undefined, data_base64 };
}

const supportedImages = new Set(['image/png', 'image/jpeg', 'image/gif', 'image/webp']);
const limitError = `最多可添加 ${maxAttachments} 个附件。`;

function diskDraft({ thumbnail, ...info }: InspectedAttachment): DraftAttachment {
  return { id: crypto.randomUUID(), info, thumbnail: thumbnail ?? undefined, input: { path: info.path } };
}

export function useDraftAttachments() {
  const [drafts, setDrafts] = useState<DraftAttachment[]>([]);
  const [errors, setErrors] = useState<string[]>([]);
  const [importing, setImporting] = useState(false);
  const urls = useRef(new Set<string>());
  const mounted = useRef(true);
  const locked = useRef(false);

  useEffect(() => {
    mounted.current = true;
    const current = urls.current;
    return () => {
      mounted.current = false;
      for (const url of current) URL.revokeObjectURL(url);
      current.clear();
    };
  }, []);

  const revoke = (url?: string) => {
    if (url && urls.current.delete(url)) URL.revokeObjectURL(url);
  };

  const clear = () => {
    for (const url of urls.current) revoke(url);
    setDrafts([]);
    setErrors([]);
  };

  const remove = (id: string) => {
    revoke(drafts.find((draft) => draft.id === id)?.thumbnail);
    setDrafts(drafts.filter((draft) => draft.id !== id));
    setErrors([]);
  };

  const add = async (load: (slots: number) => Promise<{ drafts: DraftAttachment[]; errors: string[] }>) => {
    if (locked.current) return;
    const slots = maxAttachments - drafts.length;
    if (!slots) {
      setErrors([limitError]);
      return;
    }
    locked.current = true;
    setImporting(true);
    try {
      const result = await load(slots);
      if (mounted.current) {
        setDrafts((current) => [...current, ...result.drafts]);
        setErrors(result.errors);
      }
    } catch (error) {
      if (mounted.current) setErrors([errorText(error)]);
    } finally {
      locked.current = false;
      if (mounted.current) setImporting(false);
    }
  };

  const pick = () => add(async (slots) => {
    const { files, errors } = await api.pickFiles();
    if (files.length > slots && !errors.includes(limitError)) errors.push(limitError);
    return { drafts: files.slice(0, slots).map(diskDraft), errors };
  });

  const receive = (files: FileInput[]) => add(async (slots) => {
    const inputs = files.slice(0, slots);
    const paths = inputs.flatMap(({ path }) => path ? [path] : []);
    const inspected: InspectedFiles = paths.length ? await api.inspectFiles(paths) : { files: [], errors: [] };
    const errors = inspected.errors;
    if (files.length > slots) errors.push(limitError);
    if (!mounted.current) return { drafts: [], errors };
    const byPath = new Map(inspected.files.map((file) => [file.path, file]));
    const drafts = inputs.flatMap(({ file, path }): DraftAttachment[] => {
      if (path) {
        const result = byPath.get(path);
        return result ? [diskDraft(result)] : [];
      }
      if (file.size > maxInlineBytes) {
        errors.push(`无法添加 ${file.name || '剪贴板文件'}，文件超过 20 MiB。`);
        return [];
      }
      const mime = file.type || 'application/octet-stream';
      const isImage = supportedImages.has(mime);
      const thumbnail = isImage ? URL.createObjectURL(file) : undefined;
      if (thumbnail) urls.current.add(thumbnail);
      return [{
        id: crypto.randomUUID(), input: { file }, thumbnail,
        info: { name: file.name || '剪贴板图片', kind: 'file', size: file.size, mime_type: mime, is_image: isImage },
      }];
    });
    return { drafts, errors };
  });

  return { drafts, errors, importing, locked, pick, receive, remove, clear };
}
