import { readFileSync, renameSync, writeFileSync } from 'node:fs';
import type { Rectangle } from 'electron';
import type { Preferences } from '../shared/desktop.js';

const defaults: Preferences = {
  theme: 'system', notifications: true, globalShortcut: true, sidebarCollapsed: false,
  openAtLogin: false, confirmQuit: true,
};

function preferencePatch(value: unknown): Partial<Preferences> {
  if (!value || typeof value !== 'object') return {};
  const patch = value as Partial<Preferences>;
  const result: Partial<Preferences> = {};
  if (patch.theme === 'system' || patch.theme === 'light' || patch.theme === 'dark') result.theme = patch.theme;
  for (const key of ['notifications', 'globalShortcut', 'sidebarCollapsed', 'openAtLogin', 'confirmQuit'] as const) {
    if (typeof patch[key] === 'boolean') result[key] = patch[key];
  }
  return result;
}

export class PreferenceStore {
  values = { ...defaults };
  bounds: Rectangle | undefined;

  constructor(private readonly path: string) {
    try {
      const data = JSON.parse(readFileSync(path, 'utf8'));
      this.values = { ...defaults, ...preferencePatch(data.preferences) };
      const b = data.bounds as Rectangle | undefined;
      if (b && [b.x, b.y, b.width, b.height].every(Number.isSafeInteger) &&
          b.width >= 760 && b.height >= 540 && b.width <= 10000 && b.height <= 10000) this.bounds = b;
    } catch {
      // Missing or invalid preferences fall back to the defaults.
    }
  }

  update(patch: unknown) {
    const values = { ...this.values, ...preferencePatch(patch) };
    this.#write(values, this.bounds);
    this.values = values;
    return values;
  }

  remember(bounds: Rectangle) {
    this.#write(this.values, bounds);
    this.bounds = bounds;
  }

  #write(preferences: Preferences, bounds?: Rectangle) {
    const temp = this.path + '.tmp';
    writeFileSync(temp, JSON.stringify({ preferences, bounds }, null, 2) + '\n', { mode: 0o600 });
    renameSync(temp, this.path);
  }
}
