import { existsSync } from "node:fs";
import { defineConfig } from "@playwright/test";

const useSystemChrome =
  !process.env.CI && existsSync("/Applications/Google Chrome.app");

export default defineConfig({
  testDir: "./tests/ui",
  timeout: 20_000,
  fullyParallel: true,
  use: {
    baseURL: "http://127.0.0.1:4173",
    headless: true,
    ...(useSystemChrome ? { channel: "chrome" } : {}),
  },
  webServer: {
    command: "npm run preview -- --host 127.0.0.1 --port 4173 --strictPort",
    url: "http://127.0.0.1:4173",
    reuseExistingServer: !process.env.CI,
    timeout: 20_000,
  },
});
