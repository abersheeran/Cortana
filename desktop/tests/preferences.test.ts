import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { expect, it } from 'vitest';
import { PreferenceStore } from '../src/main/preferences';

it('reads legacy preferences and filters out sidebarCollapsed on load and update', () => {
  const directory = mkdtempSync(join(tmpdir(), 'cortana-preferences-'));
  try {
    const path = join(directory, 'preferences.json');
    const bounds = { x: 30, y: 40, width: 1120, height: 760 };
    writeFileSync(path, JSON.stringify({ bounds, preferences: {
      sidebarCollapsed: true, theme: 'dark', notifications: false, globalShortcut: 'invalid', confirmQuit: false,
    } }));

    const store = new PreferenceStore(path);
    expect(store.values).toEqual({ theme: 'dark', notifications: false, globalShortcut: true, openAtLogin: false, confirmQuit: false });
    expect(store.bounds).toEqual(bounds);
    const preferences = store.update({ sidebarCollapsed: false, theme: 'light', openAtLogin: true });
    expect(preferences).toEqual({ theme: 'light', notifications: false, globalShortcut: true, openAtLogin: true, confirmQuit: false });
    expect(JSON.parse(readFileSync(path, 'utf8'))).toEqual({ preferences, bounds });
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});
