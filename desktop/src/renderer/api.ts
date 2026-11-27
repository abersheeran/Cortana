import type { DesktopApi, DesktopBridge } from '../shared/desktop.js';
import { unwrapReply } from '../shared/protocol.js';

declare global {
  interface Window { cortana: DesktopBridge }
}

export const api: DesktopApi = {
  ...window.cortana,
  request: async (method, ...args) => unwrapReply(await window.cortana.request(method, ...args)),
};

// The chat consumes file drops. Elsewhere in the window they must not open a new document.
for (const name of ['dragover', 'drop']) {
  window.addEventListener(name, (event) => {
    const types = (event as DragEvent).dataTransfer?.types;
    if (types?.includes('Files') || types?.includes('text/uri-list')) event.preventDefault();
  });
}
