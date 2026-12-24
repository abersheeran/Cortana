import { readFileSync, renameSync, writeFileSync } from 'node:fs';
import type { Rectangle } from 'electron';
import { activityRailBounds, sidebarBounds, type Preferences } from '../shared/desktop.js';

/** Keep the native resize limits and restored window bounds in sync. */
export const windowMinimum = { minWidth: 480, minHeight: 540 };

const defaults: Preferences = {
  theme: 'system',
  sidebarCollapsed: false,
  sidebarWidth: sidebarBounds.defaultWidth,
  activityRailWidth: activityRailBounds.defaultWidth,
  notifications: true,
  globalShortcut: true,
  openAtLogin: false,
  confirmQuit: true,
};

function clampWidth(value: unknown, bounds: { min: number; max: number }): number | undefined {
  if (typeof value !== 'number' || !Number.isFinite(value)) return undefined;
  return Math.min(bounds.max, Math.max(bounds.min, Math.round(value)));
}

function preferencePatch(value: unknown): Partial<Preferences> {
  if (!value || typeof value !== 'object') return {};
  const patch = value as Partial<Preferences>;
  const result: Partial<Preferences> = {};
  if (patch.theme === 'system' || patch.theme === 'light' || patch.theme === 'dark') result.theme = patch.theme;
  for (const key of ['sidebarCollapsed', 'notifications', 'globalShortcut', 'openAtLogin', 'confirmQuit'] as const) {
    if (typeof patch[key] === 'boolean') result[key] = patch[key];
  }
  const sidebarWidth = clampWidth(patch.sidebarWidth, sidebarBounds);
  if (sidebarWidth !== undefined) result.sidebarWidth = sidebarWidth;
  const activityRailWidth = clampWidth(patch.activityRailWidth, activityRailBounds);
  if (activityRailWidth !== undefined) result.activityRailWidth = activityRailWidth;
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
          b.width >= windowMinimum.minWidth && b.height >= windowMinimum.minHeight && b.width <= 10000 && b.height <= 10000) this.bounds = b;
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
