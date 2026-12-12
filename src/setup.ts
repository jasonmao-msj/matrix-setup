import { invoke } from "@tauri-apps/api/core";

export type ComponentId = "ccswitch" | "orca" | "codex" | "claude" | "agy";
export type StepStatus = "pending" | "installing" | "healing" | "verifying" | "ready" | "failed";

export interface ComponentRow {
  id: ComponentId;
  title: string;
  kind: "desktop" | "cli";
  status: StepStatus;
  version: string | null;
  detail: string;
}

export interface SetupSnapshot {
  connected: boolean;
  maskedKey: string | null;
  target: string;
  stubBundle: boolean;
  running: boolean;
  startedAt: number;
  elapsedMs: number;
  rows: ComponentRow[];
  events: string[];
}

export const api = {
  snapshot: () => invoke<SetupSnapshot>("setup_snapshot"),
  connectKey: (apiKey: string) => invoke<SetupSnapshot>("setup_connect_key", { apiKey }),
  disconnectKey: () => invoke<SetupSnapshot>("setup_disconnect_key"),
  startInstall: () => invoke<SetupSnapshot>("setup_start_install"),
  openApp: (app: "orca" | "ccswitch") => invoke<void>("setup_open_app", { app }),
};

export function formatError(err: unknown): string {
  if (typeof err === "string") return err;
  if (err && typeof err === "object" && "message" in err) {
    return String((err as { message: unknown }).message);
  }
  return "操作未完成，请查看诊断日志或重试";
}
