import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { mkdir, mkdtemp, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { MAX_NOTE_BYTES, MemoryNotes } from '../src/main/memory';

let data: string;
let root: string;

beforeEach(async () => {
  data = await mkdtemp(join(tmpdir(), 'cortana-memory-test-'));
  root = join(data, 'memory');
  await mkdir(join(root, 'topics'), { recursive: true });
});

afterEach(async () => { await rm(data, { recursive: true, force: true }); });

describe('memory paths', () => {
  it('allows Markdown and text inside memory and matches names and contents', async () => {
    await writeFile(join(root, 'MEMORY.md'), '# Index');
    await writeFile(join(root, 'SHORT-TERM.md'), '# Unverified');
    await writeFile(join(root, 'topics/Notes.TXT'), 'Location: example');
    await writeFile(join(root, 'topics/image.png'), 'hidden by extension');
    const notes = (await MemoryNotes.open(data))!;
    expect((await notes.list('')).map(({ path }) => path)).toEqual(['MEMORY.md', 'SHORT-TERM.md', 'topics/Notes.TXT']);
    expect((await notes.list('location')).map(({ path }) => path)).toEqual(['topics/Notes.TXT']);
    expect((await notes.list('NOtes')).map(({ path }) => path)).toEqual(['topics/Notes.TXT']);
    await expect(notes.read('topics/Notes.TXT')).resolves.toBe('Location: example');
  });

  it('rejects an absolute path, traversal, hidden data, and symlinks escaping memory', async () => {
    await writeFile(join(data, 'outside.txt'), 'outside');
    await writeFile(join(root, '.hidden.md'), 'hidden');
    await writeFile(join(root, 'safe.md'), 'inside');
    await symlink(join(data, 'outside.txt'), join(root, 'escape.md'));
    await symlink(join(root, '.hidden.md'), join(root, 'hidden-alias.md'));
    await symlink(join(root, 'safe.md'), join(root, 'inside.md'));
    await symlink(root, join(root, 'topics/cycle'));
    const notes = (await MemoryNotes.open(data))!;
    expect((await notes.list('')).map(({ path }) => path)).toEqual(['inside.md', 'safe.md']);
    for (const path of [join(data, 'outside.txt'), '../outside.txt', '.hidden.md', 'escape.md', 'hidden-alias.md']) {
      await expect(notes.read(path)).rejects.toThrow();
    }
    await expect(notes.read('inside.md')).resolves.toBe('inside');
  });

  it('rejects oversized and binary files and a symlinked memory root', async () => {
    await writeFile(join(root, 'large.md'), Buffer.alloc(MAX_NOTE_BYTES + 1));
    await writeFile(join(root, 'binary.txt'), Buffer.from([0, 65]));
    const notes = (await MemoryNotes.open(data))!;
    expect((await notes.list('')).map(({ path }) => path)).not.toContain('large.md');
    await expect(notes.read('large.md')).rejects.toThrow();
    await expect(notes.read('binary.txt')).rejects.toThrow();
    await rm(root, { recursive: true });
    await mkdir(join(data, 'elsewhere'));
    await symlink(join(data, 'elsewhere'), root);
    await expect(MemoryNotes.open(data)).rejects.toThrow();
  });
});
