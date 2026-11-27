import { constants } from 'node:fs';
import { open, realpath, stat } from 'node:fs/promises';
import { basename, isAbsolute } from 'node:path';
import type { InspectedFiles } from '../shared/desktop.js';
import { maxAttachments, maxImageBytes } from '../shared/protocol.js';

type Thumbnail = (bytes: Buffer, path: string) => Promise<string | null>;

export function isAttachmentPath(value: unknown): value is string {
  return typeof value === 'string' && !value.includes('\0') && isAbsolute(value);
}

export async function inspectFiles(paths: unknown, thumbnail: Thumbnail): Promise<InspectedFiles> {
  if (!Array.isArray(paths)) throw new Error('附件路径必须是列表。');
  const files: InspectedFiles['files'] = [];
  const errors: string[] = [];
  for (const path of paths.slice(0, maxAttachments)) {
    if (!isAttachmentPath(path)) {
      errors.push('附件路径必须是绝对路径。');
      continue;
    }
    const name = basename(path);
    try {
      const resolved = await realpath(path);
      const info = await stat(resolved);
      if (!info.isFile()) {
        errors.push(`无法添加 ${name}，请选择普通文件。`);
        continue;
      }
      const preview = info.size <= maxImageBytes ? await readPreview(resolved, thumbnail) : null;
      files.push({
        path, name, size: info.size, kind: 'file', is_image: !!preview,
        mime_type: preview?.mime ?? 'application/octet-stream', thumbnail: preview?.url ?? null,
      });
    } catch {
      errors.push(`无法读取附件 ${name}。`);
    }
  }
  if (paths.length > maxAttachments) errors.push(`最多可添加 ${maxAttachments} 个附件。`);
  return { files, errors };
}

export async function attachmentPreview(path: string, thumbnail: Thumbnail): Promise<string | null> {
  try {
    return (await readPreview(await realpath(path), thumbnail))?.url ?? null;
  } catch {
    return null;
  }
}

async function readPreview(path: string, thumbnail: Thumbnail): Promise<{ mime: string; url: string | null } | null> {
  try {
    const file = await open(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    try {
      const info = await file.stat();
      if (!info.isFile() || info.size < 3 || info.size > maxImageBytes) return null;
      const header = Buffer.alloc(Math.min(12, info.size));
      if ((await file.read(header, 0, header.length, 0)).bytesRead !== header.length) return null;
      const mime = imageMime(header);
      if (!mime) return null;
      const bytes = Buffer.alloc(info.size);
      header.copy(bytes);
      let offset = header.length;
      while (offset < bytes.length) {
        const { bytesRead } = await file.read(bytes, offset, bytes.length - offset, offset);
        if (!bytesRead) return null;
        offset += bytesRead;
      }
      return { mime, url: await thumbnail(bytes, path) };
    } finally {
      await file.close();
    }
  } catch {
    return null;
  }
}

function imageMime(bytes: Buffer): string | undefined {
  if (bytes.subarray(0, 8).equals(pngSignature)) return 'image/png';
  if (bytes[0] === 0xff && bytes[1] === 0xd8 && bytes[2] === 0xff) return 'image/jpeg';
  const header = bytes.toString('latin1');
  if (header.startsWith('GIF87a') || header.startsWith('GIF89a')) return 'image/gif';
  if (header.startsWith('RIFF') && header.slice(8, 12) === 'WEBP') return 'image/webp';
}

const pngSignature = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
