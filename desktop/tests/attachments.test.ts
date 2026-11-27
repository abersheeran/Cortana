import { mkdtemp, mkdir, rm, symlink, truncate, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { expect, it, vi } from 'vitest';
import { attachmentPreview, inspectFiles } from '../src/main/attachments';
import { maxImageBytes } from '../src/shared/protocol';

it('inspects only regular files and generates thumbnails for supported raster images within the size limit', async () => {
  const root = await mkdtemp(join(tmpdir(), 'cortana-attachments-'));
  try {
    const png = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGM4IScHAAK2AQU0pnWqAAAAAElFTkSuQmCC', 'base64');
    const image = join(root, 'picture.png');
    const misnamed = join(root, 'not-image.png');
    const large = join(root, 'large.png');
    const dir = join(root, 'folder');
    const shortcut = join(root, 'shortcut');
    const missing = join(root, 'missing');
    await Promise.all([writeFile(image, png), writeFile(large, png), writeFile(misnamed, 'text'), mkdir(dir)]);
    await Promise.all([truncate(large, maxImageBytes + 1), symlink(image, shortcut)]);
    const thumbnail = vi.fn(async (_bytes: Buffer, _path: string) => 'data:image/png;base64,fixture');
    const { files, errors } = await inspectFiles([image, dir, misnamed, large, shortcut, missing, 'relative'], thumbnail);
    expect(files.map(({ name, is_image }) => [name, is_image])).toEqual([
      ['picture.png', true], ['not-image.png', false], ['large.png', false], ['shortcut', true],
    ]);
    expect(errors).toHaveLength(3);
    expect(thumbnail).toHaveBeenCalledTimes(2);
    expect(thumbnail.mock.calls.map((call) => call[0])).toEqual([png, png]);
    await expect(attachmentPreview(missing, thumbnail)).resolves.toBeNull();
    await expect(attachmentPreview(misnamed, thumbnail)).resolves.toBeNull();
    await expect(attachmentPreview(large, thumbnail)).resolves.toBeNull();
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});
