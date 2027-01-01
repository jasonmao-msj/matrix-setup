import { invoke } from "@tauri-apps/api/core";

export type ComponentId = "ccswitch" | "orca" | "codex" | "claude" | "agy" | "grok";
export type CliComponentId = "codex" | "claude" | "agy" | "grok";
export type CliConfigMode = "tokenMatrix" | "original" | "external";
export type BundleMode = "offline" | "thin";
export type OrcaWalletPluginUiStatus = "none" | "pending" | "activating" | "ready";

export interface CliProviderOption {
  id: string;
  name: string;
  isCurrent: boolean;
  isTokenMatrix: boolean;
  isOriginal: boolean;
}

export type StepStatus =
  | "pending"
  | "downloading"
  | "installing"
  | "healing"
  | "verifying"
  | "ready"
  | "skipped"
  | "failed";

export interface ModelProbeResult {
  model: string;
  tier: string;
  ok: boolean;
  elapsedMs: number;
  error: string | null;
}

export interface ComponentRow {
  id: ComponentId;
  title: string;
  kind: "desktop" | "cli";
  status: StepStatus;
  installed?: boolean;
  installedVersion?: string | null;
  needsUpgrade?: boolean;
  upgradeReason?: string | null;
  hasOriginalConfig?: boolean;
  configMode?: CliConfigMode | null;
  activeProviderId?: string | null;
  activeProviderName?: string | null;
  providers?: CliProviderOption[];
  version: string | null;
  selectedModel: string | null;
  progressPercent?: number | null;
  installPath?: string | null;
  detail: string;
  modelProbes?: ModelProbeResult[];
}

export interface UpdateInfo {
  currentVersion: string;
  latestVersion: string;
  hasUpdate: boolean;
  publishedAt: string | null;
  fileSize: number | null;
  installNote: string | null;
  source: string;
  sha256?: string | null;
}

export type UpdatePhase =
  | "idle"
  | "downloading"
  | "verifying"
  | "readyToRestart"
  | "applying"
  | "failed";

export interface UpdateDownloadState {
  phase: UpdatePhase;
  targetVersion: string | null;
  downloadedBytes: number;
  totalBytes: number | null;
  percent: number | null;
  speedBytesPerSec: number | null;
  sourceLabel: string | null;
  canApplyInPlace: boolean;
  inPlaceBlockReason: string | null;
  error: string | null;
}

export type ReconcileStatus =
  | "pendingConfirm"
  | "running"
  | "completed"
  | "deferred"
  | "needsAttention";

export interface PostUpgradeNotice {
  fromVersion: string;
  toVersion: string;
  title: string;
  summary: string;
  items: string[];
  reconcileStatus: ReconcileStatus;
  deferredReason: string | null;
  pendingComponents: string[];
}

export interface ApplyUpdateResponse {
  exiting: boolean;
  message: string | null;
}

export interface InstallerRepairOption {
  id: string;
  label: string;
  description: string;
  symptomPrompt: string;
}

export interface InstallerRepairComponentPreset {
  id: string;
  label: string;
  issues: InstallerRepairOption[];
}

export interface InstallerRepairConfig {
  version: number;
  updatedAt: string | null;
  skillMarkdown: string;
  components: InstallerRepairComponentPreset[];
}

export interface RepairImageAttachment {
  name: string;
  mimeType: string;
  dataBase64: string;
}

export interface AiRepairRequest {
  component: string;
  issueIds: string[];
  customDescription: string;
  images: RepairImageAttachment[];
}

export type AiRepairPhase =
  | "idle"
  | "preparing"
  | "running"
  | "waitingUser"
  | "verifying"
  | "succeeded"
  | "failed"
  | "cancelled";

export type RepairStepKind = "read" | "write" | "verify" | "user";

export interface RepairStep {
  id: number;
  kind: RepairStepKind;
  text: string;
  detail: string | null;
  timestampMs: number;
}

export interface RepairQuestionOption {
  id: string;
  label: string;
  recommended: boolean;
  danger: boolean;
}

export interface RepairPendingQuestion {
  id: string;
  question: string;
  options: RepairQuestionOption[];
  allowFreeText: boolean;
}

export interface RepairReplyRequest {
  optionId?: string | null;
  optionLabel?: string | null;
  text?: string;
  images?: RepairImageAttachment[];
}

export interface RepairNoteRequest {
  text: string;
  images?: RepairImageAttachment[];
  reorient?: boolean;
}

export interface AiRepairResult {
  ok: boolean;
  component: string;
  engine: string | null;
  rounds: number;
  elapsedMs: number;
  summary: string;
  error: string | null;
  touchedFiles?: string[];
}

export interface AiRepairState {
  running: boolean;
  phase: AiRepairPhase;
  component: string | null;
  engine: string | null;
  round: number;
  maxRounds: number;
  startedAt: number;
  elapsedMs: number;
  message: string;
  steps: RepairStep[];
  touchedFiles: string[];
  pendingQuestion: RepairPendingQuestion | null;
  hasPendingNote: boolean;
  lastResult: AiRepairResult | null;
}

export interface SetupSnapshot {
  appVersion?: string;
  updateInfo?: UpdateInfo | null;
  updateState?: UpdateDownloadState | null;
  postUpgradeNotice?: PostUpgradeNotice | null;
  connected: boolean;
  accountEmail: string | null;
  accountNickname?: string | null;
  maskedKey: string | null;
  planReady: boolean;
  needsRecharge?: boolean;
  rechargeNotice?: string | null;
  rechargeActionPath?: string | null;
  authorizedAgentCount: number;
  target: string;
  bundleMode: BundleMode;
  installOrca: boolean;
  hasInstalled?: boolean;
  orcaWalletPluginStatus?: OrcaWalletPluginUiStatus;
  aiRepair?: AiRepairState | null;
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

export const FALLBACK_REPAIR_COMPONENTS: InstallerRepairComponentPreset[] = [
  {
    id: "claude",
    label: "Claude Code",
    issues: [
      {
        id: "claude-model-list",
        label: "模型列表不对 / 用不了 Opus",
        description: "切换 /model 时只看到单个模型，或 Opus/Sonnet/Haiku 档位混乱",
        symptomPrompt: "",
      },
      {
        id: "claude-connect-fail",
        label: "发消息报错 / 无法连接",
        description: "提示 401/403、找不到模型、代理报错或请求超时",
        symptomPrompt: "",
      },
      {
        id: "claude-not-found",
        label: "找不到 claude 命令或版本过旧",
        description: "Orca 或终端里提示未安装或调用了旧版 claude",
        symptomPrompt: "",
      },
    ],
  },
  {
    id: "codex",
    label: "Codex CLI",
    issues: [
      {
        id: "codex-model-missing",
        label: "看不到最新 GPT 模型",
        description: "Orca 或 Codex 中缺少旗舰/日常模型选项",
        symptomPrompt: "",
      },
      {
        id: "codex-auth-401",
        label: "提示 401 / 要求登录 ChatGPT",
        description: "被旧 ChatGPT OAuth 凭据或 keyring 覆盖导致鉴权失败",
        symptomPrompt: "",
      },
      {
        id: "codex-imagegen-auth",
        label: "生图报错 / 提示缺少 OPENAI_API_KEY",
        description: "Codex 或 Orca 内置生图提示拒绝当前密钥或缺少 OPENAI_API_KEY",
        symptomPrompt: "",
      },
      {
        id: "codex-start-fail",
        label: "启动报错 / 缺少运行库",
        description: "执行 codex 闪退或提示缺少伴随文件",
        symptomPrompt: "",
      },
    ],
  },
  {
    id: "agy",
    label: "Antigravity CLI",
    issues: [
      {
        id: "agy-connect-fail",
        label: "Gemini 模型无法连接或鉴权失败",
        description: "gateway 配置失效或被 modelProvider 覆盖",
        symptomPrompt: "",
      },
      {
        id: "agy-mcp-broken",
        label: "提示 MCP 工具 Schema 报错",
        description: "第三方 mcp_config.json 导致无法正常对话",
        symptomPrompt: "",
      },
    ],
  },
  {
    id: "grok",
    label: "Grok Build",
    issues: [
      {
        id: "grok-connect-fail",
        label: "Grok 对话报错 / 提示未登录",
        description: "提示未登录、无法连接或配置异常",
        symptomPrompt: "",
      },
      {
        id: "grok-model-missing",
        label: "看不到最新 Grok 模型 / 报 unknown model id",
        description: "Grok CLI 或 Orca 中找不到 grok-4.7 等最新模型",
        symptomPrompt: "",
      },
      {
        id: "grok-not-found",
        label: "找不到 grok 命令或启动报错",
        description: "Orca 或终端里提示未安装 grok 或命中旧版",
        symptomPrompt: "",
      },
    ],
  },
  {
    id: "orca",
    label: "Orca",
    issues: [
      {
        id: "orca-cli-missing",
        label: "Orca 里识别不到已装工具",
        description: "打开 Orca 后提示未检测到 Codex / Claude Code / Antigravity",
        symptomPrompt: "",
      },
      {
        id: "orca-launch-fail",
        label: "Orca 打不开或版本异常",
        description: "点击打开 Orca 无响应、闪退或仍是旧版",
        symptomPrompt: "",
      },
    ],
  },
  {
    id: "ccswitch",
    label: "CC Switch",
    issues: [
      {
        id: "ccswitch-proxy-residue",
        label: "本地代理残留 (PROXY_MANAGED)",
        description: "关闭 CC Switch 后客户端仍指向本地代理导致断网",
        symptomPrompt: "",
      },
      {
        id: "ccswitch-not-selected",
        label: "CC Switch 里未选中 Token Matrix",
        description: "供应商列表看不到 Token Matrix 或未激活",
        symptomPrompt: "",
      },
    ],
  },
  {
    id: "general",
    label: "通用环境",
    issues: [
      {
        id: "general-network-proxy",
        label: "网络 / 系统代理导致全部连不上",
        description: "本机代理环境变量或失效代理影响连接 Token Matrix",
        symptomPrompt: "",
      },
      {
        id: "general-full-check",
        label: "一键全面体检并修复",
        description: "不确定具体原因，全面排查 PATH、配置残留与三端连通性",
        symptomPrompt: "",
      },
    ],
  },
];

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

export const WALLET_RECHARGE_PATH = "/console/wallet?from=installer" as const;
export const SUBSCRIPTION_PATH = "/console/subscription" as const;
export const SUBSCRIPTION_INSTALLER_PATH = "/console/subscription?from=installer" as const;

export type WebsitePath =
  | "home"
  | "login"
  | "register"
  | "forgot"
  | "console"
  | "/console"
  | "/console/center"
  | "/console/wallet"
  | typeof WALLET_RECHARGE_PATH
  | typeof SUBSCRIPTION_PATH
  | typeof SUBSCRIPTION_INSTALLER_PATH;

const ALLOWED_INSTALLER_ACTION_PATHS = new Set<WebsitePath>([
  "/console",
  "/console/center",
  "/console/wallet",
  WALLET_RECHARGE_PATH,
  SUBSCRIPTION_PATH,
  SUBSCRIPTION_INSTALLER_PATH,
]);

export function sanitizeInstallerActionPath(
  path: string | null | undefined
): WebsitePath | null {
  if (!path) return null;
  const trimmed = path.trim();
  if (!ALLOWED_INSTALLER_ACTION_PATHS.has(trimmed as WebsitePath)) return null;
  return trimmed as WebsitePath;
}

export function isSubscriptionActionPath(path: string | null | undefined): boolean {
  if (!path) return false;
  const trimmed = path.trim();
  return trimmed === SUBSCRIPTION_PATH || trimmed === SUBSCRIPTION_INSTALLER_PATH;
}

export interface FeedbackImageAttachment {
  name: string;
  mimeType: string;
  dataBase64: string;
}

export interface FeedbackInput {
  platform: string | null;
  categories: string[];
  description: string;
  images?: FeedbackImageAttachment[];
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
  recheckBalance: () => invoke<SetupSnapshot>("setup_recheck_balance"),
  connectKey: (apiKey: string) => invoke<SetupSnapshot>("setup_connect_key", { apiKey }),
  disconnectKey: () => invoke<SetupSnapshot>("setup_disconnect_key"),
  startInstall: () => invoke<SetupSnapshot>("setup_start_install"),
  openApp: (app: "orca" | "ccswitch") => invoke<void>("setup_open_app", { app }),
  submitFeedback: (request: FeedbackInput) =>
    invoke<FeedbackReceipt>("setup_submit_feedback", { request }),
  submitLoginFeedback: (login: EmailLoginInput, request: FeedbackInput) =>
    invoke<FeedbackReceipt>("setup_submit_login_feedback", { login, request }),
  restoreConfigs: () => invoke<SetupSnapshot>("setup_restore_configs"),
  getRepairConfig: () => invoke<InstallerRepairConfig>("setup_get_repair_config"),
  runAiRepair: (request: AiRepairRequest) =>
    invoke<AiRepairResult>("setup_run_ai_repair", { request }),
  startAiRepair: (request: AiRepairRequest) =>
    invoke<SetupSnapshot>("setup_start_ai_repair", { request }),
  replyAiRepair: (request: RepairReplyRequest) =>
    invoke<SetupSnapshot>("setup_reply_ai_repair", { request }),
  noteAiRepair: (request: RepairNoteRequest) =>
    invoke<SetupSnapshot>("setup_note_ai_repair", { request }),
  reorientAiRepair: () => invoke<SetupSnapshot>("setup_reorient_ai_repair"),
  cancelAiRepair: () => invoke<SetupSnapshot>("setup_cancel_ai_repair"),
  checkUpdate: (force = false) =>
    invoke<UpdateInfo | null>("setup_check_update", { force }),
  openUpdateDownload: () => invoke<void>("setup_open_update_download"),
  startUpdateDownload: () => invoke<SetupSnapshot>("setup_start_update_download"),
  cancelUpdateDownload: () => invoke<SetupSnapshot>("setup_cancel_update_download"),
  applyUpdateAndRestart: () =>
    invoke<ApplyUpdateResponse>("setup_apply_update_and_restart"),
  applyDeferredReconcile: () => invoke<SetupSnapshot>("setup_apply_deferred_reconcile"),
  dismissPostUpgradeNotice: () =>
    invoke<SetupSnapshot>("setup_dismiss_post_upgrade_notice"),
  switchCliConfig: (component: CliComponentId, providerId?: string | null) =>
    invoke<SetupSnapshot>("setup_switch_cli_config", {
      component,
      providerId: providerId ?? null,
    }),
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

export const SUBSCRIPTION_QUOTA_LIMIT_MESSAGE =
  "当前订阅配额或时段窗口已触顶，请等待自动恢复，或前往官网工作台开启模型钱包超额使用" as const;

export function isSubscriptionQuotaErrorText(msg: string): boolean {
  if (!msg) return false;
  const lower = msg.toLowerCase();
  if (
    lower.includes("subscription_quota") ||
    lower.includes("subscription_limit") ||
    lower.includes("subscription_window") ||
    lower.includes("subscription_cap") ||
    lower.includes("subscription_exhausted") ||
    lower.includes("subscription_period") ||
    lower.includes("cap_reached") ||
    lower.includes("quota_reached") ||
    lower.includes("quota_renew") ||
    lower.includes("family_cap") ||
    lower.includes("period_quota") ||
    lower.includes("window_5h") ||
    lower.includes("window_1d") ||
    lower.includes("window_7d") ||
    lower.includes("fallback_to_payg") ||
    msg.includes("订阅配额") ||
    msg.includes("订阅额度") ||
    msg.includes("订阅周期") ||
    msg.includes("订阅窗口") ||
    msg.includes("订阅封顶") ||
    msg.includes("订阅限额") ||
    msg.includes("时段窗口") ||
    msg.includes("窗口额度") ||
    msg.includes("系列封顶") ||
    msg.includes("超额使用") ||
    msg.includes("本周期的额度") ||
    msg.includes("本周期额度") ||
    msg.includes("周期额度") ||
    msg.includes("额度已触顶") ||
    msg.includes("配额已触顶") ||
    msg.includes("配额已用完") ||
    msg.includes("配额触顶")
  ) {
    return true;
  }
  if (msg.includes("内的") && msg.includes("额度已用完")) {
    return true;
  }
  if (
    msg.includes("订阅") &&
    (msg.includes("已用完") ||
      msg.includes("已耗尽") ||
      msg.includes("触顶") ||
      msg.includes("上限") ||
      msg.includes("限额"))
  ) {
    return true;
  }
  return false;
}

export function isQuotaErrorText(msg: string): boolean {
  if (!msg) return false;
  if (isSubscriptionQuotaErrorText(msg)) return false;
  const lower = msg.toLowerCase();
  return (
    lower.includes("insufficient_quota") ||
    lower.includes("insufficient_balance") ||
    lower.includes("insufficient balance") ||
    lower.includes("payg_empty") ||
    lower.includes("payment required") ||
    msg.includes("模型钱包余额不足") ||
    msg.includes("余额不足") ||
    msg.includes("余额已用完") ||
    msg.includes("余额已耗尽") ||
    msg.includes("充值满") ||
    msg.includes("额度不足") ||
    msg.includes("额度已用完") ||
    msg.includes("额度已耗尽")
  );
}

export function formatError(err: unknown): string {
  if (typeof err === "string") return err;
  if (err && typeof err === "object" && "message" in err && typeof err.message === "string") {
    return err.message;
  }
  if (err instanceof Error) return err.message;
  return String(err);
}

