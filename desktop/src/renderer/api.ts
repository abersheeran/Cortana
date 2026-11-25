import type { DesktopApi } from '../shared/desktop.js';

declare global {
  interface Window { cortana: DesktopApi }
}

export const api = window.cortana;
