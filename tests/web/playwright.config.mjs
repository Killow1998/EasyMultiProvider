import { defineConfig } from '@playwright/test';
import { statSync } from 'node:fs';

const requireModules = process.env.EMP_WEB_REQUIRE_MODULES === '1';
if (requireModules) {
  for (const name of ['EMP_E2E_AERO_PACKAGE', 'EMP_E2E_AERO_API3_PACKAGE']) {
    const path = process.env[name];
    if (!path || !statSync(path, {throwIfNoEntry:false})?.isFile()) {
      throw new Error(`Required Aero package missing: ${name}=${path ?? ''}`);
    }
  }
}

export default defineConfig({
  testDir: '.',
  testMatch: '*.spec.mjs',
  fullyParallel: false,
  workers: 1,
  retries: 0,
  forbidOnly: Boolean(process.env.CI),
  timeout: 120_000,
  expect: { timeout: 15_000 },
  outputDir: 'test-results',
  reporter: [['list'], ['html', { open: 'never' }], ...(requireModules ? [['./required-modules-reporter.mjs']] : [])],
  use: {
    headless: true,
    viewport: { width: 1280, height: 900 },
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
    actionTimeout: 15_000,
    navigationTimeout: 30_000,
  },
  projects: [{ name: 'chromium', use: { browserName: 'chromium' } }],
});
