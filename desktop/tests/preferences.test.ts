import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { expect, it } from 'vitest';
import { PreferenceStore } from '../src/main/preferences';
import { resolveRailWidths } from '../src/shared/desktop';

it('persists sidebar collapse and clamped sidebar and activity rail widths across reloads', () => {
  const directory = mkdtempSync(join(tmpdir(), 'cortana-preferences-'));
  try {
    const path = join(directory, 'preferences.json');
    const bounds = { x: 30, y: 40, width: 1120, height: 760 };
    writeFileSync(path, JSON.stringify({ bounds, preferences: {
      sidebarCollapsed: true, sidebarWidth: 500, activityRailWidth: 120,
      theme: 'dark', notifications: false, globalShortcut: 'invalid', confirmQuit: false,
    } }));

    const store = new PreferenceStore(path);
    expect(store.values).toEqual({
      theme: 'dark',
      sidebarCollapsed: true,
      sidebarWidth: 320,
      activityRailWidth: 268,
      notifications: false,
      globalShortcut: true,
      openAtLogin: false,
      confirmQuit: false,
    });
    expect(store.bounds).toEqual(bounds);
    const preferences = store.update({
      sidebarCollapsed: false, sidebarWidth: 248, activityRailWidth: 364, theme: 'light', openAtLogin: true,
    });
    expect(preferences).toEqual({
      theme: 'light',
      sidebarCollapsed: false,
      sidebarWidth: 248,
      activityRailWidth: 364,
      notifications: false,
      globalShortcut: true,
      openAtLogin: true,
      confirmQuit: false,
    });
    expect(JSON.parse(readFileSync(path, 'utf8'))).toEqual({ preferences, bounds });
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

it('restores the narrowest supported window without accepting smaller saved bounds', () => {
  const directory = mkdtempSync(join(tmpdir(), 'cortana-compact-'));
  try {
    const path = join(directory, 'preferences.json');
    const bounds = { x: 30, y: 40, width: 480, height: 540 };
    new PreferenceStore(path).remember(bounds);
    expect(new PreferenceStore(path).bounds).toEqual(bounds);
    new PreferenceStore(path).remember({ ...bounds, width: 479 });
    expect(new PreferenceStore(path).bounds).toBeUndefined();
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

it('clamps effective dual-rail widths to protect center conversation width without mutating saved widths', () => {
  // Wide 1280px window fits max left (320) + max right (460) + 500px center (>= 420px).
  expect(resolveRailWidths(1280, true, true, 320, 460)).toEqual({
    sidebarWidth: 320,
    activityRailWidth: 460,
    maxSidebarWidth: 320,
    maxActivityRailWidth: 460,
  });
  // Shrinking to 1080px leaves a 660px rail budget (1080 - 420), clamping both while respecting min bounds.
  const shrunk = resolveRailWidths(1080, true, true, 320, 460);
  expect(shrunk.sidebarWidth + shrunk.activityRailWidth).toBe(660);
  expect(shrunk.sidebarWidth).toBeGreaterThanOrEqual(184);
  expect(shrunk.activityRailWidth).toBeGreaterThanOrEqual(268);
  // Widening back to 1280px restores the exact saved preferences.
  expect(resolveRailWidths(1280, true, true, 320, 460)).toMatchObject({
    sidebarWidth: 320,
    activityRailWidth: 460,
  });
});
