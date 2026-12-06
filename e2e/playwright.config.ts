import { defineConfig, devices } from '@playwright/test'

const lagunBin = process.env.LAGUN_BIN ?? './target/release/lagun'
const profileFile = process.env.LLVM_PROFILE_FILE

export default defineConfig({
  testDir: './tests',
  timeout: 30_000,
  retries: 0,
  workers: 1,
  use: {
    baseURL: 'http://127.0.0.1:8080',
    headless: true,
    screenshot: 'only-on-failure',
    video: 'retain-on-failure',
  },
  projects: [
    {
      name: 'chromium',
      use: { ...devices['Desktop Chrome'] },
    },
    {
      name: 'firefox-motion',
      testMatch: /motion\.spec\.ts/,
      use: { ...devices['Desktop Firefox'] },
    },
  ],
  webServer: {
    command: `${lagunBin} serve --port 8080 --no-open`,
    port: 8080,
    reuseExistingServer: true,
    cwd: '..',
    env: {
      NODE_OPTIONS: '--no-warnings',
      LAGUN_DB: 'e2e/.lagun-e2e.db',
      LAGUN_DISABLE_KEYRING: '1',
      ...(profileFile ? { LLVM_PROFILE_FILE: profileFile } : {}),
    },
  },
})
