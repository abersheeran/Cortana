import type { DesktopBridge, DesktopUpdate } from './shared/desktop.js';

const { contextBridge, ipcRenderer, webUtils }: typeof import('electron') = require('electron');
if (!process.sandboxed || !process.contextIsolated) {
  throw new Error('Cortana’s preload requires a sandboxed, isolated context.');
}
const api: DesktopBridge = {
  snapshot: () => ipcRenderer.invoke('desktop:snapshot'),
  subscribe(listener) {
    const handler = (_event: Electron.IpcRendererEvent, update: DesktopUpdate) => listener(update);
    ipcRenderer.on('desktop:update', handler);
    return () => ipcRenderer.removeListener('desktop:update', handler);
  },
  request: (method, ...[params]) => ipcRenderer.invoke('desktop:request', method, params),
  restart: () => ipcRenderer.invoke('desktop:restart'),
  logs: () => ipcRenderer.invoke('desktop:logs'),
  preferences: (patch) => ipcRenderer.invoke('desktop:preferences', patch),
  memoryList: (query) => ipcRenderer.invoke('desktop:memory-list', query),
  memoryRead: (path) => ipcRenderer.invoke('desktop:memory-read', path),
  pathForFile: (file) => webUtils.getPathForFile(file),
  pickFiles: () => ipcRenderer.invoke('desktop:pick-files'),
  inspectFiles: (paths) => ipcRenderer.invoke('desktop:inspect-files', paths),
  attachmentPreview: (path) => ipcRenderer.invoke('desktop:attachment-preview', path),
  revealAttachment: (path) => ipcRenderer.invoke('desktop:reveal-attachment', path),
  reveal: (item) => ipcRenderer.invoke('desktop:reveal', item),
  openConfig: () => ipcRenderer.invoke('desktop:open-config'),
  openExternal: (url) => ipcRenderer.invoke('desktop:open-external', url),
  copy: (text) => ipcRenderer.invoke('desktop:copy', text),
};
contextBridge.exposeInMainWorld('cortana', api);
