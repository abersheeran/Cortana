import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: './e2e',
  workers: 1,
  retries: 0,
  timeout: 60_000,
  use: { headless: true },
  expect: { timeout: 7000 },
  outputDir: 'test-results/artifacts',
  reporter: 'list',
});
