<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, reactive, ref, watch } from "vue";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import BrandLogo from "./BrandLogo.vue";
import PlatformMark from "./PlatformMark.vue";
import {
  buildRunningTickerMessages,
  formatRowStatusText,
  formatRowStatusTooltip,
  formatRowSubDetail,
} from "./statusCopy";
import {
  SUBSCRIPTION_INSTALLER_PATH,
  SUBSCRIPTION_QUOTA_LIMIT_MESSAGE,
  WALLET_RECHARGE_PATH,
  api,
  formatError,
  isQuotaErrorText,
  isSubscriptionActionPath,
  isSubscriptionQuotaErrorText,
  parseLoginError,
  sanitizeInstallerActionPath,
  type AiRepairPhase,
  type CliComponentId,
  type CliProviderOption,
  type ComponentId,
  type ComponentRow,
  type FeedbackImageAttachment,
  type InstallerRepairConfig,
  type OrcaWalletPluginUiStatus,
  type RepairImageAttachment,
  type RepairQuestionOption,
  type PostUpgradeNotice,
  type RepairStepKind,
  type SetupSnapshot,
  type StepStatus,
  type UpdateDownloadState,
  type UpdateInfo,
  type UpdatePhase,
  type WebsitePath,
} from "./setup";
import {
  MAX_FEEDBACK_IMAGES,
  MAX_FEEDBACK_TOTAL_IMAGE_BYTES,
  blobToBase64,
  extractClipboardImageFiles,
  planFeedbackImageSlots,
  prepareFeedbackImage,
  reorderItems,
} from "./feedback-images";

const DOCK_ORDER: ComponentId[] = ["codex", "claude", "agy", "grok", "ccswitch", "orca"];

const state = ref<SetupSnapshot | null>(null);
const emailInput = ref("");
const passwordInput = ref("");
const totpInput = ref("");
const needTotp = ref(false);
const showPassword = ref(false);
const busy = ref(false);

const errorText = ref("");
const errorActionPath = ref<string | null>(null);
const toastText = ref("");
let toastTimer: ReturnType<typeof setTimeout> | undefined;

interface LoginRechargePrompt {
  code: "NO_API_KEY" | "INSUFFICIENT_QUOTA" | "SUBSCRIPTION_QUOTA_LIMIT";
  feedbackAllowed: boolean;
  message: string;
  actionPath: WebsitePath;
  openedBrowser: boolean;
}

const loginRechargePrompt = ref<LoginRechargePrompt | null>(null);
const checkingRechargeReturn = ref(false);
const workspaceRechargeOpened = ref(false);
const resumeActionAfterRecharge = ref<"install" | "repair" | null>(null);
const awaitingRechargeFocus = ref(false);
let leftWindowForRecharge = false;
let openedRechargeAt = 0;
let lastAutoResumeAt = 0;

const updateInfo = ref<UpdateInfo | null>(null);
const updateDismissed = ref(false);
const updateChecking = ref(false);
const updateCheckFailed = ref(false);
const updateBrowserFallbackOpened = ref(false);
const updateActionBusy = ref(false);
const reconcileBusy = ref(false);

const showDetails = ref(false);
const showAccountMenu = ref(false);
const showLogs = ref(false);
interface LocalFeedbackImage {
  id: string;
  name: string;
  mimeType: "image/png" | "image/jpeg" | "image/webp";
  size: number;
  blob: Blob;
  previewUrl: string;
}

const showFeedback = ref(false);
const feedbackTotp = ref("");
const feedbackPlatform = ref("");
const feedbackCategories = ref<string[]>([]);
const feedbackDesc = ref("");
const feedbackImages = ref<LocalFeedbackImage[]>([]);
const feedbackImageNotice = ref("");
const feedbackDragOver = ref(false);
const draggingFeedbackImgIdx = ref<number | null>(null);
const dragOverFeedbackImgIdx = ref<number | null>(null);
const feedbackPreviewIndex = ref<number | null>(null);
const feedbackBusy = ref(false);
const feedbackReceiptId = ref("");
const feedbackError = ref("");
let feedbackImageSeq = 0;
let feedbackDraftVersion = 0;
const handledPasteEvents = new WeakSet<ClipboardEvent>();

const activeFeedbackPreviewImage = computed<LocalFeedbackImage | null>(() => {
  const idx = feedbackPreviewIndex.value;
  if (idx === null || idx < 0 || idx >= feedbackImages.value.length) return null;
  return feedbackImages.value[idx];
});
const copiedHint = ref("");
const confirmingRestore = ref(false);
const switchingCli = ref<CliComponentId | null>(null);
const walletReadyDismissed = ref(false);
let walletReadyFadeTimer: ReturnType<typeof setTimeout> | undefined;

// 水球弹跳状态与安装轮播心跳
const bouncingMap = reactive<Record<string, boolean>>({});
const bounceTimers = new Map<string, ReturnType<typeof setTimeout>>();
const prevStatuses = new Map<string, StepStatus>();
let welcomeBounced = false;
const tickerTick = ref(0);
let tickerTimer: ReturnType<typeof setInterval> | undefined;

interface LocalRepairImage extends RepairImageAttachment {
  previewUrl: string;
}

const MAX_REPAIR_IMAGES = 3;
const MAX_REPAIR_IMAGE_BYTES = 2 * 1024 * 1024;
const ALLOWED_IMAGE_MIMES = new Set(["image/png", "image/jpeg", "image/webp"]);

type RepairViewMode = "none" | "pick" | "live";

const SHORT_REPAIR_HINTS: Record<string, string[]> = {
  claude: ["找不到命令", "对话报错连不上", "旧配置没生效"],
  codex: ["找不到 codex", "发消息报错", "生图报错"],
  agy: ["登录不上", "连接超时", "找不到 agy"],
  grok: ["提示未登录", "看不到新模型", "找不到 grok"],
  ccswitch: ["看不到配置", "切换没生效", "打不开"],
  orca: ["打不开", "终端找不到 CLI"],
};

const TOOL_SHORT_TITLES: Record<string, string> = {
  codex: "Codex",
  claude: "Claude Code",
  agy: "Antigravity",
  grok: "Grok Build",
  ccswitch: "CC Switch",
  orca: "Orca",
};

const STEP_BADGE_LABELS: Record<RepairStepKind, string> = {
  read: "查看",
  write: "改动",
  verify: "验收",
  user: "补充",
};

const repairView = ref<RepairViewMode>("none");
const repairMinimized = ref(false);
const repairAuditOpen = ref(false);
const repairConfig = ref<InstallerRepairConfig | null>(null);
const repairConfigLoading = ref(false);
const repairComponent = ref<string>("claude");
const repairSelectedIssueId = ref<string | null>(null);
const repairCustomDesc = ref("");
const repairImages = ref<LocalRepairImage[]>([]);
const liveInputText = ref("");
const liveImages = ref<LocalRepairImage[]>([]);
const repairDragOver = ref(false);
const repairInputError = ref("");
const repairActionBusy = ref(false);
const repairPulseId = ref<string | null>(null);
let repairPulseTimer: ReturnType<typeof setTimeout> | undefined;
const repairClockNow = ref(Date.now());
let repairClockTimer: ReturnType<typeof setInterval> | undefined;

const repairFileInputRef = ref<HTMLInputElement | null>(null);
const liveFileInputRef = ref<HTMLInputElement | null>(null);
const composerTextareaRef = ref<HTMLTextAreaElement | null>(null);
const stepStreamRef = ref<HTMLDivElement | null>(null);
const logStreamRef = ref<HTMLDivElement | null>(null);

const emailInputRef = ref<HTMLInputElement | null>(null);
const totpInputRef = ref<HTMLInputElement | null>(null);

let pollTimer: ReturnType<typeof setTimeout> | undefined;


const categoryOptions = [
  { id: "下载与安装", label: "下载与安装" },
  { id: "客户端连接", label: "客户端连接" },
  { id: "密钥与权限", label: "账号与权限" },
  { id: "平台识别", label: "环境识别" },
  { id: "其他", label: "其他" },
];

const isLoggedIn = computed(() => Boolean(state.value?.connected));
const loginFeedbackAllowed = computed(
  () => !isLoggedIn.value && loginRechargePrompt.value?.feedbackAllowed === true
);
const feedbackNeedsCode = computed(() => loginFeedbackAllowed.value && needTotp.value);

const needsRecharge = computed(() => Boolean(state.value?.needsRecharge));

const currentAppVersion = computed(
  () => state.value?.appVersion || updateInfo.value?.currentVersion || ""
);

const updateAvailable = computed(() => Boolean(updateInfo.value?.hasUpdate));

const updateState = computed<UpdateDownloadState | null>(
  () => state.value?.updateState ?? null
);

const updatePhase = computed<UpdatePhase>(
  () => updateState.value?.phase ?? "idle"
);

const updateTargetVersion = computed(
  () => updateState.value?.targetVersion || updateInfo.value?.latestVersion || ""
);

const postUpgradeNotice = computed<PostUpgradeNotice | null>(
  () => state.value?.postUpgradeNotice ?? null
);

const postUpgradeTitle = computed(() => {
  const n = postUpgradeNotice.value;
  if (!n) return "";
  return n.title?.trim() || n.summary;
});

const postUpgradeDisplayItems = computed<string[]>(() => {
  const n = postUpgradeNotice.value;
  if (!n) return [];
  if (Array.isArray(n.items) && n.items.length > 0) {
    return n.items.map((item) => item.trim()).filter(Boolean);
  }
  if (n.deferredReason?.trim()) {
    return n.deferredReason
      .split(/[；;]/)
      .map((item) => item.trim())
      .filter(Boolean);
  }
  return [];
});

const isUpdateReconciling = computed(
  () =>
    postUpgradeNotice.value?.reconcileStatus === "running" ||
    reconcileBusy.value
);

const isAppUpdating = computed(
  () =>
    updatePhase.value === "downloading" ||
    updatePhase.value === "verifying" ||
    updatePhase.value === "applying"
);

const isInstallOrUpdateBusy = computed(
  () =>
    busy.value ||
    Boolean(state.value?.running) ||
    isUpdateReconciling.value ||
    isAppUpdating.value
);

const mainCtaBusyLabel = computed(() => {
  if (isUpdateReconciling.value || isAppUpdating.value) return "正在更新中…";
  if (busy.value || state.value?.running) return "正在安装中…";
  return "";
});

const showUpdateBanner = computed(() => {
  if (!updateAvailable.value) return false;
  if (updatePhase.value !== "idle") return true;
  return !updateDismissed.value;
});

const isTaskBusyForRestart = computed(
  () =>
    Boolean(state.value?.running) ||
    repairIsActive.value ||
    isUpdateReconciling.value
);

const isWindowsTarget = computed(() =>
  (state.value?.target ?? "").startsWith("windows-")
);

const isLinuxTarget = computed(() =>
  (state.value?.target ?? "").startsWith("linux-")
);

function formatBytesMb(bytes: number | null | undefined): string {
  if (!bytes || bytes <= 0) return "";
  if (bytes < 1024 * 1024) {
    return `${Math.max(1, Math.round(bytes / 1024))} KB`;
  }
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

const updateSizeLabel = computed(() =>
  formatBytesMb(updateState.value?.totalBytes ?? updateInfo.value?.fileSize)
);

const updatePercentValue = computed(() => {
  const p = updateState.value?.percent;
  if (typeof p === "number" && Number.isFinite(p)) {
    return Math.max(0, Math.min(100, Math.round(p)));
  }
  return 0;
});

const updateProgressMeta = computed(() => {
  const st = updateState.value;
  if (!st) return "";
  const parts: string[] = [];
  if (st.downloadedBytes > 0 && st.totalBytes && st.totalBytes > 0) {
    parts.push(`${formatBytesMb(st.downloadedBytes)} / ${formatBytesMb(st.totalBytes)}`);
  } else if (st.downloadedBytes > 0) {
    parts.push(formatBytesMb(st.downloadedBytes));
  }
  if (st.speedBytesPerSec && st.speedBytesPerSec > 0) {
    parts.push(`${formatBytesMb(st.speedBytesPerSec)}/s`);
  }
  if (st.sourceLabel) {
    parts.push(st.sourceLabel);
  }
  return parts.join(" · ");
});

const updateBrowserFallbackDesc = computed(() => {
  if (isWindowsTarget.value) {
    return "已在浏览器开始下载；运行新版安装器前请先退出当前窗口";
  }
  if (isLinuxTarget.value) {
    return "已在浏览器开始下载 .deb 安装包；请在终端执行 sudo apt install ./<安装包>.deb 完成升级，安装前请先退出当前窗口";
  }
  return "已在浏览器开始下载；安装替换新版前请先退出当前窗口";
});

const updateBrowserFallbackNote = computed(() => {
  const rawNote = updateInfo.value?.installNote?.trim() ?? "";
  if (isWindowsTarget.value) {
    const fallbackTip =
      "若安装向导提示无法卸载，先退出本窗口再改选“直接覆盖安装（不卸载旧版本）”即可。";
    return rawNote ? `${rawNote} ${fallbackTip}` : fallbackTip;
  }
  return rawNote;
});

const accountLabel = computed(() => {
  if (!state.value?.connected) return "";
  const nick = (state.value.accountNickname || "").trim();
  const email = (state.value.accountEmail || "").trim();
  if (nick && email && nick.toLowerCase() !== email.toLowerCase()) {
    return `${nick}（${email}）`;
  }
  return nick || email || "已登录";
});

const accountInitial = computed(() => {
  const nick = (state.value?.accountNickname || "").trim();
  const email = (state.value?.accountEmail || "").trim();
  const raw = nick || email || accountLabel.value.trim();
  return raw ? raw.charAt(0).toUpperCase() : "T";
});

const canSubmitLogin = computed(() => {
  if (busy.value || showFeedback.value) return false;
  if (!emailInput.value.trim() || !passwordInput.value) return false;
  if (needTotp.value && totpInput.value.trim().length < 6) return false;
  return true;
});

const orderedRows = computed<ComponentRow[]>(() => {
  const rows = state.value?.rows ?? [];
  const byId = new Map(rows.map((r) => [r.id, r]));
  const sorted: ComponentRow[] = [];
  for (const id of DOCK_ORDER) {
    const found = byId.get(id);
    if (found) sorted.push(found);
  }
  for (const r of rows) {
    if (!DOCK_ORDER.includes(r.id)) sorted.push(r);
  }
  return sorted;
});

const activeRows = computed(() =>
  orderedRows.value.filter((r) => r.status !== "skipped")
);

const installedCliRows = computed(() =>
  orderedRows.value.filter((r) => r.kind === "cli" && Boolean(r.installed))
);

const hasAnyOriginalConfig = computed(() =>
  orderedRows.value.some((r) => r.kind === "cli" && Boolean(r.hasOriginalConfig))
);

const failedRows = computed(() =>
  activeRows.value.filter((r) => r.status === "failed")
);

const failedCount = computed(() => failedRows.value.length);

const readyOrInstalledCount = computed(
  () =>
    activeRows.value.filter((r) => r.status === "ready" || Boolean(r.installed)).length
);

const missingRows = computed(() =>
  activeRows.value.filter((r) => r.status !== "ready" && !r.installed)
);

const upgradeRows = computed(() =>
  missingRows.value.filter((r) => Boolean(r.needsUpgrade))
);

const uninstalledRows = computed(() =>
  missingRows.value.filter((r) => !r.needsUpgrade)
);

const partialCtaText = computed(() => {
  if (upgradeRows.value.length > 0 && uninstalledRows.value.length === 0) {
    return "一键升级";
  }
  if (upgradeRows.value.length > 0 && uninstalledRows.value.length > 0) {
    return "一键安装并升级";
  }
  return "一键补全";
});

const allReady = computed(() => {
  const rows = activeRows.value;
  return rows.length > 0 && rows.every((r) => r.status === "ready");
});

const allInstalled = computed(() => {
  const rows = activeRows.value;
  return rows.length > 0 && rows.every((r) => Boolean(r.installed) || r.status === "ready");
});

const isPartialInstalled = computed(
  () =>
    !state.value?.running &&
    failedCount.value === 0 &&
    !allInstalled.value &&
    readyOrInstalledCount.value > 0
);

const overallPercent = computed(() => {
  const rows = activeRows.value;
  if (rows.length === 0) return 0;
  let sum = 0;
  for (const r of rows) {
    if (r.status === "ready" || r.status === "failed") {
      sum += 100;
    } else if (r.status === "verifying") {
      sum += 86;
    } else if (r.status === "installing" || r.status === "healing") {
      sum += 64;
    } else if (r.status === "downloading") {
      sum += Math.round((r.progressPercent ?? 24) * 0.52);
    }
  }
  return Math.max(8, Math.round(sum / rows.length));
});

type VisualStage = "idle" | "running" | "ready" | "partial" | "failed";

const visualStage = computed<VisualStage>(() => {
  if (state.value?.running) return "running";
  if (failedCount.value > 0) return "failed";
  if (allReady.value || allInstalled.value) return "ready";
  if (isPartialInstalled.value) return "partial";
  return "idle";
});

const orcaAvailable = computed(() =>
  orderedRows.value.some(
    (r) => r.id === "orca" && (r.status === "ready" || Boolean(r.installed))
  )
);

const ccswitchAvailable = computed(() =>
  orderedRows.value.some(
    (r) => r.id === "ccswitch" && (r.status === "ready" || Boolean(r.installed))
  )
);

const primaryLaunchApp = computed<"orca" | "ccswitch" | null>(() => {
  if (visualStage.value !== "ready") return null;
  if (orcaAvailable.value) return "orca";
  if (ccswitchAvailable.value) return "ccswitch";
  return null;
});

const rawOrcaWalletStatus = computed<OrcaWalletPluginUiStatus>(
  () => state.value?.orcaWalletPluginStatus ?? "none"
);

const orcaWalletBadgeMode = computed<OrcaWalletPluginUiStatus>(() => {
  if (primaryLaunchApp.value !== "orca") return "none";
  const st = rawOrcaWalletStatus.value;
  if (st === "ready" && walletReadyDismissed.value) return "none";
  return st;
});

const showOrcaWalletHighlight = computed(
  () =>
    primaryLaunchApp.value === "orca" &&
    (orcaWalletBadgeMode.value === "pending" || orcaWalletBadgeMode.value === "activating")
);

const orcaWalletBadgeText = computed(() => {
  if (orcaWalletBadgeMode.value === "pending") return "最后一步 · 开启 AI 对话";
  if (orcaWalletBadgeMode.value === "activating") return "正在接入 AI 工作台…";
  if (orcaWalletBadgeMode.value === "ready") return "已全部就绪";
  return "";
});

const orcaWalletTooltip = computed(() => {
  if (primaryLaunchApp.value !== "orca") return undefined;
  if (orcaWalletBadgeMode.value === "pending") {
    return "打开 Orca 即可开始 AI 对话，并自动接入余额看板";
  }
  if (orcaWalletBadgeMode.value === "activating") {
    return "正在为 Orca 完成首次接入，马上即可开始 AI 对话";
  }
  if (orcaWalletBadgeMode.value === "ready") {
    return "Orca 与 Token Matrix 余额看板已全部就绪";
  }
  return undefined;
});

// 安装进行中的动态轮播步骤计数与活泼播报短句
const runningStepCount = computed(() => {
  const rows = activeRows.value;
  const total = rows.length || DOCK_ORDER.length;
  const done = rows.filter((r) => r.status === "ready").length;
  const working = rows.some((r) => isRowActive(r));
  return `${Math.min(total, done + (working ? 1 : 0))} / ${total}`;
});

const runningTickerMessages = computed<string[]>(() =>
  buildRunningTickerMessages(activeRows.value)
);

const currentTickerMessage = computed(() => {
  const pool = runningTickerMessages.value;
  return pool[tickerTick.value % pool.length] || "正在准备安装环境…";
});

const rechargeNotice = computed(() => state.value?.rechargeNotice?.trim() || "");

const rechargeActionPath = computed<WebsitePath>(
  () => sanitizeInstallerActionPath(state.value?.rechargeActionPath) ?? WALLET_RECHARGE_PATH
);

const workspaceSubscriptionQuotaLimited = computed(() =>
  isSubscriptionQuotaErrorText(rechargeNotice.value)
);

const workspaceUsesSubscriptionAction = computed(
  () =>
    workspaceSubscriptionQuotaLimited.value || isSubscriptionActionPath(rechargeActionPath.value)
);

const loginPromptIsSubscriptionLimit = computed(
  () =>
    loginRechargePrompt.value?.code === "SUBSCRIPTION_QUOTA_LIMIT" ||
    isSubscriptionQuotaErrorText(loginRechargePrompt.value?.message || "")
);

const loginPromptUsesSubscriptionAction = computed(
  () =>
    loginPromptIsSubscriptionLimit.value ||
    isSubscriptionActionPath(loginRechargePrompt.value?.actionPath)
);

const showWorkspaceRechargeGate = computed(
  () =>
    needsRecharge.value &&
    !state.value?.running &&
    (visualStage.value !== "ready" || resumeActionAfterRecharge.value === "install")
);

const repairQuotaBlocked = computed(() => {
  if (repairDisplayMode.value !== "failed") return false;
  if (needsRecharge.value) return true;
  const msg = aiRepairState.value?.lastResult?.error || aiRepairState.value?.message || "";
  return isQuotaErrorText(msg) || isSubscriptionQuotaErrorText(msg);
});

const repairSubscriptionQuotaLimited = computed(() => {
  if (!repairQuotaBlocked.value) return false;
  const msg =
    rechargeNotice.value ||
    aiRepairState.value?.lastResult?.error ||
    aiRepairState.value?.message ||
    "";
  return isSubscriptionQuotaErrorText(msg);
});

const repairUsesSubscriptionAction = computed(
  () =>
    repairSubscriptionQuotaLimited.value || isSubscriptionActionPath(rechargeActionPath.value)
);

const statusLineRatio = computed(() => {
  const total = activeRows.value.length;
  if (visualStage.value === "running") return runningStepCount.value;
  if (showWorkspaceRechargeGate.value) return "";
  if (visualStage.value === "failed") return `${failedCount.value} 项异常`;
  if (visualStage.value === "ready") return `${total} / ${total}`;
  if (visualStage.value === "partial") return `${readyOrInstalledCount.value} / ${total}`;
  return "";
});

const hasPendingPostUpgradeSync = computed(() => {
  const status = postUpgradeNotice.value?.reconcileStatus;
  return (
    status === "pendingConfirm" ||
    status === "deferred" ||
    status === "needsAttention"
  );
});

const statusLineText = computed(() => {
  if (visualStage.value === "running") return currentTickerMessage.value;
  if (showWorkspaceRechargeGate.value) {
    return "查看组件状态";
  }
  if (visualStage.value === "failed") {
    const first = failedRows.value[0];
    return first ? `${first.title} 待处理` : "安装未完成";
  }
  if (visualStage.value === "ready") {
    if (hasPendingPostUpgradeSync.value) return "已安装 · 有新功能待同步";
    if (postUpgradeNotice.value?.reconcileStatus === "running") return "已安装 · 正在同步中…";
    return "全部已就绪";
  }
  if (visualStage.value === "partial") {
    const up = upgradeRows.value;
    const un = uninstalledRows.value;
    if (up.length > 0 && un.length === 0) {
      return up.length === 1 ? `${up[0].title} 需升级` : `${up.length} 个组件需升级`;
    }
    if (up.length > 0 && un.length > 0) {
      return `还差 ${un.length} 项 · ${up.length} 项需升级`;
    }
    if (un.length === 1) return `还差 ${un[0].title}`;
    return `还差 ${un.length} 个组件`;
  }
  return `${activeRows.value.length || DOCK_ORDER.length} 个组件待就绪`;
});

const aiRepairState = computed(() => state.value?.aiRepair ?? null);

const repairPhase = computed<AiRepairPhase>(() => aiRepairState.value?.phase ?? "idle");

const repairIsActive = computed(() =>
  ["preparing", "running", "waitingUser", "verifying"].includes(repairPhase.value)
);

const aiRepairRunning = computed(() => repairActionBusy.value || repairIsActive.value);

const activeRepairTarget = computed<string>(
  () => aiRepairState.value?.component || repairComponent.value || "claude"
);

const repairDisplayMode = computed<"home" | "pick" | "healing" | "asking" | "success" | "failed">(
  () => {
    if (repairView.value === "pick") return "pick";
    if (repairView.value === "live" && !repairMinimized.value) {
      if (repairPhase.value === "waitingUser") return "asking";
      if (repairPhase.value === "succeeded") return "success";
      if (repairPhase.value === "failed" || repairPhase.value === "cancelled") return "failed";
      return "healing";
    }
    return "home";
  }
);

const shellMood = computed<"idle" | "failed" | "healing" | "asking" | "success">(() => {
  if (!isLoggedIn.value) return "idle";
  if (repairMinimized.value && repairIsActive.value) {
    return repairPhase.value === "waitingUser" ? "asking" : "healing";
  }
  if (repairDisplayMode.value === "pick" || repairDisplayMode.value === "healing") {
    return "healing";
  }
  if (repairDisplayMode.value === "asking") return "asking";
  if (repairDisplayMode.value === "success") return "success";
  if (repairDisplayMode.value === "failed") {
    return repairQuotaBlocked.value ? "asking" : "failed";
  }
  if (showWorkspaceRechargeGate.value) return "asking";
  if (visualStage.value === "failed") return "failed";
  return "idle";
});

const isComposerCodeLike = computed(() =>
  /error|exception|401|403|500|timeout|\/|\{|\}|at /i.test(repairCustomDesc.value)
);

const repairComponentLabel = computed(() => {
  const id = repairView.value === "live" ? activeRepairTarget.value : repairComponent.value;
  return TOOL_SHORT_TITLES[id] || orderedRows.value.find((r) => r.id === id)?.title || "Claude Code";
});

interface SoftRepairHintItem {
  label: string;
  issueId: string | null;
}

const softRepairHints = computed<SoftRepairHintItem[]>(() => {
  const remoteComp = repairConfig.value?.components?.find((c) => c.id === repairComponent.value);
  if (remoteComp && remoteComp.issues.length > 0) {
    return remoteComp.issues.slice(0, 3).map((opt) => {
      const compact = opt.label.split("/")[0]?.trim() || opt.label;
      return {
        label: compact.length > 12 ? `${compact.slice(0, 11)}…` : compact,
        issueId: opt.id,
      };
    });
  }
  const defaults = SHORT_REPAIR_HINTS[repairComponent.value] ?? SHORT_REPAIR_HINTS.claude;
  return defaults.slice(0, 3).map((label) => ({ label, issueId: null }));
});

const shortEngineName = computed(() => {
  const raw = aiRepairState.value?.engine || "";
  if (!raw) return "AI";
  if (/codex/i.test(raw)) return "Codex";
  if (/claude/i.test(raw)) return "Claude";
  if (/antigravity|agy/i.test(raw)) return "Agy";
  return raw;
});

const isClaudeEngine = computed(() => /claude/i.test(aiRepairState.value?.engine || ""));

const repairSteps = computed(() => aiRepairState.value?.steps ?? []);

const repairTouchedFiles = computed(() => aiRepairState.value?.touchedFiles ?? []);

const repairPendingQuestion = computed(() => aiRepairState.value?.pendingQuestion ?? null);

const repairElapsedSec = computed(() => {
  const st = aiRepairState.value;
  if (!st) return 0;
  if (repairIsActive.value && st.startedAt > 0) {
    const liveMs = Math.max(st.elapsedMs || 0, repairClockNow.value - st.startedAt);
    return Math.max(0, Math.floor(liveMs / 1000));
  }
  return Math.max(0, Math.floor((st.elapsedMs || 0) / 1000));
});

const repairElapsedFormatted = computed(() => {
  const s = repairElapsedSec.value;
  const mm = String(Math.floor(s / 60)).padStart(2, "0");
  const ss = String(s % 60).padStart(2, "0");
  return `${mm}:${ss}`;
});

const repairLatestStep = computed(() => {
  const list = repairSteps.value;
  return list.length > 0 ? list[list.length - 1] : null;
});

const repairTickerDotKind = computed<"read" | "write" | "verify" | "user" | "ask">(() => {
  if (repairDisplayMode.value === "asking") return "ask";
  if (repairDisplayMode.value === "success") return "verify";
  if (repairPhase.value === "verifying") return "verify";
  return repairLatestStep.value?.kind ?? "read";
});

const repairTickerText = computed(() => {
  if (repairDisplayMode.value === "asking") return "等待你确认处理方式";
  if (repairDisplayMode.value === "success") return "已通过验收 · 查看改动";
  if (repairDisplayMode.value === "failed") {
    return aiRepairState.value?.lastResult?.error || aiRepairState.value?.message || "未通过自动验收";
  }
  if (repairPhase.value === "verifying") return "正在验证修复结果…";
  return repairLatestStep.value?.text || aiRepairState.value?.message || "正在读取环境…";
});

const repairTickerMeta = computed(() => {
  const changes = repairTouchedFiles.value.length;
  if (changes > 0) return `改动 ${changes} 处 · ${repairElapsedFormatted.value}`;
  return `${repairSteps.value.length} 步 · ${repairElapsedFormatted.value}`;
});

const repairedTargetRow = computed(
  () => orderedRows.value.find((r) => r.id === activeRepairTarget.value) ?? null
);

const showCodexRestartHintForRepair = computed(() =>
  ["codex", "orca", "ccswitch", "general"].includes(activeRepairTarget.value)
);

const showReadyRestartHint = computed(
  () =>
    visualStage.value === "ready" &&
    !showWorkspaceRechargeGate.value &&
    !showDetails.value &&
    !showLogs.value &&
    orderedRows.value.some((r) => (r.id === "codex" || r.id === "grok") && isRowReady(r))
);

const capsulePlaceholder = computed(() => {
  if (repairDisplayMode.value === "asking") return "或输入其他想法，可粘贴截图";
  if (repairDisplayMode.value === "success" || repairDisplayMode.value === "failed") {
    return "还有问题？可粘贴截图继续修";
  }
  return "补充信息，可粘贴截图";
});

const capsuleSendLabel = computed(() => {
  if (repairDisplayMode.value === "asking") return "回复";
  if (repairDisplayMode.value === "success" || repairDisplayMode.value === "failed") return "继续";
  return "发送";
});

function formatStepClock(tsMs: number): string {
  if (!tsMs) return "";
  const d = new Date(tsMs);
  return [d.getHours(), d.getMinutes(), d.getSeconds()]
    .map((n) => String(n).padStart(2, "0"))
    .join(":");
}

function triggerBounce(id: string) {
  bouncingMap[id] = false;
  const old = bounceTimers.get(id);
  if (old) clearTimeout(old);
  requestAnimationFrame(() => {
    bouncingMap[id] = true;
    const t = setTimeout(() => {
      bouncingMap[id] = false;
      bounceTimers.delete(id);
    }, 920);
    bounceTimers.set(id, t);
  });
}

function isRowActive(row: ComponentRow): boolean {
  return (
    row.status === "downloading" ||
    row.status === "installing" ||
    row.status === "healing" ||
    row.status === "verifying"
  );
}

function isRowReady(row: ComponentRow): boolean {
  if (state.value?.running) {
    return row.status === "ready";
  }
  return row.status === "ready" || Boolean(row.installed);
}

function dockOrbStateClass(row: ComponentRow): string {
  const mode = repairDisplayMode.value;
  if (mode === "pick") {
    return row.id === repairComponent.value ? "is-pick-selected" : "is-pick-other";
  }
  if (mode === "healing") {
    return row.id === activeRepairTarget.value ? "is-repair-focus" : "is-repair-dim";
  }
  if (mode === "asking") {
    return row.id === activeRepairTarget.value ? "is-repair-asking" : "is-repair-dim";
  }
  if (row.status === "skipped") return "state-skipped";
  if (row.status === "failed") return "state-failed";
  if (isRowActive(row)) return "state-working";
  if (isRowReady(row)) return "state-ready";
  if (row.needsUpgrade) return "state-upgrade";
  if (state.value?.running) return "state-queued";
  return "state-idle";
}

function dockBadgeKind(row: ComponentRow): "ok" | "alt" | "upgrade" | "fail" | "ai" | "ask" | null {
  const mode = repairDisplayMode.value;
  if ((mode === "healing" || mode === "asking") && row.id === activeRepairTarget.value) {
    return mode === "asking" ? "ask" : "ai";
  }
  if (row.status === "failed") return "fail";
  if (row.needsUpgrade && !isRowReady(row) && !isRowActive(row)) {
    return "upgrade";
  }
  if (!isRowReady(row)) return null;
  if (
    row.kind === "cli" &&
    (row.configMode === "original" || row.configMode === "external")
  ) {
    return "alt";
  }
  return "ok";
}

function dockOrbTooltip(row: ComponentRow): string {
  if (repairDisplayMode.value === "pick") {
    return `选择 ${row.title}`;
  }
  if (
    (repairDisplayMode.value === "healing" || repairDisplayMode.value === "asking") &&
    row.id === activeRepairTarget.value
  ) {
    return `${row.title}：点击查看修复步骤`;
  }
  if (row.status === "failed") return `${row.title}：异常（点击查看详情）`;
  if (isRowActive(row)) return `${row.title}：${rowStatusText(row)}`;
  if (isRowReady(row)) {
    const activeName = row.activeProviderName;
    if (row.kind === "cli" && activeName && row.configMode !== "tokenMatrix") {
      return `${row.title}：已安装 · 当前 ${activeName}（点击展开）`;
    }
    return `${row.title}：已安装（点击展开详情）`;
  }
  if (row.needsUpgrade) {
    const cur = row.installedVersion ? `当前 v${row.installedVersion}，` : "";
    const tgt = row.version ? `至 v${row.version}` : "";
    return `${row.title}：${cur}需升级${tgt}（点击展开详情）`;
  }
  return `${row.title}：待安装（点击展开详情）`;
}

function toggleDetails() {
  const next = !showDetails.value;
  showDetails.value = next;
  if (next) {
    showLogs.value = false;
  }
}

function toggleLogs() {
  const next = !showLogs.value;
  if (next) {
    showDetails.value = false;
    if (repairView.value === "pick") {
      repairView.value = "none";
    } else if (repairView.value === "live" && !repairMinimized.value) {
      if (repairIsActive.value) {
        repairMinimized.value = true;
      } else {
        repairView.value = "none";
      }
    }
  }
  showLogs.value = next;
  if (next) {
    void nextTick(() => {
      const el = logStreamRef.value;
      if (el) el.scrollTop = el.scrollHeight;
    });
  }
}

interface FormattedLogEntry {
  time: string | null;
  text: string;
}

function formatUnixClock(sec: number): string {
  const d = new Date(sec * 1000);
  if (Number.isNaN(d.getTime())) return String(sec);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  const ss = String(d.getSeconds()).padStart(2, "0");
  return `${hh}:${mm}:${ss}`;
}

function formatLogEntry(raw: string): FormattedLogEntry {
  const match = raw.match(/^\[(\d{10,13}|\d{2}:\d{2}:\d{2})\]\s*(.*)$/);
  if (!match) {
    return { time: null, text: raw };
  }
  const token = match[1];
  const rest = match[2];
  if (token.includes(":")) {
    return { time: token, text: rest };
  }
  const num = Number(token);
  const sec = token.length >= 13 ? Math.floor(num / 1000) : num;
  return { time: formatUnixClock(sec), text: rest };
}

const formattedLogEntries = computed<FormattedLogEntry[]>(() =>
  (state.value?.events ?? []).map(formatLogEntry)
);

const copyableLogText = computed(() =>
  formattedLogEntries.value
    .map((e) => (e.time ? `[${e.time}] ${e.text}` : e.text))
    .join("\n")
);

watch(
  () => [showLogs.value, state.value?.events.length ?? 0] as const,
  ([open]) => {
    if (!open) return;
    void nextTick(() => {
      const el = logStreamRef.value;
      if (el) el.scrollTop = el.scrollHeight;
    });
  }
);

function onDockOrbClick(row: ComponentRow) {
  if (repairDisplayMode.value === "pick") {
    selectRepairComponent(row.id);
    triggerBounce(row.id);
    return;
  }
  if (repairView.value === "live" && !repairMinimized.value) {
    if (row.id === activeRepairTarget.value) {
      repairAuditOpen.value = !repairAuditOpen.value;
    }
    return;
  }
  toggleDetails();
}

function rowStatusText(row: ComponentRow): string {
  return formatRowStatusText(row);
}

function rowSubDetail(row: ComponentRow): string | null {
  return formatRowSubDetail(row);
}

function rowStatusTooltip(row: ComponentRow): string {
  return formatRowStatusTooltip(row, isRowActive(row));
}


function effectiveProviders(row: ComponentRow): CliProviderOption[] {
  if (row.kind !== "cli" || !row.installed) return [];
  if (row.providers && row.providers.length > 0) {
    return row.providers;
  }
  if (row.hasOriginalConfig) {
    const isOrig = row.configMode === "original";
    return [
      {
        id: "token-matrix",
        name: "Token Matrix",
        isCurrent: !isOrig && row.configMode !== "external",
        isTokenMatrix: true,
        isOriginal: false,
      },
      {
        id: "pre-install-backup",
        name: "原配置",
        isCurrent: isOrig,
        isTokenMatrix: false,
        isOriginal: true,
      },
    ];
  }
  return [];
}

function shortProviderLabel(opt: CliProviderOption): string {
  if (opt.isTokenMatrix) return "TM";
  if (opt.name === "ChatGPT 官方") return "ChatGPT";
  if (opt.isOriginal && opt.name.endsWith(" 官方")) return "官方";
  if (opt.isOriginal) return "原配置";
  return opt.name.length > 8 ? `${opt.name.slice(0, 7)}…` : opt.name;
}

function activeProviderSelectValue(row: ComponentRow): string {
  const list = effectiveProviders(row);
  const current = list.find((p) => p.isCurrent);
  return current ? current.id : "";
}

function showToast(message: string) {
  toastText.value = message;
  if (toastTimer) clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    toastText.value = "";
  }, 3200);
}

async function selectCliProvider(row: ComponentRow, providerId: string) {
  if (
    row.kind !== "cli" ||
    !row.installed ||
    !providerId ||
    busy.value ||
    switchingCli.value !== null ||
    state.value?.running ||
    aiRepairRunning.value
  ) {
    return;
  }
  const current = effectiveProviders(row).find((p) => p.isCurrent);
  if (current && current.id === providerId) return;

  const cliId = row.id as CliComponentId;
  switchingCli.value = cliId;
  errorText.value = "";
  try {
    const snap = await api.switchCliConfig(cliId, providerId);
    state.value = snap;
    triggerBounce(cliId);
    const updated = snap.rows.find((r) => r.id === cliId);
    const activeName =
      updated?.activeProviderName ||
      effectiveProviders(row).find((p) => p.id === providerId)?.name ||
      "目标配置";
    showToast(`${row.title} 已切换为「${activeName}」，请重启客户端`);
  } catch (err) {
    errorText.value = formatError(err);
  } finally {
    switchingCli.value = null;
  }
}

function onProviderSelectChange(row: ComponentRow, ev: Event) {
  const target = ev.target as HTMLSelectElement | null;
  if (!target?.value) return;
  void selectCliProvider(row, target.value);
}

function handleKeydown(ev: KeyboardEvent) {
  if (feedbackPreviewIndex.value !== null) {
    if (ev.key === "Escape") {
      ev.preventDefault();
      closeFeedbackPreview();
      return;
    }
    if (ev.key === "ArrowLeft" && feedbackImages.value.length > 1) {
      ev.preventDefault();
      stepFeedbackPreview(-1);
      return;
    }
    if (ev.key === "ArrowRight" && feedbackImages.value.length > 1) {
      ev.preventDefault();
      stepFeedbackPreview(1);
      return;
    }
  }
  if (ev.key === "Escape") {
    showAccountMenu.value = false;
    if (showLogs.value) {
      showLogs.value = false;
    } else if (showFeedback.value && !feedbackBusy.value) {
      showFeedback.value = false;
    } else if (repairView.value === "pick") {
      exitRepairToHome();
    } else if (repairView.value === "live" && !repairMinimized.value) {
      if (repairIsActive.value) {
        repairMinimized.value = true;
      } else {
        exitRepairToHome();
      }
    }
  }
}

function handleWindowClick() {
  if (showAccountMenu.value) {
    showAccountMenu.value = false;
  }
}

function handlePaste(ev: ClipboardEvent) {
  if (showFeedback.value) {
    if (!feedbackBusy.value && feedbackPreviewIndex.value === null) {
      onFeedbackPaste(ev);
    }
    return;
  }
  const inPick = repairView.value === "pick";
  const inLive = repairView.value === "live" && !repairMinimized.value;
  if (!inPick && !inLive) return;
  const files = extractClipboardImageFiles(ev.clipboardData);
  if (files.length > 0) {
    ev.preventDefault();
    void appendImageFilesTo(files, inPick ? repairImages.value : liveImages.value);
  }
}

function observeRowTransitions(snap: SetupSnapshot) {
  for (const row of snap.rows) {
    const prev = prevStatuses.get(row.id);
    if (prev && prev !== "ready" && row.status === "ready") {
      triggerBounce(row.id);
    }
    prevStatuses.set(row.id, row.status);
  }

  // 首次启动时若全部已安装就绪，播放一遍轻盈的错峰水球欢迎弹跳
  if (
    !welcomeBounced &&
    snap.connected &&
    !snap.running &&
    snap.rows.length > 0 &&
    snap.rows
      .filter((r) => r.status !== "skipped")
      .every((r) => Boolean(r.installed) || r.status === "ready")
  ) {
    welcomeBounced = true;
    DOCK_ORDER.forEach((id, i) => {
      setTimeout(() => triggerBounce(id), 100 + i * 75);
    });
  }
}

function nextPollDelayMs(): number {
  if (state.value?.running) return 350;
  if (state.value?.orcaWalletPluginStatus === "activating") return 450;
  if (postUpgradeNotice.value?.reconcileStatus === "running") return 350;
  const updPhase = state.value?.updateState?.phase;
  if (updPhase === "downloading" || updPhase === "verifying" || updPhase === "applying") {
    return 350;
  }
  const phase = state.value?.aiRepair?.phase;
  if (phase === "preparing" || phase === "running" || phase === "verifying") return 350;
  if (phase === "waitingUser") return 1500;
  return 2000;
}

function reschedulePoll(delayMs?: number) {
  if (pollTimer) clearTimeout(pollTimer);
  pollTimer = setTimeout(refresh, delayMs ?? nextPollDelayMs());
}

async function refresh() {
  try {
    const snap = await api.snapshot();
    state.value = snap;
    observeRowTransitions(snap);
    if (snap.updateInfo) {
      updateInfo.value = snap.updateInfo;
    }
  } catch (err) {
    errorText.value = formatError(err);
  }
  reschedulePoll();
}

async function checkForUpdate(force = false) {
  if (updateChecking.value) return;
  updateChecking.value = true;
  updateCheckFailed.value = false;
  try {
    const res = await api.checkUpdate(force);
    if (res) {
      updateInfo.value = res;
      if (force && res.hasUpdate) {
        updateDismissed.value = false;
      }
    } else if (force) {
      updateCheckFailed.value = true;
    }
  } catch {
    if (force) {
      updateCheckFailed.value = true;
    }
  } finally {
    updateChecking.value = false;
  }
}

async function startOnlineUpdate() {
  if (updateActionBusy.value) return;
  updateActionBusy.value = true;
  updateDismissed.value = false;
  updateBrowserFallbackOpened.value = false;
  errorText.value = "";
  try {
    state.value = await api.startUpdateDownload();
    reschedulePoll(250);
  } catch (err) {
    errorText.value = formatError(err);
  } finally {
    updateActionBusy.value = false;
  }
}

async function cancelOnlineUpdate() {
  if (updateActionBusy.value) return;
  updateActionBusy.value = true;
  errorText.value = "";
  try {
    state.value = await api.cancelUpdateDownload();
  } catch (err) {
    errorText.value = formatError(err);
  } finally {
    updateActionBusy.value = false;
  }
}

async function applyOnlineUpdate() {
  if (updateActionBusy.value || isTaskBusyForRestart.value) return;
  updateActionBusy.value = true;
  errorText.value = "";
  try {
    const res = await api.applyUpdateAndRestart();
    if (res.exiting) {
      showToast(`正在重启切换至 v${updateTargetVersion.value}…`);
    } else if (res.message) {
      showToast(res.message);
    }
    reschedulePoll(300);
  } catch (err) {
    errorText.value = formatError(err);
  } finally {
    updateActionBusy.value = false;
  }
}

async function downloadUpdateFallback() {
  errorText.value = "";
  try {
    await api.openUpdateDownload();
    updateBrowserFallbackOpened.value = true;
  } catch (err) {
    errorText.value = formatError(err);
  }
}

async function applyDeferredReconcileAction() {
  if (reconcileBusy.value || isInstallOrUpdateBusy.value) return;
  reconcileBusy.value = true;
  errorText.value = "";
  try {
    state.value = await api.applyDeferredReconcile();
    if (state.value.postUpgradeNotice?.reconcileStatus === "completed") {
      showToast(
        state.value.postUpgradeNotice.title ||
          state.value.postUpgradeNotice.summary
      );
    }
  } catch (err) {
    errorText.value = formatError(err);
  } finally {
    reconcileBusy.value = false;
  }
}

async function dismissPostUpgradeNoticeAction() {
  try {
    state.value = await api.dismissPostUpgradeNotice();
  } catch {
    // 忽略关闭通知条异常
  }
}

watch(
  () => state.value?.running,
  (isRunning) => {
    if (tickerTimer) {
      clearInterval(tickerTimer);
      tickerTimer = undefined;
    }
    if (isRunning) {
      tickerTick.value = 0;
      tickerTimer = setInterval(() => {
        tickerTick.value += 1;
      }, 2400);
    }
  },
  { immediate: true }
);

watch(
  repairIsActive,
  (active) => {
    if (repairClockTimer) {
      clearInterval(repairClockTimer);
      repairClockTimer = undefined;
    }
    if (active) {
      repairClockNow.value = Date.now();
      repairClockTimer = setInterval(() => {
        repairClockNow.value = Date.now();
      }, 1000);
      if (repairView.value === "none") {
        repairView.value = "live";
        repairMinimized.value = false;
        if (aiRepairState.value?.component) {
          repairComponent.value = aiRepairState.value.component;
        }
      }
    }
  },
  { immediate: true }
);

watch(repairPhase, (phase, prev) => {
  if (phase === "waitingUser") {
    repairAuditOpen.value = false;
  } else if (phase === "succeeded" && prev && prev !== "succeeded" && prev !== "idle") {
    repairAuditOpen.value = false;
    const target = activeRepairTarget.value;
    triggerBounce(target);
    DOCK_ORDER.filter((id) => id !== target).forEach((id, idx) => {
      setTimeout(() => triggerBounce(id), 260 + idx * 80);
    });
  } else if (phase === "cancelled" && prev && prev !== "cancelled" && prev !== "idle") {
    repairView.value = "none";
    repairMinimized.value = false;
    repairAuditOpen.value = false;
    showToast("已停止 AI 修复");
  }
});

watch(
  () => repairSteps.value.length,
  async () => {
    if (!repairAuditOpen.value) return;
    await nextTick();
    if (stepStreamRef.value) {
      stepStreamRef.value.scrollTop = stepStreamRef.value.scrollHeight;
    }
  }
);

watch([emailInput, passwordInput], ([email], [previousEmail]) => {
  const switchedAccount = previousEmail !== "" && previousEmail !== email;
  if (switchedAccount) {
    passwordInput.value = "";
    showPassword.value = false;
    totpInput.value = "";
    needTotp.value = false;
  }
  if (switchedAccount || loginRechargePrompt.value) {
    resetFeedback();
    loginRechargePrompt.value = null;
    awaitingRechargeFocus.value = false;
    leftWindowForRecharge = false;
  }
});

watch(showFeedback, (open) => {
  if (!open) feedbackTotp.value = "";
});

watch(
  needsRecharge,
  (need) => {
    if (!need) {
      workspaceRechargeOpened.value = false;
    }
  },
  { immediate: false }
);

watch(
  rawOrcaWalletStatus,
  (next, prev) => {
    if (walletReadyFadeTimer) {
      clearTimeout(walletReadyFadeTimer);
      walletReadyFadeTimer = undefined;
    }
    if (next === "pending" || next === "activating") {
      walletReadyDismissed.value = false;
      return;
    }
    if (next === "ready") {
      if (prev === "pending" || prev === "activating" || prev === undefined) {
        walletReadyDismissed.value = false;
        walletReadyFadeTimer = setTimeout(() => {
          walletReadyDismissed.value = true;
        }, 2600);
      }
      return;
    }
    walletReadyDismissed.value = false;
  },
  { immediate: true }
);

watch(
  isLoggedIn,
  async (loggedIn) => {
    resetFeedback();
    errorText.value = "";
    errorActionPath.value = null;
    loginRechargePrompt.value = null;
    workspaceRechargeOpened.value = false;
    resumeActionAfterRecharge.value = null;
    awaitingRechargeFocus.value = false;
    leftWindowForRecharge = false;
    showAccountMenu.value = false;
    if (!loggedIn) {
      showDetails.value = false;
      showLogs.value = false;
      repairView.value = "none";
      repairMinimized.value = false;
      repairAuditOpen.value = false;
      await nextTick();
      emailInputRef.value?.focus();
    }
  },
  { immediate: false }
);

function handleWindowBlur() {
  if (awaitingRechargeFocus.value) {
    leftWindowForRecharge = true;
  }
}

function handleVisibilityChange() {
  if (document.visibilityState === "hidden") {
    if (awaitingRechargeFocus.value) {
      leftWindowForRecharge = true;
    }
    return;
  }
  if (document.visibilityState === "visible") {
    void handleRechargeWindowReturn();
  }
}

function handleWindowFocus() {
  void handleRechargeWindowReturn();
}

async function handleRechargeWindowReturn() {
  if (!awaitingRechargeFocus.value) return;
  if (busy.value || checkingRechargeReturn.value || state.value?.running || aiRepairRunning.value) {
    return;
  }
  const now = Date.now();
  if (!leftWindowForRecharge && now - openedRechargeAt < 1500) {
    return;
  }
  if (now - lastAutoResumeAt < 1500) {
    return;
  }
  lastAutoResumeAt = now;
  leftWindowForRecharge = false;

  if (!isLoggedIn.value && loginRechargePrompt.value) {
    if (!canSubmitLogin.value) return;
    await submitLogin({ fromRechargeResume: true, silentOnRecharge: true });
    return;
  }

  if (isLoggedIn.value && (needsRecharge.value || repairQuotaBlocked.value)) {
    await recheckBalanceAndResume({ autoResume: true, silent: true });
  }
}

onMounted(async () => {
  window.addEventListener("keydown", handleKeydown);
  window.addEventListener("paste", handlePaste);
  window.addEventListener("click", handleWindowClick);
  window.addEventListener("blur", handleWindowBlur);
  window.addEventListener("focus", handleWindowFocus);
  document.addEventListener("visibilitychange", handleVisibilityChange);
  await refresh();
  if (!updateInfo.value) {
    void checkForUpdate(false);
  }
  if (!isLoggedIn.value) {
    await nextTick();
    emailInputRef.value?.focus();
  }
});

onUnmounted(() => {
  window.removeEventListener("keydown", handleKeydown);
  window.removeEventListener("paste", handlePaste);
  window.removeEventListener("click", handleWindowClick);
  window.removeEventListener("blur", handleWindowBlur);
  window.removeEventListener("focus", handleWindowFocus);
  document.removeEventListener("visibilitychange", handleVisibilityChange);
  if (pollTimer) clearTimeout(pollTimer);
  if (toastTimer) clearTimeout(toastTimer);
  if (tickerTimer) clearInterval(tickerTimer);
  if (repairClockTimer) clearInterval(repairClockTimer);
  if (repairPulseTimer) clearTimeout(repairPulseTimer);
  if (walletReadyFadeTimer) clearTimeout(walletReadyFadeTimer);
  for (const t of bounceTimers.values()) clearTimeout(t);
  clearFeedbackImages();
});

async function openWebsite(path: WebsitePath | string = "home") {
  showAccountMenu.value = false;
  try {
    await api.openWebsite(path);
    return true;
  } catch (err) {
    errorText.value = formatError(err);
    return false;
  }
}

async function openRechargeFromLogin() {
  const target =
    sanitizeInstallerActionPath(loginRechargePrompt.value?.actionPath) ?? WALLET_RECHARGE_PATH;
  const ok = await openWebsite(target);
  if (!ok) return;
  if (loginRechargePrompt.value) {
    loginRechargePrompt.value = {
      ...loginRechargePrompt.value,
      openedBrowser: true,
    };
  }
  awaitingRechargeFocus.value = true;
  leftWindowForRecharge = false;
  openedRechargeAt = Date.now();
}

async function openRechargeFromWorkspace(resumeAction: "install" | "repair" = "install") {
  const target =
    (resumeAction === "repair" && repairSubscriptionQuotaLimited.value) ||
    workspaceSubscriptionQuotaLimited.value
      ? isSubscriptionActionPath(rechargeActionPath.value)
        ? rechargeActionPath.value
        : SUBSCRIPTION_INSTALLER_PATH
      : rechargeActionPath.value;
  const ok = await openWebsite(target);
  if (!ok) return;
  workspaceRechargeOpened.value = true;
  resumeActionAfterRecharge.value = resumeAction;
  awaitingRechargeFocus.value = true;
  leftWindowForRecharge = false;
  openedRechargeAt = Date.now();
}

async function recheckBalanceAndResume(opts: { autoResume?: boolean; silent?: boolean } = {}) {
  if (checkingRechargeReturn.value || busy.value || state.value?.running || aiRepairRunning.value) {
    return;
  }
  const wasSubscriptionGate =
    workspaceUsesSubscriptionAction.value || repairUsesSubscriptionAction.value;
  const wasSubscriptionQuotaLimit =
    workspaceSubscriptionQuotaLimited.value || repairSubscriptionQuotaLimited.value;
  checkingRechargeReturn.value = true;
  errorText.value = "";
  try {
    const nextSnap = await api.recheckBalance();
    state.value = nextSnap;
    if (!nextSnap.needsRecharge) {
      const pendingAction = resumeActionAfterRecharge.value;
      awaitingRechargeFocus.value = false;
      leftWindowForRecharge = false;
      workspaceRechargeOpened.value = false;
      resumeActionAfterRecharge.value = null;

      if (opts.autoResume && pendingAction === "repair") {
        if (repairDisplayMode.value === "failed") {
          repairView.value = "pick";
        }
        showToast(wasSubscriptionGate ? "订阅状态已恢复，可以继续修复" : "余额已到账，可以继续修复");
      } else if (opts.autoResume && (pendingAction === "install" || visualStage.value !== "ready")) {
        showToast(wasSubscriptionGate ? "状态已生效，正在继续…" : "充值已生效，正在继续…");
        checkingRechargeReturn.value = false;
        await startInstall();
        return;
      } else {
        showToast(wasSubscriptionGate ? "状态已恢复，可继续使用" : "余额已恢复，可继续使用");
      }
    } else if (!opts.silent) {
      showToast(
        nextSnap.rechargeNotice ||
          (wasSubscriptionQuotaLimit
            ? "当前订阅配额暂未恢复，请等待窗口重置或前往官网开启模型钱包超额使用"
            : wasSubscriptionGate
              ? "暂未检测到订阅生效，请前往官网完成开通后再试"
              : "暂未检测到余额到账，请完成充值后再试")
      );
    }
  } catch (err) {
    if (!opts.silent) {
      errorText.value = formatError(err);
    }
  } finally {
    checkingRechargeReturn.value = false;
  }
}

async function onLoginFormSubmit() {
  if (loginRechargePrompt.value) {
    if (loginRechargePrompt.value.openedBrowser) {
      await submitLogin({ fromRechargeResume: true });
    } else {
      await openRechargeFromLogin();
    }
    return;
  }
  await submitLogin();
}

async function submitLogin(opts: { fromRechargeResume?: boolean; silentOnRecharge?: boolean } = {}) {
  if (!canSubmitLogin.value) return;
  const wasSubscriptionPrompt = loginPromptUsesSubscriptionAction.value;
  busy.value = true;
  errorText.value = "";
  errorActionPath.value = null;
  try {
    state.value = await api.loginEmail({
      email: emailInput.value.trim(),
      password: passwordInput.value,
      totpCode: needTotp.value ? totpInput.value.trim() : null,
    });
    passwordInput.value = "";
    totpInput.value = "";
    needTotp.value = false;
    loginRechargePrompt.value = null;
    awaitingRechargeFocus.value = false;
    leftWindowForRecharge = false;
    if (opts.fromRechargeResume) {
      showToast(wasSubscriptionPrompt ? "状态已生效，可以开始安装" : "余额已生效，可以开始安装");
    }
  } catch (err) {
    const parsed = parseLoginError(err);
    const isSubLimit =
      parsed.code === "SUBSCRIPTION_QUOTA_LIMIT" || isSubscriptionQuotaErrorText(parsed.message);
    if (
      parsed.code === "NO_API_KEY" ||
      parsed.code === "INSUFFICIENT_QUOTA" ||
      isSubLimit ||
      isQuotaErrorText(parsed.message)
    ) {
      const prevOpened = Boolean(loginRechargePrompt.value?.openedBrowser);
      const fallbackPath: WebsitePath = isSubLimit
        ? SUBSCRIPTION_INSTALLER_PATH
        : WALLET_RECHARGE_PATH;
      const safeActionPath = sanitizeInstallerActionPath(parsed.actionPath) ?? fallbackPath;
      loginRechargePrompt.value = {
        feedbackAllowed: parsed.code === "INSUFFICIENT_QUOTA" || parsed.code === "SUBSCRIPTION_QUOTA_LIMIT",
        code:
          parsed.code === "NO_API_KEY"
            ? "NO_API_KEY"
            : isSubLimit
              ? "SUBSCRIPTION_QUOTA_LIMIT"
              : "INSUFFICIENT_QUOTA",
        message: parsed.message,
        actionPath: safeActionPath,
        openedBrowser: prevOpened,
      };
      if (opts.fromRechargeResume && !opts.silentOnRecharge) {
        showToast(
          parsed.message ||
            (isSubLimit
              ? "当前订阅配额仍受限，请等待恢复或前往官网开启模型钱包超额使用"
              : "暂未检测到余额到账，请完成充值后再试")
        );
      }
      return;
    }

    loginRechargePrompt.value = null;
    awaitingRechargeFocus.value = false;
    leftWindowForRecharge = false;
    errorText.value = parsed.message;
    errorActionPath.value = sanitizeInstallerActionPath(parsed.actionPath);
    if (parsed.code === "TOTP_REQUIRED" || parsed.code === "TOTP_INVALID") {
      needTotp.value = true;
      totpInput.value = "";
      await nextTick();
      totpInputRef.value?.focus();
    }
  } finally {
    busy.value = false;
  }
}

async function logout() {
  showAccountMenu.value = false;
  if (busy.value || state.value?.running || aiRepairRunning.value) return;
  busy.value = true;
  errorText.value = "";
  errorActionPath.value = null;
  try {
    state.value = await api.disconnectKey();
    needTotp.value = false;
    totpInput.value = "";
    loginRechargePrompt.value = null;
    workspaceRechargeOpened.value = false;
    resumeActionAfterRecharge.value = null;
    awaitingRechargeFocus.value = false;
    leftWindowForRecharge = false;
  } catch (err) {
    errorText.value = formatError(err);
  } finally {
    busy.value = false;
  }
}

async function startInstall() {
  if (isInstallOrUpdateBusy.value || aiRepairRunning.value) return;
  busy.value = true;
  errorText.value = "";
  try {
    const nextSnap = await api.startInstall();
    state.value = nextSnap;
    if (nextSnap.needsRecharge) {
      resumeActionAfterRecharge.value = "install";
      workspaceRechargeOpened.value = false;
    }
  } catch (err) {
    const msg = formatError(err);
    const isSubLimit = isSubscriptionQuotaErrorText(msg);
    try {
      state.value = await api.snapshot();
    } catch {
      // 忽略快照补刷失败，下面按错误文案做本地兜底判定
    }
    if (Boolean(state.value?.needsRecharge) || isSubLimit || isQuotaErrorText(msg)) {
      resumeActionAfterRecharge.value = "install";
      workspaceRechargeOpened.value = false;
      if (state.value && !state.value.needsRecharge) {
        state.value = {
          ...state.value,
          needsRecharge: true,
          rechargeNotice: state.value.rechargeNotice || msg,
          rechargeActionPath:
            state.value.rechargeActionPath ||
            (isSubLimit ? SUBSCRIPTION_INSTALLER_PATH : WALLET_RECHARGE_PATH),
        };
      }
    } else {
      errorText.value = msg;
    }
  } finally {
    busy.value = false;
  }
}

async function enterRepairPick() {
  if (state.value?.running) return;
  if (needsRecharge.value) {
    resumeActionAfterRecharge.value = "install";
    return;
  }
  if (repairIsActive.value) {
    repairView.value = "live";
    repairMinimized.value = false;
    return;
  }
  const firstFailed = failedRows.value[0];
  repairComponent.value = firstFailed ? firstFailed.id : "claude";
  repairSelectedIssueId.value = null;
  repairCustomDesc.value = "";
  repairImages.value = [];
  repairInputError.value = "";
  showDetails.value = false;
  showLogs.value = false;
  repairAuditOpen.value = false;
  repairMinimized.value = false;
  repairView.value = "pick";

  void nextTick(() => composerTextareaRef.value?.focus());

  if (!repairConfigLoading.value && !repairConfig.value) {
    repairConfigLoading.value = true;
    try {
      const cfg = await api.getRepairConfig();
      if (cfg && Array.isArray(cfg.components) && cfg.components.length > 0) {
        repairConfig.value = cfg;
      }
    } catch {
      // 静默使用本地短标签预设
    } finally {
      repairConfigLoading.value = false;
    }
  }
}

function exitRepairToHome() {
  repairView.value = "none";
  repairMinimized.value = false;
  repairAuditOpen.value = false;
  repairInputError.value = "";
}

function selectRepairComponent(id: string) {
  if (repairComponent.value === id) return;
  repairComponent.value = id;
  repairSelectedIssueId.value = null;
  repairInputError.value = "";
}

function applySoftHint(item: SoftRepairHintItem) {
  repairCustomDesc.value = item.label;
  repairSelectedIssueId.value = item.issueId;
  repairInputError.value = "";
  composerTextareaRef.value?.focus();
}

function readFileAsDataUrl(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result ?? ""));
    reader.onerror = () => reject(new Error(`读取图片 ${file.name} 失败`));
    reader.readAsDataURL(file);
  });
}

async function appendImageFilesTo(files: File[], targetList: LocalRepairImage[]) {
  repairInputError.value = "";
  for (const file of files) {
    if (targetList.length >= MAX_REPAIR_IMAGES) {
      repairInputError.value = `最多支持 ${MAX_REPAIR_IMAGES} 张截图`;
      break;
    }
    const mime = file.type.toLowerCase();
    if (!ALLOWED_IMAGE_MIMES.has(mime)) {
      repairInputError.value = "仅支持 PNG、JPEG、WebP 格式截图";
      continue;
    }
    if (file.size > MAX_REPAIR_IMAGE_BYTES) {
      repairInputError.value = `图片 ${file.name} 超过 2 MB 上限`;
      continue;
    }
    try {
      const dataUrl = await readFileAsDataUrl(file);
      const base64 = dataUrl.includes(",") ? dataUrl.split(",", 2)[1] : dataUrl;
      targetList.push({
        name: file.name || `screenshot-${targetList.length + 1}.png`,
        mimeType: mime,
        dataBase64: base64,
        previewUrl: dataUrl,
      });
    } catch (err) {
      repairInputError.value = formatError(err);
    }
  }
}

function onRepairFileSelect(ev: Event) {
  const input = ev.target as HTMLInputElement;
  const files = input.files ? Array.from(input.files) : [];
  input.value = "";
  if (files.length > 0) {
    void appendImageFilesTo(files, repairImages.value);
  }
}

function onLiveFileSelect(ev: Event) {
  const input = ev.target as HTMLInputElement;
  const files = input.files ? Array.from(input.files) : [];
  input.value = "";
  if (files.length > 0) {
    void appendImageFilesTo(files, liveImages.value);
  }
}

function onRepairDrop(ev: DragEvent) {
  repairDragOver.value = false;
  const files = ev.dataTransfer?.files ? Array.from(ev.dataTransfer.files) : [];
  if (files.length > 0) {
    void appendImageFilesTo(files, repairImages.value);
  }
}

function onLiveDrop(ev: DragEvent) {
  const files = ev.dataTransfer?.files ? Array.from(ev.dataTransfer.files) : [];
  if (files.length > 0) {
    void appendImageFilesTo(files, liveImages.value);
  }
}

function removeRepairImage(index: number) {
  repairImages.value.splice(index, 1);
  repairInputError.value = "";
}

function removeLiveImage(index: number) {
  liveImages.value.splice(index, 1);
  repairInputError.value = "";
}

function toAttachmentPayload(list: LocalRepairImage[]): RepairImageAttachment[] {
  return list.map((img) => ({
    name: img.name,
    mimeType: img.mimeType,
    dataBase64: img.dataBase64,
  }));
}

async function startRepairSession(
  component: string,
  description: string,
  issueIds: string[],
  images: LocalRepairImage[]
) {
  if (repairActionBusy.value || state.value?.running || repairIsActive.value) return;
  repairActionBusy.value = true;
  repairInputError.value = "";
  try {
    const snap = await api.startAiRepair({
      component,
      issueIds,
      customDescription: description.trim(),
      images: toAttachmentPayload(images),
    });
    state.value = snap;
    repairComponent.value = component;
    repairCustomDesc.value = "";
    repairSelectedIssueId.value = null;
    repairImages.value = [];
    liveInputText.value = "";
    liveImages.value = [];
    repairAuditOpen.value = false;
    repairMinimized.value = false;
    repairView.value = "live";
    reschedulePoll(350);
  } catch (err) {
    repairInputError.value = formatError(err);
  } finally {
    repairActionBusy.value = false;
  }
}

function startRepairFromComposer() {
  void startRepairSession(
    repairComponent.value,
    repairCustomDesc.value,
    repairSelectedIssueId.value ? [repairSelectedIssueId.value] : [],
    repairImages.value
  );
}

function onComposerKeydown(ev: KeyboardEvent) {
  if ((ev.metaKey || ev.ctrlKey) && ev.key === "Enter") {
    ev.preventDefault();
    startRepairFromComposer();
  }
}

async function submitAskOption(opt: RepairQuestionOption) {
  if (repairActionBusy.value) return;
  repairActionBusy.value = true;
  repairInputError.value = "";
  try {
    const snap = await api.replyAiRepair({
      optionId: opt.id,
      optionLabel: opt.label,
      text: liveInputText.value.trim(),
      images: toAttachmentPayload(liveImages.value),
    });
    state.value = snap;
    liveInputText.value = "";
    liveImages.value = [];
    reschedulePoll(350);
  } catch (err) {
    repairInputError.value = formatError(err);
  } finally {
    repairActionBusy.value = false;
  }
}

async function submitLiveCapsule() {
  const clean = liveInputText.value.trim();
  if (!clean && liveImages.value.length === 0) return;
  if (repairActionBusy.value) return;

  if (repairDisplayMode.value === "asking") {
    repairActionBusy.value = true;
    repairInputError.value = "";
    try {
      const snap = await api.replyAiRepair({
        text: clean,
        images: toAttachmentPayload(liveImages.value),
      });
      state.value = snap;
      liveInputText.value = "";
      liveImages.value = [];
      reschedulePoll(350);
    } catch (err) {
      repairInputError.value = formatError(err);
    } finally {
      repairActionBusy.value = false;
    }
    return;
  }

  if (repairDisplayMode.value === "healing") {
    repairActionBusy.value = true;
    repairInputError.value = "";
    try {
      const snap = await api.noteAiRepair({
        text: clean,
        images: toAttachmentPayload(liveImages.value),
        reorient: false,
      });
      state.value = snap;
      liveInputText.value = "";
      liveImages.value = [];
      reschedulePoll(350);
    } catch (err) {
      repairInputError.value = formatError(err);
    } finally {
      repairActionBusy.value = false;
    }
    return;
  }

  // 完成/失败态：在底部直接补充继续修同一组件
  await startRepairSession(activeRepairTarget.value, clean, [], liveImages.value);
}

async function triggerReorient() {
  if (repairActionBusy.value) return;
  repairActionBusy.value = true;
  repairInputError.value = "";
  try {
    const snap = await api.reorientAiRepair();
    state.value = snap;
    repairPulseId.value = activeRepairTarget.value;
    if (repairPulseTimer) clearTimeout(repairPulseTimer);
    repairPulseTimer = setTimeout(() => {
      repairPulseId.value = null;
    }, 680);
    reschedulePoll(350);
  } catch (err) {
    repairInputError.value = formatError(err);
  } finally {
    repairActionBusy.value = false;
  }
}

async function stopOrFinishRepair() {
  if (!repairIsActive.value) {
    exitRepairToHome();
    return;
  }
  if (repairActionBusy.value) return;
  repairActionBusy.value = true;
  try {
    const snap = await api.cancelAiRepair();
    state.value = snap;
    reschedulePoll(250);
  } catch (err) {
    repairInputError.value = formatError(err);
  } finally {
    repairActionBusy.value = false;
  }
}

async function openTarget(app: "orca" | "ccswitch") {
  errorText.value = "";
  try {
    await api.openApp(app);
    if (app === "orca" && rawOrcaWalletStatus.value === "pending") {
      void refresh();
      reschedulePoll(450);
    }
  } catch (err) {
    errorText.value = formatError(err);
  }
}

async function restoreConfigs() {
  if (busy.value || state.value?.running) return;
  if (!confirmingRestore.value) {
    confirmingRestore.value = true;
    setTimeout(() => {
      confirmingRestore.value = false;
    }, 4000);
    return;
  }
  confirmingRestore.value = false;
  busy.value = true;
  errorText.value = "";
  try {
    state.value = await api.restoreConfigs();
    showToast("已恢复安装前原配置");
  } catch (err) {
    errorText.value = formatError(err);
  } finally {
    busy.value = false;
  }
}

function toggleCategory(id: string) {
  const idx = feedbackCategories.value.indexOf(id);
  if (idx >= 0) {
    feedbackCategories.value.splice(idx, 1);
  } else {
    feedbackCategories.value.push(id);
  }
}

function revokeFeedbackImageUrl(url: string) {
  if (url.startsWith("blob:")) {
    URL.revokeObjectURL(url);
  }
}

function clearFeedbackImages() {
  feedbackDraftVersion++;
  for (const img of feedbackImages.value) {
    revokeFeedbackImageUrl(img.previewUrl);
  }
  feedbackImages.value = [];
  feedbackPreviewIndex.value = null;
  draggingFeedbackImgIdx.value = null;
  dragOverFeedbackImgIdx.value = null;
  feedbackImageNotice.value = "";
}

function onFeedbackPaste(ev: ClipboardEvent) {
  if (feedbackBusy.value || handledPasteEvents.has(ev)) return;
  const files = extractClipboardImageFiles(ev.clipboardData);
  if (files.length === 0) return;
  handledPasteEvents.add(ev);
  ev.preventDefault();
  void appendFeedbackImageFiles(files);
}

function onFeedbackComposerDragOver(ev: DragEvent) {
  if (feedbackBusy.value || draggingFeedbackImgIdx.value !== null) return;
  const types = ev.dataTransfer?.types;
  if (types && Array.from(types).includes("Files")) {
    feedbackDragOver.value = true;
  }
}

function onFeedbackComposerDragLeave(ev: DragEvent) {
  const current = ev.currentTarget as HTMLElement | null;
  const related = ev.relatedTarget as Node | null;
  if (current && related && current.contains(related)) return;
  feedbackDragOver.value = false;
}

function onFeedbackComposerDrop(ev: DragEvent) {
  feedbackDragOver.value = false;
  if (feedbackBusy.value || draggingFeedbackImgIdx.value !== null) return;
  const files = ev.dataTransfer?.files ? Array.from(ev.dataTransfer.files) : [];
  const imageFiles = files.filter(
    (f) => f.type.toLowerCase().startsWith("image/") || /\.(png|jpe?g|webp|bmp|gif|tiff?)$/i.test(f.name)
  );
  if (imageFiles.length > 0) {
    void appendFeedbackImageFiles(imageFiles);
  }
}

async function appendFeedbackImageFiles(files: File[]) {
  if (files.length === 0) return;
  const version = feedbackDraftVersion;
  feedbackImageNotice.value = "";
  const plan = planFeedbackImageSlots(feedbackImages.value.length, files.length, MAX_FEEDBACK_IMAGES);
  const toProcess = files.slice(0, plan.acceptedCount);

  for (const file of toProcess) {
    if (feedbackImages.value.length >= MAX_FEEDBACK_IMAGES) {
      feedbackImageNotice.value = `最多只能添加 ${MAX_FEEDBACK_IMAGES} 张图片，可先删除不需要的图片后再粘贴`;
      return;
    }
    try {
      const prepared = await prepareFeedbackImage(file, feedbackImages.value.length + 1);
      // 图片解码期间可能已经切换账号或提交反馈，不能加入下一份草稿。
      if (version !== feedbackDraftVersion) return;
      if (feedbackImages.value.length >= MAX_FEEDBACK_IMAGES) {
        feedbackImageNotice.value = `最多只能添加 ${MAX_FEEDBACK_IMAGES} 张图片，可先删除不需要的图片后再粘贴`;
        return;
      }
      const currentTotalBytes = feedbackImages.value.reduce((acc, item) => acc + item.size, 0);
      if (currentTotalBytes + prepared.size > MAX_FEEDBACK_TOTAL_IMAGE_BYTES) {
        feedbackImageNotice.value = "附带图片总大小超过 4 MB 上限，可先删除部分图片后再粘贴";
        return;
      }
      const previewUrl = URL.createObjectURL(prepared.blob);
      feedbackImageSeq += 1;
      feedbackImages.value.push({
        id: `fb-img-${feedbackImageSeq}`,
        name: prepared.name,
        mimeType: prepared.mimeType,
        size: prepared.size,
        blob: prepared.blob,
        previewUrl,
      });
    } catch (err) {
      if (version !== feedbackDraftVersion) return;
      feedbackImageNotice.value = formatError(err);
    }
  }

  if (plan.overflowed) {
    feedbackImageNotice.value = `最多只能添加 ${MAX_FEEDBACK_IMAGES} 张图片，可先删除不需要的图片后再粘贴`;
  }
}

function removeFeedbackImage(index: number) {
  if (feedbackBusy.value || index < 0 || index >= feedbackImages.value.length) return;
  const [removed] = feedbackImages.value.splice(index, 1);
  if (removed) {
    revokeFeedbackImageUrl(removed.previewUrl);
  }
  feedbackImageNotice.value = "";
  if (feedbackPreviewIndex.value !== null) {
    if (feedbackImages.value.length === 0) {
      feedbackPreviewIndex.value = null;
    } else if (feedbackPreviewIndex.value >= feedbackImages.value.length) {
      feedbackPreviewIndex.value = feedbackImages.value.length - 1;
    }
  }
}

function moveFeedbackImage(fromIndex: number, toIndex: number) {
  if (feedbackBusy.value) return;
  if (
    fromIndex === toIndex ||
    fromIndex < 0 ||
    toIndex < 0 ||
    fromIndex >= feedbackImages.value.length ||
    toIndex >= feedbackImages.value.length
  ) {
    return;
  }
  const activeId = activeFeedbackPreviewImage.value?.id ?? null;
  feedbackImages.value = reorderItems(feedbackImages.value, fromIndex, toIndex);
  if (activeId) {
    const nextIdx = feedbackImages.value.findIndex((item) => item.id === activeId);
    feedbackPreviewIndex.value = nextIdx >= 0 ? nextIdx : null;
  }
}

function onFeedbackThumbDragStart(index: number, ev: DragEvent) {
  if (feedbackBusy.value) return;
  draggingFeedbackImgIdx.value = index;
  dragOverFeedbackImgIdx.value = index;
  if (ev.dataTransfer) {
    ev.dataTransfer.effectAllowed = "move";
    try {
      ev.dataTransfer.setData("text/plain", String(index));
    } catch {
      // 某些 WebView 禁止写入自定义拖拽数据
    }
  }
}

function onFeedbackThumbDragOver(index: number, ev: DragEvent) {
  if (draggingFeedbackImgIdx.value === null) return;
  ev.preventDefault();
  if (ev.dataTransfer) {
    ev.dataTransfer.dropEffect = "move";
  }
  dragOverFeedbackImgIdx.value = index;
}

function onFeedbackThumbDragLeave(index: number) {
  if (dragOverFeedbackImgIdx.value === index) {
    dragOverFeedbackImgIdx.value = null;
  }
}

function onFeedbackThumbDrop(targetIndex: number, ev: DragEvent) {
  const sourceIndex = draggingFeedbackImgIdx.value;
  if (sourceIndex === null) return;
  ev.preventDefault();
  ev.stopPropagation();
  moveFeedbackImage(sourceIndex, targetIndex);
  draggingFeedbackImgIdx.value = null;
  dragOverFeedbackImgIdx.value = null;
}

function onFeedbackThumbDragEnd() {
  draggingFeedbackImgIdx.value = null;
  dragOverFeedbackImgIdx.value = null;
}

function openFeedbackPreview(index: number) {
  if (index < 0 || index >= feedbackImages.value.length) return;
  feedbackPreviewIndex.value = index;
}

function closeFeedbackPreview() {
  feedbackPreviewIndex.value = null;
}

function stepFeedbackPreview(delta: number) {
  const total = feedbackImages.value.length;
  if (total <= 1 || feedbackPreviewIndex.value === null) return;
  feedbackPreviewIndex.value = (feedbackPreviewIndex.value + delta + total) % total;
}

function resetFeedback() {
  showFeedback.value = false;
  feedbackTotp.value = "";
  feedbackError.value = "";
  feedbackDesc.value = "";
  feedbackCategories.value = [];
  feedbackPlatform.value = "";
  feedbackReceiptId.value = "";
  clearFeedbackImages();
}

function openFeedbackModal() {
  if (!isLoggedIn.value && !loginFeedbackAllowed.value) return;
  showFeedback.value = true;
  feedbackError.value = "";
  feedbackImageNotice.value = "";
  if (loginFeedbackAllowed.value) return;
  const failedRow = state.value?.rows.find((r) => r.status === "failed");
  if (!feedbackPlatform.value && failedRow) {
    feedbackPlatform.value = failedRow.id;
  }
  if (feedbackCategories.value.length === 0 && (state.value?.hasFailure || errorText.value)) {
    const isConnectFailure = Boolean(
      failedRow && /(连接|模型验证|探针|检查)/.test(failedRow.detail)
    );
    feedbackCategories.value = [isConnectFailure ? "客户端连接" : "下载与安装"];
  }
}

async function sendFeedback() {
  if (feedbackBusy.value) return;
  const fromLogin = loginFeedbackAllowed.value;
  if (!fromLogin && !isLoggedIn.value) return;
  const version = feedbackDraftVersion;
  feedbackBusy.value = true;
  feedbackError.value = "";
  feedbackReceiptId.value = "";
  try {
    let encodedImages: FeedbackImageAttachment[] | undefined;
    if (feedbackImages.value.length > 0) {
      encodedImages = await Promise.all(
        feedbackImages.value.map(async (img) => ({
          name: img.name,
          mimeType: img.mimeType,
          dataBase64: await blobToBase64(img.blob),
        }))
      );
    }
    if (version !== feedbackDraftVersion) return;
    const request = {
      platform: feedbackPlatform.value || null,
      categories: feedbackCategories.value,
      description: feedbackDesc.value.trim(),
      ...(encodedImages ? { images: encodedImages } : {}),
    };
    const receipt = fromLogin
      ? await api.submitLoginFeedback({
          email: emailInput.value.trim(),
          password: passwordInput.value,
          totpCode: feedbackNeedsCode.value ? feedbackTotp.value.trim() : null,
        }, request)
      : await api.submitFeedback(request);
    if (version !== feedbackDraftVersion) return;
    feedbackReceiptId.value = receipt.id;
    feedbackDesc.value = "";
    clearFeedbackImages();
  } catch (err) {
    if (version !== feedbackDraftVersion) return;
    const { code } = parseLoginError(err);
    if (fromLogin && (code === "TOTP_REQUIRED" || code === "TOTP_INVALID")) {
      needTotp.value = true;
    }
    feedbackError.value = formatError(err);
  } finally {
    feedbackTotp.value = "";
    feedbackBusy.value = false;
  }
}

async function copyText(text: string, label: string) {
  try {
    await writeText(text);
    copiedHint.value = label;
    showToast(label === "dir" ? "已复制安装目录" : label === "logs" ? "已复制运行日志" : "已复制");
    setTimeout(() => {
      if (copiedHint.value === label) copiedHint.value = "";
    }, 2000);
  } catch {
    // 忽略剪贴板权限异常
  }
}
</script>

<template>
  <main
    class="shell"
    :class="{ 'is-failed-ambient': visualStage === 'failed' }"
    :data-mood="shellMood"
  >
    <!-- 流动环境极光（托出液态玻璃质感） -->
    <div class="ambient-layer" aria-hidden="true">
      <span class="ambient-blob blob-a" />
      <span class="ambient-blob blob-b" />
      <span class="ambient-blob blob-c" />
      <span class="ambient-tint tint-failed" />
      <span class="ambient-tint tint-healing" />
      <span class="ambient-tint tint-asking" />
      <span class="ambient-tint tint-success" />
    </div>

    <!-- 悬浮轻提示 -->
    <div class="toast-float" :class="{ show: Boolean(toastText) }" role="status" aria-live="polite">
      {{ toastText }}
    </div>

    <div class="canvas" :inert="showFeedback">
      <!-- 极简顶栏：全屏唯一 TokenMatrix 品牌标识 -->
      <header class="topbar">
        <div class="topbar-left">
          <BrandLogo size="sm" />
          <span v-if="state?.stubBundle" class="stub-tag">测试</span>
        </div>

        <div class="topbar-right">
          <template v-if="!isLoggedIn">
            <button
              type="button"
              class="glass-pill top-text-pill"
              @click="openWebsite('home')"
            >
              <span>官网</span>
              <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6" />
                <polyline points="15 3 21 3 21 9" />
                <line x1="10" y1="14" x2="21" y2="3" />
              </svg>
            </button>
          </template>
          <template v-else-if="repairDisplayMode === 'pick'">
            <button
              type="button"
              class="glass-pill top-action-pill"
              @click="exitRepairToHome"
            >
              返回
            </button>
          </template>
          <template v-else-if="repairView === 'live' && !repairMinimized">
            <button
              v-if="repairIsActive"
              type="button"
              class="glass-pill top-action-pill"
              @click="repairMinimized = true"
            >
              收起
            </button>
            <button
              type="button"
              class="glass-pill top-action-pill"
              :class="{ 'is-danger': repairIsActive }"
              :disabled="repairActionBusy"
              @click="stopOrFinishRepair"
            >
              {{ repairIsActive ? "停止" : "完成" }}
            </button>
          </template>
          <template v-else>
            <div
              class="account-menu-wrap"
              :class="{ 'menu-open': showAccountMenu }"
              @click.stop
            >
              <button
                type="button"
                class="glass-pill acct-pill"
                :title="accountLabel"
                :aria-expanded="showAccountMenu"
                aria-label="账号菜单"
                @click="showAccountMenu = !showAccountMenu"
              >
                <span class="avatar-dot" aria-hidden="true">{{ accountInitial }}</span>
                <span class="acct-text">{{ accountLabel }}</span>
              </button>
              <div class="acct-hover-tip" role="tooltip">{{ accountLabel }}</div>
              <div v-if="showAccountMenu" class="glass-popover account-popover" role="menu">
                <div class="popover-email" :title="accountLabel">{{ accountLabel }}</div>
                <button
                  type="button"
                  class="popover-item"
                  role="menuitem"
                  @click="openWebsite('/console/center')"
                >
                  <span>官网控制台</span>
                  <span aria-hidden="true">↗</span>
                </button>
                <button
                  type="button"
                  class="popover-item"
                  role="menuitem"
                  @click="openRechargeFromWorkspace('install')"
                >
                  <span>模型钱包充值</span>
                  <span aria-hidden="true">↗</span>
                </button>
                <div class="popover-sep" />
                <button
                  type="button"
                  class="popover-item"
                  role="menuitem"
                  :disabled="busy || state?.running"
                  @click="logout"
                >
                  <span>切换 / 退出账号</span>
                </button>
              </div>
            </div>
          </template>
        </div>
      </header>

      <!-- 新版本在线升级横幅（后台静默下载不打断使用，下好一键重启即切新版） -->
      <section
        v-if="showUpdateBanner && updateInfo"
        class="glass-surface update-banner"
        :class="{ 'is-ready': updatePhase === 'readyToRestart', 'is-error': updatePhase === 'failed' }"
        role="status"
        aria-live="polite"
      >
        <div class="update-banner-main">
          <div class="update-banner-title">
            <template v-if="updatePhase === 'downloading'">
              <span>正在后台下载 v{{ updateTargetVersion }}</span>
              <span class="update-cur-tag">{{ updatePercentValue }}%</span>
            </template>
            <template v-else-if="updatePhase === 'verifying'">
              <span>正在安全校验 v{{ updateTargetVersion }}</span>
            </template>
            <template v-else-if="updatePhase === 'readyToRestart'">
              <span>v{{ updateTargetVersion }} 已准备就绪</span>
              <span class="update-cur-tag">已验签</span>
            </template>
            <template v-else-if="updatePhase === 'applying'">
              <span>正在切换至 v{{ updateTargetVersion }}…</span>
            </template>
            <template v-else-if="updatePhase === 'failed'">
              <span>在线升级未完成</span>
              <span class="update-cur-tag">v{{ updateTargetVersion }}</span>
            </template>
            <template v-else>
              <span>安装器有新版本 v{{ updateInfo.latestVersion }}</span>
              <span class="update-cur-tag">v{{ updateInfo.currentVersion }}</span>
              <span v-if="updateSizeLabel" class="update-cur-tag">{{ updateSizeLabel }}</span>
            </template>
          </div>

          <div v-if="updatePhase === 'downloading'" class="update-progress-track" aria-hidden="true">
            <div class="update-progress-fill" :style="{ width: `${updatePercentValue}%` }" />
          </div>

          <div class="update-banner-desc">
            <template v-if="updatePhase === 'downloading'">
              不影响当前操作<template v-if="updateProgressMeta"> · {{ updateProgressMeta }}</template>
            </template>
            <template v-else-if="updatePhase === 'verifying'">
              正在校验安装包完整性与系统数字签名…
            </template>
            <template v-else-if="updatePhase === 'readyToRestart'">
              <template v-if="updateState?.canApplyInPlace === false">
                {{ updateState?.inPlaceBlockReason || "安装包已校验完成，点击直接打开安装包完成替换" }}
              </template>
              <template v-else-if="isTaskBusyForRestart">
                当前安装/修复正在进行，完成后即可一键重启升级
              </template>
              <template v-else>
                点击立即重启自动替换并打开新版，全程无需手动安装
              </template>
            </template>
            <template v-else-if="updatePhase === 'applying'">
              即将自动关闭并拉起新版本窗口，请稍候…
            </template>
            <template v-else-if="updatePhase === 'failed'">
              {{ updateState?.error || "下载或校验中断，可重试在线升级或改用浏览器下载" }}
            </template>
            <template v-else-if="updateBrowserFallbackOpened">
              {{ updateBrowserFallbackDesc }}
            </template>
            <template v-else>
              建议安装新版，升级过程不影响已有配置
            </template>
          </div>

          <div
            v-if="updateBrowserFallbackOpened && updateBrowserFallbackNote"
            class="update-banner-note"
          >
            {{ updateBrowserFallbackNote }}
          </div>
        </div>

        <div class="update-banner-actions">
          <template v-if="updatePhase === 'downloading'">
            <button
              type="button"
              class="btn-glass-subtle"
              :disabled="updateActionBusy"
              @click="cancelOnlineUpdate"
            >
              取消
            </button>
          </template>
          <template v-else-if="updatePhase === 'verifying' || updatePhase === 'applying'">
            <span class="update-cur-tag">处理中…</span>
          </template>
          <template v-else-if="updatePhase === 'readyToRestart'">
            <button
              type="button"
              class="btn-glass-accent"
              :disabled="updateActionBusy || isTaskBusyForRestart"
              @click="applyOnlineUpdate"
            >
              {{ updateState?.canApplyInPlace === false ? "打开安装包" : "立即重启升级" }}
            </button>
            <button
              type="button"
              class="icon-close"
              aria-label="稍后重启"
              title="稍后重启"
              @click="updateDismissed = true"
            >
              ×
            </button>
          </template>
          <template v-else-if="updatePhase === 'failed'">
            <button
              type="button"
              class="btn-glass-accent"
              :disabled="updateActionBusy"
              @click="startOnlineUpdate"
            >
              重试升级
            </button>
            <button
              type="button"
              class="btn-glass-subtle"
              @click="downloadUpdateFallback"
            >
              浏览器下载 ↗
            </button>
            <button
              type="button"
              class="icon-close"
              aria-label="关闭提示"
              title="关闭提示"
              @click="cancelOnlineUpdate"
            >
              ×
            </button>
          </template>
          <template v-else>
            <button
              type="button"
              class="btn-glass-accent"
              :disabled="updateActionBusy"
              @click="startOnlineUpdate"
            >
              立即升级
            </button>
            <button
              type="button"
              class="btn-glass-subtle"
              aria-label="稍后"
              @click="updateDismissed = true"
            >
              稍后
            </button>
          </template>
        </div>
      </section>

      <!-- 更新说明与环境同步卡片（纯只读探测 + 用户显式确认，杜绝后台静默安装） -->
      <section
        v-if="postUpgradeNotice"
        class="glass-surface update-banner post-upgrade-banner"
        :class="{
          'is-ready': postUpgradeNotice.reconcileStatus === 'completed',
          'is-warn':
            postUpgradeNotice.reconcileStatus === 'pendingConfirm' ||
            postUpgradeNotice.reconcileStatus === 'deferred' ||
            postUpgradeNotice.reconcileStatus === 'needsAttention',
        }"
        role="status"
        aria-live="polite"
      >
        <div class="post-upgrade-head">
          <div class="update-banner-title">
            <span>{{ postUpgradeTitle }}</span>
            <span v-if="postUpgradeNotice.toVersion" class="update-ver-pill">
              v{{ postUpgradeNotice.toVersion }}
            </span>
          </div>
          <button
            v-if="postUpgradeNotice.reconcileStatus !== 'running'"
            type="button"
            class="icon-close"
            aria-label="关闭升级提示"
            title="关闭升级提示"
            @click="dismissPostUpgradeNoticeAction"
          >
            ×
          </button>
        </div>

        <ul v-if="postUpgradeDisplayItems.length > 0" class="update-banner-list">
          <li
            v-for="(item, idx) in postUpgradeDisplayItems"
            :key="`${idx}-${item}`"
            class="update-banner-list-item"
            :class="{ 'is-done': postUpgradeNotice.reconcileStatus === 'completed' }"
          >
            <span class="update-list-marker" aria-hidden="true">
              {{ postUpgradeNotice.reconcileStatus === 'completed' ? '✓' : '·' }}
            </span>
            <span>{{ item }}</span>
          </li>
        </ul>

        <div
          v-if="
            postUpgradeNotice.reconcileStatus === 'pendingConfirm' ||
            postUpgradeNotice.reconcileStatus === 'deferred' ||
            postUpgradeNotice.reconcileStatus === 'needsAttention' ||
            postUpgradeNotice.reconcileStatus === 'running'
          "
          class="post-upgrade-actions"
        >
          <template v-if="postUpgradeNotice.reconcileStatus === 'running'">
            <span class="update-running-chip">
              <span class="spinner update-inline-spinner" aria-hidden="true" />
              <span>正在同步中…</span>
            </span>
          </template>
          <template v-else-if="postUpgradeNotice.reconcileStatus === 'pendingConfirm'">
            <button
              type="button"
              class="btn-glass-accent"
              :disabled="isInstallOrUpdateBusy"
              @click="applyDeferredReconcileAction"
            >
              立即同步
            </button>
            <button
              type="button"
              class="btn-glass-subtle"
              :disabled="isUpdateReconciling"
              @click="dismissPostUpgradeNoticeAction"
            >
              稍后
            </button>
          </template>
          <template v-else>
            <button
              type="button"
              class="btn-glass-accent"
              :disabled="isInstallOrUpdateBusy"
              @click="applyDeferredReconcileAction"
            >
              {{ isUpdateReconciling ? "正在更新中…" : "一键应用" }}
            </button>
            <button
              type="button"
              class="btn-glass-subtle"
              :disabled="isUpdateReconciling"
              @click="dismissPostUpgradeNoticeAction"
            >
              稍后
            </button>
          </template>
        </div>
      </section>

      <!-- 阶段 1：极简液态玻璃登录 -->
      <section v-if="!isLoggedIn" key="login" class="stage login-stage view-enter">
        <div class="glass-surface login-box">
          <h1 class="login-heading">登录账号</h1>

          <form class="login-form" novalidate @submit.prevent="onLoginFormSubmit">
            <div class="field">
              <input
                ref="emailInputRef"
                v-model="emailInput"
                type="email"
                class="glass-input"
                autocomplete="email"
                placeholder="邮箱"
                :disabled="busy"
              />
            </div>

            <div class="field">
              <input
                v-model="passwordInput"
                :type="showPassword ? 'text' : 'password'"
                class="glass-input has-suffix"
                autocomplete="current-password"
                placeholder="密码"
                :disabled="busy"
              />
              <button
                type="button"
                class="pwd-toggle"
                :aria-label="showPassword ? '隐藏密码' : '显示密码'"
                @click="showPassword = !showPassword"
              >
                <svg v-if="!showPassword" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="M2.5 12s3.5-6.5 9.5-6.5 9.5 6.5 9.5 6.5-3.5 6.5-9.5 6.5S2.5 12 2.5 12Z" />
                  <circle cx="12" cy="12" r="3" />
                </svg>
                <svg v-else viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="M3 3l18 18" />
                  <path d="M10.6 10.6a2 2 0 0 0 2.8 2.8" />
                  <path d="M9.9 5.2A10.4 10.4 0 0 1 12 5c6 0 9.5 7 9.5 7a16.8 16.8 0 0 1-3.1 4.1" />
                  <path d="M6.4 6.4A16.5 16.5 0 0 0 2.5 12s3.5 7 9.5 7a9.7 9.7 0 0 0 4.6-1.1" />
                </svg>
              </button>
            </div>

            <div v-if="needTotp" class="field">
              <input
                ref="totpInputRef"
                v-model="totpInput"
                type="text"
                inputmode="numeric"
                autocomplete="one-time-code"
                maxlength="6"
                class="glass-input is-mono"
                placeholder="6 位两步验证码"
                :disabled="busy"
              />
            </div>

            <div
              v-if="loginRechargePrompt"
              class="msg-banner is-warn recharge-banner"
              role="status"
              aria-live="polite"
            >
              <span>
                {{
                  loginRechargePrompt.openedBrowser
                    ? loginPromptIsSubscriptionLimit
                      ? "开启模型钱包超额使用或待窗口恢复后切回此窗口，将自动继续登录"
                      : loginPromptUsesSubscriptionAction
                        ? "完成订阅或充值后切回此窗口，将自动继续登录"
                        : "完成充值后切回此窗口，将自动继续登录"
                    : loginRechargePrompt.message
                }}
              </span>
            </div>

            <div v-else-if="errorText" class="msg-banner is-error" role="alert">
              <span>{{ errorText }}</span>
              <button
                v-if="errorActionPath"
                type="button"
                class="msg-action"
                @click="openWebsite(errorActionPath)"
              >
                前往官网 ↗
              </button>
            </div>

            <template v-if="loginRechargePrompt">
              <button
                type="button"
                class="liquid-cta is-full is-recharge"
                :disabled="busy"
                @click="openRechargeFromLogin"
              >
                <span>
                  {{
                    loginPromptIsSubscriptionLimit
                      ? "前往官网管理订阅 ↗"
                      : loginPromptUsesSubscriptionAction
                        ? "前往官网开通订阅 ↗"
                        : "前往官网充值 ↗"
                  }}
                </span>
              </button>
              <button
                type="button"
                class="glass-pill recharge-resume-btn"
                :disabled="!canSubmitLogin"
                @click="submitLogin({ fromRechargeResume: true })"
              >
                <span v-if="busy" class="spinner is-dark" aria-hidden="true" />
                <span>
                  {{
                    busy
                      ? loginPromptUsesSubscriptionAction
                        ? "正在确认订阅状态..."
                        : "正在确认充值状态..."
                      : loginPromptIsSubscriptionLimit
                        ? "已开启或恢复，继续登录"
                        : loginPromptUsesSubscriptionAction
                          ? "我已完成，继续登录"
                          : "我已充值，继续登录"
                  }}
                </span>
              </button>
            </template>

            <button
              v-else
              type="submit"
              class="liquid-cta is-full"
              :disabled="!canSubmitLogin"
            >
              <span v-if="busy" class="spinner" aria-hidden="true" />
              <span>{{ busy ? "登录中..." : "登录" }}</span>
            </button>
          </form>

          <div class="login-links">
            <button type="button" class="text-link is-brand" @click="openWebsite('register')">
              注册账号 ↗
            </button>
            <button type="button" class="text-link" @click="openWebsite('forgot')">
              忘记密码
            </button>
          </div>
        </div>
      </section>

      <!-- 阶段 2：扁平无框液态玻璃主舞台（5 枚官方大 Logo 作主角，原位变形支持 AI 交互修复） -->
      <section
        v-else-if="state"
        key="workspace"
        class="stage workspace-stage view-enter"
        :class="{ 'is-drawer-open': repairDisplayMode === 'home' && (showDetails || showLogs) }"
      >
        <div v-if="errorText" class="msg-banner is-error stage-error" role="alert">
          <span>{{ errorText }}</span>
        </div>

        <!-- 5 枚官方大号图标阵列（主屏 / 选工具 / 诊疗聚焦 / 问询 / 完成水球弹跳共用同一物理锚点） -->
        <div
          class="logo-dock"
          :class="{
            'is-pick-mode': repairDisplayMode === 'pick',
            'is-focused-mode': repairDisplayMode === 'healing' || repairDisplayMode === 'asking',
          }"
          role="list"
          aria-label="组件状态"
        >
          <div v-for="(row, idx) in orderedRows" :key="row.id" class="orb-slot">
            <button
              type="button"
              role="listitem"
              class="logo-orb"
              :class="[
                dockOrbStateClass(row),
                {
                  'water-bounce': bouncingMap[row.id],
                  'is-repair-pulse': repairPulseId === row.id,
                },
              ]"
              :style="{ '--i': idx }"
              :title="dockOrbTooltip(row)"
              :aria-label="dockOrbTooltip(row)"
              @click="onDockOrbClick(row)"
            >
              <span class="aurora-ring" aria-hidden="true" />
              <span class="water-ripple" aria-hidden="true" />
              <span class="water-ripple-2" aria-hidden="true" />
              <span
                class="engine-pill-tag"
                :class="{
                  show:
                    (repairDisplayMode === 'healing' || repairDisplayMode === 'asking') &&
                    row.id === activeRepairTarget,
                  'is-claude': isClaudeEngine && repairDisplayMode !== 'asking',
                  'is-asking': repairDisplayMode === 'asking',
                }"
                aria-hidden="true"
              >
                <span class="engine-dot" />
                <span>{{
                  repairDisplayMode === "asking" ? `${shortEngineName} 提问` : shortEngineName
                }}</span>
              </span>
              <span class="logo-mark-box">
                <PlatformMark :platform="row.id" />
              </span>
              <span
                class="drop-badge"
                :class="[dockBadgeKind(row) ? `show is-${dockBadgeKind(row)}` : '']"
                aria-hidden="true"
              >
                <svg v-if="dockBadgeKind(row) === 'ok'" width="10" height="10" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2.8" stroke-linecap="round" stroke-linejoin="round">
                  <path d="M3.5 8.5 6.8 11.8 12.8 4.8" />
                </svg>
                <svg v-else-if="dockBadgeKind(row) === 'alt'" width="10" height="10" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round">
                  <path d="M4 6h8l-2-2M12 10H4l2 2" />
                </svg>
                <svg v-else-if="dockBadgeKind(row) === 'upgrade'" width="10" height="10" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round">
                  <path d="M8 12V4M4.8 7.2 8 4l3.2 3.2" />
                </svg>
                <svg v-else-if="dockBadgeKind(row) === 'fail'" width="10" height="10" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round">
                  <path d="M8 4v4.5" />
                  <circle cx="8" cy="11.5" r="0.8" fill="currentColor" />
                </svg>
                <span v-else-if="dockBadgeKind(row) === 'ai'">✦</span>
                <span v-else-if="dockBadgeKind(row) === 'ask'">?</span>
              </span>
            </button>
            <span
              class="orb-caption"
              :class="{
                show: repairDisplayMode === 'pick',
                active: repairDisplayMode === 'pick' && row.id === repairComponent,
              }"
            >
              {{ TOOL_SHORT_TITLES[row.id] || row.title }}
            </span>
          </div>
        </div>

        <!-- 视图 A：AI 修复极简报错输入浮舱（严格 v4 极简克制设计） -->
        <div v-if="repairDisplayMode === 'pick'" class="composer-wrap">
          <div
            class="paste-composer"
            :class="{ 'is-drag': repairDragOver }"
            @dragover.prevent="repairDragOver = true"
            @dragleave.prevent="repairDragOver = false"
            @drop.prevent="onRepairDrop"
          >
            <div class="composer-head">
              <span class="composer-title">AI修复</span>
              <span class="composer-target-tag">{{ repairComponentLabel }}</span>
              <span class="composer-billing-note">按实际模型用量计费</span>
            </div>

            <textarea
              ref="composerTextareaRef"
              v-model="repairCustomDesc"
              class="composer-textarea"
              :class="{ 'has-code': isComposerCodeLike }"
              maxlength="4000"
              placeholder="粘贴报错信息，可粘贴截图"
              @keydown="onComposerKeydown"
            />

            <div class="composer-footer">
              <div class="composer-left">
                <input
                  ref="repairFileInputRef"
                  type="file"
                  accept="image/png,image/jpeg,image/webp"
                  multiple
                  hidden
                  @change="onRepairFileSelect"
                />
                <button
                  type="button"
                  class="icon-tool-btn"
                  title="添加截图"
                  aria-label="添加截图"
                  :disabled="repairImages.length >= MAX_REPAIR_IMAGES"
                  @click="repairFileInputRef?.click()"
                >
                  <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <rect x="3" y="5" width="18" height="14" rx="3" />
                    <circle cx="8.5" cy="10.5" r="1.5" />
                    <path d="m21 15-4.5-4.5L9 18" />
                  </svg>
                </button>

                <span
                  v-for="(img, idx) in repairImages"
                  :key="idx"
                  class="shot-mini"
                  :title="img.name"
                >
                  <img :src="img.previewUrl" :alt="img.name" class="shot-mini-img" />
                  <button
                    type="button"
                    class="shot-mini-rm"
                    aria-label="移除截图"
                    @click="removeRepairImage(idx)"
                  >
                    ×
                  </button>
                </span>
              </div>

              <button
                type="button"
                class="composer-go-btn"
                :disabled="repairActionBusy || state.running"
                @click="startRepairFromComposer"
              >
                <span v-if="repairActionBusy" class="spinner" aria-hidden="true" />
                <span v-else aria-hidden="true">✦</span>
                <span>开始修复</span>
              </button>
            </div>
          </div>

          <div v-if="repairInputError" class="msg-banner is-error repair-inline-err" role="alert">
            <span>{{ repairInputError }}</span>
          </div>

          <div v-if="softRepairHints.length > 0" class="soft-prompts">
            <button
              v-for="item in softRepairHints"
              :key="item.label"
              type="button"
              class="soft-chip"
              :class="{ active: repairCustomDesc.trim() === item.label }"
              @click="applySoftHint(item)"
            >
              {{ item.label }}
            </button>
          </div>
        </div>

        <!-- 视图 B：AI 修复实况舞台（诊疗中 / 问询浮岛 / 修复完成 / 失败续修） -->
        <template v-else-if="repairView === 'live' && !repairMinimized">
          <div class="repair-live-wrap">
            <button
              type="button"
              class="pulse-ticker-btn"
              :aria-expanded="repairAuditOpen"
              @click="repairAuditOpen = !repairAuditOpen"
            >
              <span
                class="pulse-dot"
                :class="[`kind-${repairTickerDotKind}`, { 'is-live': repairDisplayMode === 'healing' }]"
                aria-hidden="true"
              />
              <span :key="repairTickerText" class="ticker-line">{{ repairTickerText }}</span>
              <span
                class="ticker-meta"
                :class="{
                  'is-done': repairDisplayMode === 'success',
                  'has-change': repairDisplayMode !== 'success' && repairTouchedFiles.length > 0,
                }"
              >
                {{ repairTickerMeta }}
              </span>
              <svg
                class="chev-svg"
                :class="{ open: repairAuditOpen }"
                width="13"
                height="13"
                viewBox="0 0 16 16"
                fill="none"
                stroke="currentColor"
                stroke-width="2"
                stroke-linecap="round"
                stroke-linejoin="round"
                aria-hidden="true"
              >
                <path d="M4.5 6.5 8 10l3.5-3.5" />
              </svg>
            </button>

            <!-- 本机改动审计抽屉 -->
            <div class="drawer-shell" :class="{ open: repairAuditOpen }" :aria-hidden="!repairAuditOpen">
              <div class="drawer-inner" :inert="!repairAuditOpen">
                <div class="glass-surface audit-sheet">
                  <div class="audit-changes-bar">
                    <span class="audit-title">{{ repairTouchedFiles.length > 0 ? "已改" : "本机改动" }}</span>
                    <template v-if="repairTouchedFiles.length > 0">
                      <span
                        v-for="file in repairTouchedFiles"
                        :key="file"
                        class="file-chip"
                        :title="file"
                      >
                        ✎ {{ file }}
                      </span>
                    </template>
                    <span v-else class="audit-empty-tag">暂未改动</span>
                    <span class="backup-chip">
                      {{ repairTouchedFiles.length > 0 ? "已备份 .orig" : "自动备份 .orig" }}
                    </span>
                  </div>

                  <div ref="stepStreamRef" class="step-stream">
                    <div
                      v-for="step in repairSteps"
                      :key="step.id"
                      class="step-item"
                      :class="{
                        'is-write': step.kind === 'write',
                        'is-user': step.kind === 'user',
                      }"
                    >
                      <span class="step-badge" :class="step.kind">
                        {{ STEP_BADGE_LABELS[step.kind] || "记录" }}
                      </span>
                      <div class="step-body">
                        <div class="step-text">{{ step.text }}</div>
                        <div v-if="step.detail" class="step-cmd">{{ step.detail }}</div>
                      </div>
                      <span class="step-time">{{ formatStepClock(step.timestampMs) }}</span>
                    </div>
                    <div v-if="repairSteps.length === 0" class="audit-empty-steps">
                      正在准备诊断环境…
                    </div>
                  </div>
                </div>
              </div>
            </div>

            <!-- 问询浮岛（仅 waitingUser 态） -->
            <div
              v-if="repairDisplayMode === 'asking' && repairPendingQuestion"
              class="ask-island"
              role="region"
              aria-label="AI 提问确认"
            >
              <div class="ask-question">{{ repairPendingQuestion.question }}</div>
              <div v-if="repairPendingQuestion.options.length > 0" class="ask-options">
                <button
                  v-for="opt in repairPendingQuestion.options"
                  :key="opt.id"
                  type="button"
                  class="ask-opt-btn"
                  :class="{ 'is-rec': opt.recommended, 'is-warn': opt.danger }"
                  :disabled="repairActionBusy"
                  @click="submitAskOption(opt)"
                >
                  <span>{{ opt.label }}</span>
                  <span v-if="opt.recommended" class="rec-tag">推荐</span>
                </button>
              </div>
            </div>

            <!-- 修复成功极简摘要 -->
            <div v-if="repairDisplayMode === 'success'" class="done-summary" role="status">
              <div class="done-title">
                <span>✦ {{ repairComponentLabel }} 已修复</span>
                <span class="done-meta">
                  {{ shortEngineName }} · {{ repairElapsedFormatted }}
                </span>
              </div>
              <div
                v-if="
                  (repairedTargetRow?.modelProbes && repairedTargetRow.modelProbes.length > 0) ||
                  repairedTargetRow?.version ||
                  repairTouchedFiles.length > 0
                "
                class="probe-row"
              >
                <span v-if="repairedTargetRow?.version" class="probe-pill is-ok">
                  {{ repairedTargetRow.id }} {{ repairedTargetRow.version }} ✓
                </span>
                <span
                  v-for="probe in repairedTargetRow?.modelProbes ?? []"
                  :key="probe.model"
                  class="probe-pill"
                  :class="probe.ok ? 'is-ok' : 'is-fail'"
                >
                  {{ probe.model }} {{ probe.ok ? "✓" : "✕" }}
                </span>
              </div>
              <div v-if="showCodexRestartHintForRepair" class="done-hint">
                若已打开 Orca，重启即可生效
              </div>
            </div>

            <!-- 未通过验收摘要 -->
            <div
              v-if="repairDisplayMode === 'failed'"
              class="done-summary"
              :class="repairQuotaBlocked ? 'is-recharge' : 'is-failed'"
              :role="repairQuotaBlocked ? 'status' : 'alert'"
            >
              <div class="done-title" :class="{ 'is-failed': !repairQuotaBlocked }">
                <span>
                  {{
                    repairQuotaBlocked
                      ? repairSubscriptionQuotaLimited
                        ? "当前订阅配额已触顶"
                        : repairUsesSubscriptionAction
                          ? "请先前往官网开通订阅"
                          : "当前模型钱包余额不足"
                      : `${repairComponentLabel} 未通过自动验收`
                  }}
                </span>
                <span class="done-meta">{{ repairElapsedFormatted }}</span>
              </div>
              <div class="done-fail-reason">
                {{
                  repairQuotaBlocked
                    ? workspaceRechargeOpened
                      ? repairSubscriptionQuotaLimited
                        ? "开启模型钱包超额使用或待窗口恢复后切回此窗口，将自动继续"
                        : repairUsesSubscriptionAction
                          ? "完成操作后切回此窗口，将自动继续"
                          : "完成充值后切回此窗口，将自动继续"
                      : rechargeNotice ||
                        (repairSubscriptionQuotaLimited
                          ? SUBSCRIPTION_QUOTA_LIMIT_MESSAGE
                          : repairUsesSubscriptionAction
                            ? "前往官网开通订阅或充值后回到此处即可继续"
                            : "前往官网充值后回到此处即可继续")
                    : aiRepairState?.lastResult?.error || aiRepairState?.message || "可补充更多报错或截图继续修复"
                }}
              </div>
              <div v-if="repairQuotaBlocked" class="repair-recharge-actions">
                <button
                  type="button"
                  class="btn-glass-accent is-recharge-sm"
                  :disabled="checkingRechargeReturn"
                  @click="openRechargeFromWorkspace('repair')"
                >
                  {{
                    repairSubscriptionQuotaLimited
                      ? "前往官网管理订阅 ↗"
                      : repairUsesSubscriptionAction
                        ? "前往官网开通订阅 ↗"
                        : "前往官网充值 ↗"
                  }}
                </button>
                <button
                  type="button"
                  class="btn-glass-subtle"
                  :disabled="checkingRechargeReturn"
                  @click="recheckBalanceAndResume({ autoResume: true, silent: false })"
                >
                  {{
                    checkingRechargeReturn
                      ? "确认中…"
                      : repairSubscriptionQuotaLimited
                        ? "已开启或恢复，继续"
                        : repairUsesSubscriptionAction
                          ? "我已完成，继续"
                          : "我已充值，继续"
                  }}
                </button>
              </div>
            </div>

            <div v-if="repairInputError" class="msg-banner is-error repair-inline-err" role="alert">
              <span>{{ repairInputError }}</span>
            </div>
          </div>

          <!-- 常驻底部轻胶囊（随时补充 / 回复提问 / 续修） -->
          <div class="capsule-dock" @dragover.prevent @drop.prevent="onLiveDrop">
            <div
              v-if="repairDisplayMode === 'healing' && aiRepairState?.hasPendingNote"
              class="note-ack-pill"
            >
              <span>已记录补充</span>
              <button
                type="button"
                class="reorient-btn"
                :disabled="repairActionBusy"
                @click="triggerReorient"
              >
                立即调整 ↻
              </button>
            </div>

            <form class="liquid-capsule" @submit.prevent="submitLiveCapsule">
              <input
                ref="liveFileInputRef"
                type="file"
                accept="image/png,image/jpeg,image/webp"
                multiple
                hidden
                @change="onLiveFileSelect"
              />
              <button
                type="button"
                class="cap-ico-btn"
                title="添加截图"
                aria-label="添加截图"
                :disabled="liveImages.length >= MAX_REPAIR_IMAGES"
                @click="liveFileInputRef?.click()"
              >
                <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <rect x="3" y="5" width="18" height="14" rx="3" />
                  <circle cx="8.5" cy="10.5" r="1.5" />
                  <path d="m21 15-4.5-4.5L9 18" />
                </svg>
              </button>

              <div v-if="liveImages.length > 0" class="cap-thumbs">
                <span v-for="(img, idx) in liveImages" :key="idx" class="cap-thumb" :title="img.name">
                  <img :src="img.previewUrl" :alt="img.name" class="shot-mini-img" />
                  <button
                    type="button"
                    class="cap-thumb-rm"
                    aria-label="移除截图"
                    @click="removeLiveImage(idx)"
                  >
                    ×
                  </button>
                </span>
              </div>

              <input
                v-model="liveInputText"
                type="text"
                class="cap-input"
                autocomplete="off"
                maxlength="2000"
                :placeholder="capsulePlaceholder"
              />

              <button
                type="submit"
                class="cap-send-btn"
                :disabled="repairActionBusy || (!liveInputText.trim() && liveImages.length === 0)"
              >
                <span>{{ capsuleSendLabel }}</span>
                <span aria-hidden="true">↑</span>
              </button>
            </form>
          </div>
        </template>

        <!-- 视图 C：原主屏核心动作与实时进度区（以及收起后的迷你灵动胶囊） -->
        <template v-else>
          <div class="action-zone">
            <!-- 安装中：液态流光进度条 + 一句话活泼轮播（点该行展开详情） -->
            <div v-if="visualStage === 'running'" class="progress-stage">
              <div
                class="liquid-bar-track"
                role="progressbar"
                :aria-valuenow="overallPercent"
                aria-valuemin="0"
                aria-valuemax="100"
              >
                <div class="liquid-bar-fill" :style="{ width: `${overallPercent}%` }" />
              </div>
              <button
                type="button"
                class="status-line-btn"
                :aria-expanded="showDetails"
                @click="toggleDetails"
              >
                <span class="status-ratio">{{ statusLineRatio }}</span>
                <span :key="currentTickerMessage" class="ticker-text">{{ currentTickerMessage }}</span>
                <svg class="chev-svg" :class="{ open: showDetails }" width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="M4.5 6.5 8 10l3.5-3.5" />
                </svg>
              </button>
            </div>

            <!-- 非安装态：唯一清晰主动作 + 轻触展开行 -->
            <template v-else>
              <div v-if="!showWorkspaceRechargeGate && visualStage === 'failed' && updateAvailable && updateInfo" class="failed-upgrade-tip glass-surface">
                <span>推荐在线升级至 v{{ updateInfo.latestVersion }} 以修复旧版本问题</span>
                <button
                  v-if="updatePhase === 'readyToRestart'"
                  type="button"
                  class="msg-action"
                  :disabled="updateActionBusy || isTaskBusyForRestart"
                  @click="applyOnlineUpdate"
                >
                  立即重启升级
                </button>
                <button
                  v-else
                  type="button"
                  class="msg-action"
                  :disabled="updateActionBusy || updatePhase === 'downloading'"
                  @click="startOnlineUpdate"
                >
                  {{ updatePhase === "downloading" ? `下载中 ${updatePercentValue}%` : "在线升级" }}
                </button>
              </div>

              <div
                v-if="showWorkspaceRechargeGate"
                class="msg-banner is-warn recharge-stage-tip"
                role="status"
                aria-live="polite"
              >
                <span>
                  {{
                    workspaceRechargeOpened
                      ? workspaceSubscriptionQuotaLimited
                        ? "已在浏览器打开订阅页，开启模型钱包超额使用或待窗口恢复后切回此窗口自动继续"
                        : workspaceUsesSubscriptionAction
                          ? "已在浏览器打开订阅页，完成操作后切回此窗口自动继续"
                          : "已在浏览器打开充值页，完成支付后切回此窗口自动继续"
                      : rechargeNotice ||
                        (workspaceSubscriptionQuotaLimited
                          ? SUBSCRIPTION_QUOTA_LIMIT_MESSAGE
                          : "当前模型钱包余额不足，前往官网充值满 ¥10 后即可继续")
                  }}
                </span>
              </div>

              <div class="cta-wrap" :class="{ 'is-split': showWorkspaceRechargeGate }">
                <template v-if="showWorkspaceRechargeGate">

                  <button
                    type="button"
                    class="liquid-cta is-recharge"
                    :disabled="busy || checkingRechargeReturn"
                    @click="openRechargeFromWorkspace('install')"
                  >
                    <span>
                      {{
                        workspaceSubscriptionQuotaLimited
                          ? "前往官网管理订阅 ↗"
                          : workspaceUsesSubscriptionAction
                            ? "前往官网开通订阅 ↗"
                            : "前往官网充值 ↗"
                      }}
                    </span>
                  </button>
                  <button
                    type="button"
                    class="glass-pill liquid-cta-ghost"
                    :disabled="busy || checkingRechargeReturn"
                    @click="recheckBalanceAndResume({ autoResume: true, silent: false })"
                  >
                    <span v-if="checkingRechargeReturn" class="spinner is-dark" aria-hidden="true" />
                    <span>
                      {{
                        checkingRechargeReturn
                          ? "确认中…"
                          : workspaceSubscriptionQuotaLimited
                            ? "已开启或恢复，继续"
                            : workspaceUsesSubscriptionAction
                              ? "我已完成，继续"
                              : "我已充值，继续"
                      }}
                    </span>
                  </button>
                </template>

                <template v-else-if="visualStage === 'ready' && primaryLaunchApp">
                  <div
                    class="cta-orbit-anchor"
                    :class="{ 'has-wallet-cta': showOrcaWalletHighlight }"
                  >
                    <button
                      type="button"
                      class="liquid-cta"
                      :class="{
                        'is-orca-shimmer': showOrcaWalletHighlight && !isUpdateReconciling && !isAppUpdating,
                        'is-orca-activating': orcaWalletBadgeMode === 'activating',
                      }"
                      :disabled="isUpdateReconciling || isAppUpdating"
                      :title="isUpdateReconciling || isAppUpdating ? undefined : orcaWalletTooltip"
                      @click="openTarget(primaryLaunchApp)"
                    >
                      <span
                        v-if="showOrcaWalletHighlight && !isUpdateReconciling && !isAppUpdating"
                        class="cta-shimmer-track"
                        aria-hidden="true"
                      />
                      <span v-if="isUpdateReconciling || isAppUpdating" class="cta-busy-inner">
                        <span class="spinner" aria-hidden="true" />
                        <span>正在更新中…</span>
                      </span>
                      <span v-else class="cta-label">
                        {{ primaryLaunchApp === "orca" ? "打开 Orca" : "打开 CC Switch" }}
                      </span>
                    </button>

                    <Transition name="wallet-bubble">
                      <span
                        v-if="primaryLaunchApp === 'orca' && orcaWalletBadgeMode !== 'none'"
                        class="wallet-sync-bubble"
                        :class="[`is-${orcaWalletBadgeMode}`]"
                        role="status"
                        aria-live="polite"
                        :title="orcaWalletTooltip"
                        @click="openTarget('orca')"
                      >
                        <svg
                          v-if="orcaWalletBadgeMode === 'ready'"
                          class="wallet-bubble-check"
                          width="11"
                          height="11"
                          viewBox="0 0 16 16"
                          fill="none"
                          stroke="currentColor"
                          stroke-width="2.6"
                          stroke-linecap="round"
                          stroke-linejoin="round"
                          aria-hidden="true"
                        >
                          <path d="M3.5 8.5 6.8 11.8 12.8 4.8" />
                        </svg>
                        <span v-else class="wallet-bubble-dot" aria-hidden="true" />
                        <span class="wallet-bubble-text">{{ orcaWalletBadgeText }}</span>
                      </span>
                    </Transition>
                  </div>
                </template>

                <template v-else-if="visualStage === 'failed'">
                  <button
                    type="button"
                    class="liquid-cta"
                    :disabled="isInstallOrUpdateBusy || switchingCli !== null"
                    @click="enterRepairPick"
                  >
                    <span aria-hidden="true">✦</span>
                    <span>AI 修复</span>
                  </button>
                  <button
                    type="button"
                    class="glass-pill liquid-cta-ghost"
                    :disabled="isInstallOrUpdateBusy || aiRepairRunning"
                    @click="startInstall"
                  >
                    <span v-if="isInstallOrUpdateBusy" class="cta-busy-inner">
                      <span class="spinner" aria-hidden="true" />
                      <span>{{ mainCtaBusyLabel }}</span>
                    </span>
                    <template v-else>重试安装</template>
                  </button>
                </template>

                <template v-else-if="visualStage === 'partial'">
                  <button
                    type="button"
                    class="liquid-cta"
                    :disabled="isInstallOrUpdateBusy || aiRepairRunning"
                    @click="startInstall"
                  >
                    <span v-if="isInstallOrUpdateBusy" class="cta-busy-inner">
                      <span class="spinner" aria-hidden="true" />
                      <span>{{ mainCtaBusyLabel }}</span>
                    </span>
                    <template v-else>{{ partialCtaText }}</template>
                  </button>
                </template>

                <template v-else>
                  <button
                    type="button"
                    class="liquid-cta"
                    :disabled="isInstallOrUpdateBusy || aiRepairRunning"
                    @click="startInstall"
                  >
                    <span v-if="isInstallOrUpdateBusy" class="cta-busy-inner">
                      <span class="spinner" aria-hidden="true" />
                      <span>{{ mainCtaBusyLabel }}</span>
                    </span>
                    <template v-else>一键安装</template>
                  </button>
                </template>
              </div>

              <button
                type="button"
                class="status-line-btn"
                :aria-expanded="showDetails"
                @click="toggleDetails"
              >
                <span
                  v-if="statusLineRatio"
                  class="status-ratio"
                  :class="{ 'is-fail': visualStage === 'failed' }"
                >
                  {{ statusLineRatio }}
                </span>
                <span>{{ statusLineText }}</span>
                <svg class="chev-svg" :class="{ open: showDetails }" width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="M4.5 6.5 8 10l3.5-3.5" />
                </svg>
              </button>

              <p v-if="showReadyRestartHint" class="ready-restart-hint">
                若已打开 Orca，重启即可生效
              </p>

              <!-- 收起后的后台修复灵动胶囊 -->
              <div v-if="repairMinimized && repairIsActive" class="mini-island-dock">
                <button
                  type="button"
                  class="mini-island-btn"
                  :class="{ 'is-asking': repairPhase === 'waitingUser' }"
                  @click="repairMinimized = false"
                >
                  <span class="mini-spark">{{ repairPhase === "waitingUser" ? "?" : "✦" }}</span>
                  <span>{{ repairPhase === "waitingUser" ? "AI 需要确认" : "AI 修复中" }}</span>
                  <span class="mini-sub">{{ repairTickerText }}</span>
                  <span class="mini-expand">展开 ↗</span>
                </button>
              </div>
            </template>
          </div>

          <!-- 高阶详情抽屉（默认收起，点击轮播行或任意大图标丝滑展开，内置 CC Switch 统一切换器） -->
          <div class="drawer-shell" :class="{ open: showDetails }" :aria-hidden="!showDetails">
          <div class="drawer-inner" :inert="!showDetails">
            <div class="glass-surface glass-sheet" aria-label="安装详情">
              <p v-if="!state.running && orderedRows.some(row => effectiveProviders(row).length > 1)" class="sheet-session-note">
                续聊前请切回原服务商，重启客户端，在原项目中选中原会话。
                <span v-if="orderedRows.some(row => row.configMode === 'external' && row.id !== 'codex' && effectiveProviders(row).some(p => p.isTokenMatrix))">
                  从其他中转切到官方时，可先选 TM，再选官方。
                </span>
              </p>
              <div
                v-for="row in orderedRows"
                :key="row.id"
                class="sheet-row"
                :class="{ 'is-failed': row.status === 'failed', 'is-skipped': row.status === 'skipped' }"
              >
                <div class="sheet-left">
                  <span class="sheet-ico">
                    <PlatformMark :platform="row.id" />
                  </span>
                  <div class="sheet-info">
                    <div class="sheet-name-line">
                      <span class="sheet-name">{{ row.title }}</span>
                      <span
                        v-if="row.needsUpgrade && row.installedVersion && row.version && row.installedVersion !== row.version"
                        class="sheet-ver is-upgrade"
                        :title="row.upgradeReason || row.detail"
                      >
                        v{{ row.installedVersion }} → v{{ row.version }}
                      </span>
                      <span v-else-if="row.version" class="sheet-ver">v{{ row.version }}</span>
                    </div>
                    <div v-if="row.status === 'failed' && row.detail" class="sheet-err">
                      {{ row.detail }}
                    </div>
                    <div v-else-if="rowSubDetail(row)" class="sheet-sub">
                      {{ rowSubDetail(row) }}
                    </div>
                    <div v-else-if="row.modelProbes && row.modelProbes.length > 0" class="probe-pills">
                      <span
                        v-for="probe in row.modelProbes"
                        :key="probe.model"
                        class="probe-pill"
                        :class="probe.ok ? 'is-ok' : 'is-fail'"
                        :title="probe.error || `${probe.tier} · ${probe.model}`"
                      >
                        {{ probe.model }} {{ probe.ok ? "✓" : "✕" }}
                      </span>
                    </div>
                  </div>
                </div>

                <div class="sheet-right">
                  <!-- 运行中或失败或未装/需升级 -->
                  <template v-if="state.running || !isRowReady(row) || row.status === 'failed' || row.status === 'skipped'">
                    <span
                      class="sheet-status"
                      :class="{
                        'is-ok': isRowReady(row) && row.status !== 'failed',
                        'is-active': isRowActive(row),
                        'is-warn': Boolean(row.needsUpgrade) && !isRowReady(row) && !isRowActive(row) && row.status !== 'failed',
                        'is-fail': row.status === 'failed',
                      }"
                      :title="rowStatusTooltip(row)"
                    >
                      {{ rowStatusText(row) }}
                    </span>
                  </template>

                  <!-- 已安装的命令行工具：自适应 CC Switch 配置切换器 + 卸载图标 -->
                  <template v-else-if="row.kind === 'cli'">
                    <!-- 3 个及以上供应商（CC Switch 多供应商）：轻量液态下拉 -->
                    <select
                      v-if="effectiveProviders(row).length >= 3"
                      class="glass-select"
                      :value="activeProviderSelectValue(row)"
                      :aria-label="`${row.title} 配置切换`"
                      :disabled="busy || switchingCli !== null"
                      @change="onProviderSelectChange(row, $event)"
                    >
                      <option v-if="!activeProviderSelectValue(row)" value="" disabled>
                        {{ row.activeProviderName || "自定义配置" }}
                      </option>
                      <option
                        v-for="opt in effectiveProviders(row)"
                        :key="opt.id"
                        :value="opt.id"
                      >
                        {{ opt.name }}
                      </option>
                    </select>

                    <!-- 恰好 2 个供应商（Token Matrix + 原配置）：两段液态开关 -->
                    <div
                      v-else-if="effectiveProviders(row).length === 2"
                      class="glass-seg"
                      role="group"
                      :aria-label="`${row.title} 配置切换`"
                    >
                      <button
                        v-for="opt in effectiveProviders(row)"
                        :key="opt.id"
                        type="button"
                        class="seg-btn"
                        :class="{
                          active: opt.isCurrent,
                          'is-tm': opt.isTokenMatrix,
                          'is-orig': !opt.isTokenMatrix,
                        }"
                        :title="opt.name"
                        :disabled="busy || switchingCli !== null"
                        @click="selectCliProvider(row, opt.id)"
                      >
                        {{ shortProviderLabel(opt) }}
                      </button>
                    </div>

                    <!-- 无多配置：简洁已安装绿勾 -->
                    <span v-else class="sheet-status is-ok">已安装</span>
                  </template>

                  <!-- 已安装的桌面应用（CC Switch / Orca）：快捷打开图标 -->
                  <template v-else>
                    <span class="sheet-status is-ok">已安装</span>
                    <button
                      type="button"
                      class="flat-ico-btn"
                      :title="`打开 ${row.title}`"
                      :aria-label="`打开 ${row.title}`"
                      @click="openTarget(row.id as 'orca' | 'ccswitch')"
                    >
                      <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                        <path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6" />
                        <polyline points="15 3 21 3 21 9" />
                        <line x1="10" y1="14" x2="21" y2="3" />
                      </svg>
                    </button>
                  </template>
                </div>
              </div>

              <!-- 抽屉底栏：安装目录 + 轻量重装与恢复原配置 -->
              <div class="sheet-meta">
                <span v-if="state.installDir" class="sheet-path" :title="state.installDir">
                  {{ state.installDir }}
                </span>
                <span v-else class="sheet-path">Token Matrix</span>

                <div class="sheet-meta-actions">
                  <button
                    v-if="state.installDir"
                    type="button"
                    class="flat-ico-btn"
                    title="复制安装目录"
                    aria-label="复制安装目录"
                    @click="copyText(state.installDir, 'dir')"
                  >
                    <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
                      <rect x="9" y="9" width="13" height="13" rx="2" />
                      <path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" />
                    </svg>
                  </button>
                  <button
                    v-if="!state.running && visualStage === 'ready'"
                    type="button"
                    class="flat-ico-btn"
                    title="重新检查 / 重装"
                    aria-label="重新安装"
                    :disabled="isInstallOrUpdateBusy"
                    @click="startInstall"
                  >
                    <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
                      <path d="M21 12a9 9 0 1 1-2.64-6.36L21 8" />
                      <polyline points="21 3 21 8 16 8" />
                    </svg>
                  </button>
                  <button
                    v-if="!state.running && hasAnyOriginalConfig"
                    type="button"
                    class="meta-text-btn"
                    :class="{ 'is-confirm': confirmingRestore }"
                    :disabled="busy"
                    @click="restoreConfigs"
                  >
                    {{ confirmingRestore ? "确认恢复" : "恢复原配置" }}
                  </button>
                </div>
              </div>
            </div>
          </div>
        </div>

          <!-- 原位展开的大型运行日志抽屉（不遮挡主舞台，边看进度边盯实时日志） -->
          <div
            class="log-drawer-shell"
            :class="{ open: showLogs }"
            :aria-hidden="!showLogs"
          >
            <div class="log-drawer-inner" :inert="!showLogs">
              <section class="glass-surface log-sheet" aria-label="运行日志">
                <div class="log-sheet-header">
                  <div class="log-sheet-title-wrap">
                    <span class="log-sheet-title">运行日志</span>
                    <span class="log-count-pill">{{ formattedLogEntries.length }}</span>
                  </div>
                  <div class="log-sheet-actions">
                    <button
                      v-if="formattedLogEntries.length > 0"
                      type="button"
                      class="text-link is-brand"
                      @click="copyText(copyableLogText, 'logs')"
                    >
                      {{ copiedHint === "logs" ? "已复制" : "复制" }}
                    </button>
                    <button
                      type="button"
                      class="icon-close"
                      aria-label="关闭日志"
                      title="收起日志"
                      @click="showLogs = false"
                    >
                      ×
                    </button>
                  </div>
                </div>
                <div v-if="formattedLogEntries.length > 0" ref="logStreamRef" class="log-stream-box">
                  <div
                    v-for="(entry, idx) in formattedLogEntries"
                    :key="idx"
                    class="log-line"
                  >
                    <span v-if="entry.time" class="log-ts">{{ entry.time }}</span>
                    <span class="log-msg">{{ entry.text }}</span>
                  </div>
                </div>
                <p v-else class="log-empty">暂无运行记录</p>
              </section>
            </div>
          </div>
        </template>
      </section>

      <!-- 极简底栏：版本更新 + 带中文说明的工具胶囊（突出 AI 修复） -->
      <footer class="shell-footer" aria-label="版本与工具">
        <div class="footer-left">
          <span v-if="currentAppVersion" class="footer-version">v{{ currentAppVersion }}</span>
          <template v-if="updateChecking">
            <span class="footer-sep" aria-hidden="true">·</span>
            <span class="footer-status">检查中…</span>
          </template>
          <template v-else-if="updateAvailable && updateInfo">
            <span class="footer-sep" aria-hidden="true">·</span>
            <button
              v-if="updatePhase === 'readyToRestart'"
              type="button"
              class="footer-action is-warn"
              :disabled="updateActionBusy || isTaskBusyForRestart"
              @click="applyOnlineUpdate"
            >
              重启升级 v{{ updateTargetVersion }}
            </button>
            <button
              v-else-if="updatePhase === 'downloading'"
              type="button"
              class="footer-action is-warn"
              @click="updateDismissed = false"
            >
              下载新版 {{ updatePercentValue }}%
            </button>
            <button
              v-else
              type="button"
              class="footer-action is-warn"
              :disabled="updateActionBusy"
              @click="startOnlineUpdate"
            >
              有新版 v{{ updateInfo.latestVersion }}
            </button>
          </template>
          <template v-else-if="currentAppVersion">
            <span class="footer-sep" aria-hidden="true">·</span>
            <button
              type="button"
              class="footer-action"
              :disabled="updateChecking"
              @click="checkForUpdate(true)"
            >
              {{ updateCheckFailed ? "重试检查" : "检查更新" }}
            </button>
          </template>
        </div>

        <div v-if="state && (isLoggedIn || loginFeedbackAllowed)" class="footer-tools">
          <button
            v-if="isLoggedIn && !showWorkspaceRechargeGate && (state.hasInstalled || installedCliRows.length > 0 || visualStage === 'failed' || visualStage === 'partial')"
            type="button"
            class="foot-tool-btn is-repair"

            :class="{ 'is-active': repairDisplayMode !== 'home' }"
            title="遇到报错或配置异常时，使用 AI 自动排查修复"
            :disabled="busy || switchingCli !== null || state.running"
            @click="enterRepairPick"
          >
            <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" aria-hidden="true">
              <path d="M12 3l2.2 6.8L21 12l-6.8 2.2L12 21l-2.2-6.8L3 12l6.8-2.2Z" />
            </svg>
            <span>AI 修复</span>
          </button>
          <button
            v-if="isLoggedIn"
            type="button"
            class="foot-tool-btn"
            :class="{ 'is-active': showLogs }"
            :title="`查看运行日志 (${state.events.length})`"
            :aria-expanded="showLogs"
            @click="toggleLogs"
          >
            <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
              <path d="M4 6h16M4 12h12M4 18h8" />
            </svg>
            <span>日志</span>
          </button>
          <button
            type="button"
            class="foot-tool-btn"
            title="提交问题反馈"
            :disabled="!isLoggedIn && busy"
            @click="openFeedbackModal"
          >
            <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
              <path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z" />
            </svg>
            <span>反馈</span>
          </button>
        </div>
      </footer>
    </div>

    <!-- 问题反馈弹窗 -->
    <div v-if="showFeedback" class="modal-backdrop" @click.self="!feedbackBusy && (showFeedback = false)">
      <div class="glass-modal feedback-dialog" role="dialog" aria-modal="true" aria-labelledby="feedback-dialog-title">
        <div class="modal-header">
          <h2 id="feedback-dialog-title" class="modal-title">问题反馈</h2>
          <button
            type="button"
            class="icon-close"
            aria-label="关闭反馈"
            :disabled="feedbackBusy"
            @click="showFeedback = false"
          >
            ×
          </button>
        </div>

        <div v-if="loginFeedbackAllowed" class="feedback-controls">
          <span class="modal-subtitle">提交时会重新验证当前账号，无需充值。请勿附上密码或密钥。</span>
          <input
            v-if="feedbackNeedsCode"
            v-model="feedbackTotp"
            class="glass-input is-mono"
            inputmode="numeric"
            autocomplete="one-time-code"
            maxlength="6"
            aria-label="反馈两步验证码"
            placeholder="请输入当前 6 位两步验证码"
            :disabled="feedbackBusy"
          />
        </div>
        <div class="feedback-controls">
          <select v-model="feedbackPlatform" class="glass-select is-wide">
            <option value="">自动识别组件</option>
            <option value="codex">Codex CLI</option>
            <option value="claude">Claude Code</option>
            <option value="agy">Antigravity CLI</option>
            <option value="grok">Grok Build</option>
            <option value="ccswitch">CC Switch</option>
            <option value="orca">Orca</option>
          </select>

          <div class="chip-row">
            <button
              v-for="cat in categoryOptions"
              :key="cat.id"
              type="button"
              class="chip"
              :class="{ active: feedbackCategories.includes(cat.id) }"
              @click="toggleCategory(cat.id)"
            >
              {{ cat.label }}
            </button>
          </div>
        </div>

        <div
          class="feedback-composer"
          :class="{ 'is-drag': feedbackDragOver }"
          @dragover.prevent="onFeedbackComposerDragOver"
          @dragleave="onFeedbackComposerDragLeave"
          @drop.prevent="onFeedbackComposerDrop"
        >
          <textarea
            v-model="feedbackDesc"
            class="glass-textarea feedback-textarea"
            maxlength="1000"
            rows="3"
            placeholder="选填：简述遇到的现象，支持直接粘贴截图"
            @paste="onFeedbackPaste"
          />

          <div
            v-if="feedbackImages.length > 0"
            class="feedback-thumb-strip"
            role="list"
            aria-label="已附加截图"
          >
            <div
              v-for="(img, idx) in feedbackImages"
              :key="img.id"
              class="feedback-thumb-item"
              :class="{
                'is-dragging': draggingFeedbackImgIdx === idx,
                'is-drop-target':
                  dragOverFeedbackImgIdx === idx &&
                  draggingFeedbackImgIdx !== null &&
                  draggingFeedbackImgIdx !== idx,
              }"
              role="listitem"
              :draggable="!feedbackBusy"
              @dragstart="onFeedbackThumbDragStart(idx, $event)"
              @dragover="onFeedbackThumbDragOver(idx, $event)"
              @dragleave="onFeedbackThumbDragLeave(idx)"
              @drop="onFeedbackThumbDrop(idx, $event)"
              @dragend="onFeedbackThumbDragEnd"
            >
              <button
                type="button"
                class="feedback-thumb-btn"
                :title="`查看原图：${img.name}`"
                :aria-label="`查看第 ${idx + 1} 张原图`"
                @click="openFeedbackPreview(idx)"
              >
                <img :src="img.previewUrl" :alt="img.name" class="feedback-thumb-img" draggable="false" />
              </button>

              <button
                type="button"
                class="feedback-thumb-rm"
                :disabled="feedbackBusy"
                :aria-label="`删除第 ${idx + 1} 张图片`"
                title="删除图片"
                @click.stop="removeFeedbackImage(idx)"
              >
                ×
              </button>

              <div v-if="feedbackImages.length > 1" class="feedback-thumb-order">
                <button
                  type="button"
                  class="feedback-thumb-move"
                  :disabled="feedbackBusy || idx === 0"
                  :aria-label="`向左移动第 ${idx + 1} 张图片`"
                  title="前移"
                  @click.stop="moveFeedbackImage(idx, idx - 1)"
                >
                  ‹
                </button>
                <button
                  type="button"
                  class="feedback-thumb-move"
                  :disabled="feedbackBusy || idx === feedbackImages.length - 1"
                  :aria-label="`向右移动第 ${idx + 1} 张图片`"
                  title="后移"
                  @click.stop="moveFeedbackImage(idx, idx + 1)"
                >
                  ›
                </button>
              </div>
            </div>
          </div>
        </div>

        <div v-if="feedbackImageNotice" class="msg-banner is-error feedback-image-notice" role="alert">
          <span>{{ feedbackImageNotice }}</span>
        </div>

        <div v-if="feedbackError" class="msg-banner is-error">
          <span>{{ feedbackError }}</span>
        </div>

        <div v-if="feedbackReceiptId" class="msg-banner is-ok">
          <span>编号：<code>{{ feedbackReceiptId }}</code></span>
          <button type="button" class="msg-action" @click="copyText(feedbackReceiptId, 'receipt')">
            {{ copiedHint === "receipt" ? "已复制" : "复制" }}
          </button>
        </div>

        <div class="modal-actions">
          <span class="char-meta">{{ feedbackDesc.length }} / 1000</span>
          <button
            type="button"
            class="btn-modal-primary"
            :disabled="feedbackBusy || (feedbackNeedsCode && !/^\d{6}$/.test(feedbackTotp))"
            @click="sendFeedback"
          >
            {{ feedbackBusy ? "提交中..." : "提交反馈" }}
          </button>
        </div>
      </div>
    </div>

    <!-- 反馈截图原图预览灯箱（点击图片及控件之外任意区域即可关闭） -->
    <div
      v-if="activeFeedbackPreviewImage"
      class="image-lightbox-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="原图预览"
      @click="closeFeedbackPreview"
    >
      <button
        type="button"
        class="image-lightbox-close"
        aria-label="关闭原图预览"
        @click.stop="closeFeedbackPreview"
      >
        ×
      </button>

      <button
        v-if="feedbackImages.length > 1"
        type="button"
        class="image-lightbox-nav is-prev"
        aria-label="上一张原图"
        @click.stop="stepFeedbackPreview(-1)"
      >
        ‹
      </button>

      <img
        :src="activeFeedbackPreviewImage.previewUrl"
        :alt="activeFeedbackPreviewImage.name"
        class="image-lightbox-img"
        @click.stop
      />

      <button
        v-if="feedbackImages.length > 1"
        type="button"
        class="image-lightbox-nav is-next"
        aria-label="下一张原图"
        @click.stop="stepFeedbackPreview(1)"
      >
        ›
      </button>

      <div class="image-lightbox-meta" @click.stop>
        <span>{{ (feedbackPreviewIndex ?? 0) + 1 }} / {{ feedbackImages.length }}</span>
        <span class="image-lightbox-name">{{ activeFeedbackPreviewImage.name }}</span>
      </div>
    </div>

  </main>
</template>
