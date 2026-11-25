import react from '@vitejs/plugin-react';
import { defineConfig } from 'vitest/config';

export default defineConfig({
  base: './',
  plugins: [react()],
  build: { outDir: 'dist/renderer' },
  test: { include: ['tests/**/*.test.ts'] },
});
