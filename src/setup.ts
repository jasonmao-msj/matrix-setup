import { invoke } from "@tauri-apps/api/core";

export type ComponentId = "ccswitch" | "orca" | "codex" | "claude" | "agy";
export type CliComponentId = "codex" | "claude" | "agy";
export type BundleMode = "offline" | "thin";

export type StepStatus =
  | "pending"
  | "downloading"
  | "installing"
  | "healing"
  | "verifying"
  | "ready"
  | "skipped"
  | "failed";

export interface ComponentRow {
  id: ComponentId;
  title: string;
  kind: "desktop" | "cli";
  status: StepStatus;
  installed?: boolean;
  version: string | null;
  selectedModel: string | null;
  progressPercent?: number | null;
  installPath?: string | null;
  detail: string;
}

export interface UpdateInfo {
  currentVersion: string;
  latestVersion: string;
  hasUpdate: boolean;
  publishedAt: string | null;
  fileSize: number | null;
  installNote: string | null;
  source: string;
}

export interface SetupSnapshot {
  appVersion?: string;
  updateInfo?: UpdateInfo | null;
  connected: boolean;
  accountEmail: string | null;
  maskedKey: string | null;
  planReady: boolean;
  authorizedAgentCount: number;
  target: string;
  bundleMode: BundleMode;
  installOrca: boolean;
  installDir?: string | null;
  stubBundle: boolean;
  running: boolean;
  hasFailure: boolean;
  logFilePath: string | null;
  startedAt: number;
  elapsedMs: number;
  rows: ComponentRow[];
  events: string[];
}

export interface EmailLoginInput {
  email: string;
  password: string;
  totpCode?: string | null;
}

export interface LoginErrorPayload {
  code: string;
  message: string;
  actionPath?: string | null;
}

export type WebsitePath =
  | "home"
  | "login"
  | "register"
  | "forgot"
  | "console"
  | "/console/center"
  | "/console/wallet";

export interface FeedbackInput {
  platform: string | null;
  categories: string[];
  description: string;
  apiKeyOverride?: string | null;
}

export interface FeedbackReceipt {
  id: string;
}

export const api = {
  snapshot: () => invoke<SetupSnapshot>("setup_snapshot"),
  loginEmail: (request: EmailLoginInput) =>
    invoke<SetupSnapshot>("setup_login_email", { request }),
  openWebsite: (path?: WebsitePath | string) =>
    invoke<void>("setup_open_website", { path: path ?? "home" }),
  connectKey: (apiKey: string) => invoke<SetupSnapshot>("setup_connect_key", { apiKey }),
  disconnectKey: () => invoke<SetupSnapshot>("setup_disconnect_key"),
  startInstall: () => invoke<SetupSnapshot>("setup_start_install"),
  openApp: (app: "orca" | "ccswitch") => invoke<void>("setup_open_app", { app }),
  submitFeedback: (request: FeedbackInput) =>
    invoke<FeedbackReceipt>("setup_submit_feedback", { request }),
  restoreConfigs: () => invoke<SetupSnapshot>("setup_restore_configs"),
  setInstallOrca: (enabled: boolean) =>
    invoke<SetupSnapshot>("setup_set_install_orca", { enabled }),
  checkUpdate: (force = false) =>
    invoke<UpdateInfo | null>("setup_check_update", { force }),
  openUpdateDownload: () => invoke<void>("setup_open_update_download"),
  uninstallCli: (component: CliComponentId) =>
    invoke<SetupSnapshot>("setup_uninstall_cli", { component }),
};



export function parseLoginError(err: unknown): LoginErrorPayload {
  if (err && typeof err === "object") {
    const record = err as Record<string, unknown>;
    if (typeof record.message === "string") {
      return {
        code: typeof record.code === "string" ? record.code : "OTHER",
        message: record.message,
        actionPath: typeof record.actionPath === "string" ? record.actionPath : null,
      };
    }
  }
  return {
    code: "OTHER",
    message: formatError(err),
    actionPath: null,
  };
}

export function formatError(err: unknown): string {
  if (typeof err === "string") return err;
  if (err && typeof err === "object" && "message" in err && typeof err.message === "string") {
    return err.message;
  }
  if (err instanceof Error) return err.message;
  return String(err);
}
