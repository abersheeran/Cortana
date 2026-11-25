import { constants } from 'node:fs';
import { lstat, open, readdir, realpath, stat } from 'node:fs/promises';
import { extname, isAbsolute, join, relative, sep } from 'node:path';

export const MAX_NOTE_BYTES = 512 * 1024;
const extensions = new Set(['.md', '.markdown', '.txt', '.text']);

function visiblePath(path: string) {
  return path.length > 0 && !isAbsolute(path) && !path.includes('\0') &&
    path.split('/').every((part) => part.length > 0 && !part.startsWith('.'));
}

function notePath(path: string) {
  return visiblePath(path) && extensions.has(extname(path).toLowerCase());
}

export class MemoryNotes {
  private constructor(readonly root: string) {}

  static async open(dataDir: string): Promise<MemoryNotes | null> {
    const data = await realpath(dataDir);
    const expected = join(data, 'memory');
    try {
      const root = await realpath(expected);
      if (root !== expected || !(await stat(root)).isDirectory()) throw new Error('记忆目录不在数据目录内');
      return new MemoryNotes(root);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === 'ENOENT') return null;
      throw error;
    }
  }

  async resolve(path: string): Promise<string> {
    if (!notePath(path)) throw new Error('无效的记忆笔记路径');
    const target = await this.#target(path);
    if (!notePath(relative(this.root, target).split(sep).join('/'))) throw new Error('无效的记忆笔记路径');
    const file = await stat(target);
    if (!file.isFile() || file.size > MAX_NOTE_BYTES) throw new Error('无法读取此记忆笔记');
    return target;
  }

  async read(path: string): Promise<string> {
    const target = await this.resolve(path);
    const handle = await open(target, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    try {
      const file = await handle.stat();
      const current = await this.#target(path);
      const checked = await lstat(current);
      if (target !== current || file.dev !== checked.dev || file.ino !== checked.ino ||
          !file.isFile() || file.size > MAX_NOTE_BYTES) throw new Error('无法读取此记忆笔记');

      const bytes = Buffer.alloc(MAX_NOTE_BYTES + 1);
      let position = 0;
      while (position < bytes.length) {
        const { bytesRead } = await handle.read(bytes, position, bytes.length - position, position);
        if (!bytesRead) break;
        position += bytesRead;
      }
      if (position > MAX_NOTE_BYTES) throw new Error('记忆笔记超过 512 KiB');
      const text = new TextDecoder('utf-8', { fatal: true }).decode(bytes.subarray(0, position));
      if (text.includes('\0')) throw new Error('记忆笔记必须为文本');
      return text;
    } finally {
      await handle.close();
    }
  }

  async list(query: string) {
    const filter = query.trim().toLocaleLowerCase();
    const files: { path: string; bytes: number }[] = [];
    const ancestors = new Set<string>();
    const walk = async (folder: string, parent = '') => {
      if (ancestors.has(folder)) return;
      ancestors.add(folder);
      try {
        const entries = await readdir(folder);
        for (const name of entries) {
          if (name.startsWith('.')) continue;
          const path = parent ? parent + '/' + name : name;
          try {
            const target = await this.#target(path);
            const item = await stat(target);
            if (item.isDirectory()) await walk(target, path);
            else if (item.isFile() && item.size <= MAX_NOTE_BYTES && notePath(path) &&
                     notePath(relative(this.root, target).split(sep).join('/'))) {
              if (!filter || path.toLocaleLowerCase().includes(filter) ||
                  (await this.read(path)).toLocaleLowerCase().includes(filter)) files.push({ path, bytes: item.size });
            }
          } catch {
            // A broken link or an entry removed by the backend is omitted.
          }
        }
      } finally {
        ancestors.delete(folder);
      }
    };
    await walk(this.root);
    const rank = (path: string) => path === 'MEMORY.md' ? 0 : path === 'SHORT-TERM.md' ? 1 : 2;
    return files.sort((a, b) => rank(a.path) - rank(b.path) || a.path.localeCompare(b.path, 'zh-CN'));
  }

  async #target(path: string) {
    if (!visiblePath(path)) throw new Error('无效的记忆笔记路径');
    if (await realpath(this.root) !== this.root) throw new Error('记忆目录已更改');
    const resolved = await realpath(join(this.root, path));
    const inside = relative(this.root, resolved).split(sep).join('/');
    if (!visiblePath(inside)) throw new Error('无法打开记忆目录之外的文件');
    return resolved;
  }
}
