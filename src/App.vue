<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, reactive, ref, watch } from "vue";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import BrandLogo from "./BrandLogo.vue";
import PlatformMark from "./PlatformMark.vue";
import {
  api,
  FALLBACK_REPAIR_COMPONENTS,
  formatError,
  parseLoginError,
  type AiRepairResult,
  type CliComponentId,
  type CliProviderOption,
  type ComponentId,
  type ComponentRow,
  type InstallerRepairComponentPreset,
  type InstallerRepairConfig,
  type RepairImageAttachment,
  type SetupSnapshot,
  type StepStatus,
  type UpdateInfo,
  type WebsitePath,
} from "./setup";

const DOCK_ORDER: ComponentId[] = ["codex", "claude", "agy", "ccswitch", "orca"];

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

const updateInfo = ref<UpdateInfo | null>(null);
const updateDismissed = ref(false);
const updateChecking = ref(false);
const updateCheckFailed = ref(false);
const updateDownloadStarted = ref(false);

const showDetails = ref(false);
const showAccountMenu = ref(false);
const showLogs = ref(false);
const showFeedback = ref(false);
const feedbackPlatform = ref("");
const feedbackCategories = ref<string[]>([]);
const feedbackDesc = ref("");
const feedbackBusy = ref(false);
const feedbackReceiptId = ref("");
const feedbackError = ref("");
const copiedHint = ref("");
const confirmingRestore = ref(false);
const switchingCli = ref<CliComponentId | null>(null);
const uninstallTarget = ref<ComponentRow | null>(null);
const uninstalling = ref(false);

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

const showAiRepair = ref(false);
const repairConfig = ref<InstallerRepairConfig | null>(null);
const repairConfigLoading = ref(false);
const repairComponent = ref("claude");
const repairIssueIds = ref<string[]>([]);
const repairCustomDesc = ref("");
const repairImages = ref<LocalRepairImage[]>([]);
const repairDragOver = ref(false);
const repairInputError = ref("");
const aiRepairBusy = ref(false);
const aiRepairResult = ref<AiRepairResult | null>(null);
const repairFileInputRef = ref<HTMLInputElement | null>(null);

const emailInputRef = ref<HTMLInputElement | null>(null);
const totpInputRef = ref<HTMLInputElement | null>(null);

let pollTimer: ReturnType<typeof setTimeout> | undefined;

const statusLabels: Record<StepStatus, string> = {
  pending: "待安装",
  downloading: "下载中",
  installing: "安装中",
  healing: "修复中",
  verifying: "检查中",
  ready: "已就绪",
  skipped: "未开通",
  failed: "异常",
};

const categoryOptions = [
  { id: "下载与安装", label: "下载与安装" },
  { id: "客户端连接", label: "客户端连接" },
  { id: "密钥与权限", label: "账号与权限" },
  { id: "平台识别", label: "环境识别" },
  { id: "其他", label: "其他" },
];

const isLoggedIn = computed(() => Boolean(state.value?.connected));

const currentAppVersion = computed(
  () => state.value?.appVersion || updateInfo.value?.currentVersion || ""
);

const updateAvailable = computed(() => Boolean(updateInfo.value?.hasUpdate));

const showUpdateBanner = computed(
  () => updateAvailable.value && !updateDismissed.value
);

const accountLabel = computed(() => {
  if (!state.value?.connected) return "";
  return state.value.accountEmail || "已登录";
});

const accountShortLabel = computed(() => {
  const raw = accountLabel.value;
  if (!raw) return "";
  const at = raw.indexOf("@");
  if (at > 0 && raw.length > 18) {
    return `${raw.slice(0, Math.min(at, 10))}@…`;
  }
  return raw;
});

const accountInitial = computed(() => {
  const raw = accountLabel.value.trim();
  return raw ? raw.charAt(0).toUpperCase() : "T";
});

const canSubmitLogin = computed(() => {
  if (busy.value) return false;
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

const uninstallLiveRow = computed(() => {
  const target = uninstallTarget.value;
  if (!target) return null;
  return state.value?.rows.find((r) => r.id === target.id) ?? target;
});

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

// 安装进行中的动态轮播步骤计数与活泼播报短句
const runningStepCount = computed(() => {
  const rows = activeRows.value;
  const total = rows.length || 5;
  const done = rows.filter((r) => r.status === "ready").length;
  const working = rows.some((r) => isRowActive(r));
  return `${Math.min(total, done + (working ? 1 : 0))} / ${total}`;
});

const runningTickerMessages = computed<string[]>(() => {
  const rows = activeRows.value;
  const list: string[] = [];

  for (const r of rows) {
    if (r.status === "downloading") {
      const pct = r.progressPercent != null ? ` ${r.progressPercent}%` : "";
      list.push(`正在拉取 ${r.title}${pct}…`);
      list.push(`努力下载 ${r.title} 中…`);
    } else if (r.status === "installing") {
      list.push(`正在安装 ${r.title}…`);
      list.push(`努力配置 ${r.title}…`);
    } else if (r.status === "healing") {
      list.push(`自动修复 ${r.title} 异常…`);
    } else if (r.status === "verifying") {
      list.push(`正在检查 ${r.title} 连通性…`);
    }
  }

  const readyRows = rows.filter((r) => r.status === "ready");
  if (readyRows.length > 0) {
    const latestReady = readyRows[readyRows.length - 1];
    list.push(`${latestReady.title} 已就绪！`);
  }

  if (list.length === 0) {
    list.push("正在准备安装环境…");
  }
  return list;
});

const currentTickerMessage = computed(() => {
  const pool = runningTickerMessages.value;
  return pool[tickerTick.value % pool.length] || "正在准备安装环境…";
});

const statusLineRatio = computed(() => {
  const total = activeRows.value.length;
  if (visualStage.value === "running") return runningStepCount.value;
  if (visualStage.value === "failed") return `${failedCount.value} 项异常`;
  if (visualStage.value === "ready") return `${total} / ${total}`;
  if (visualStage.value === "partial") return `${readyOrInstalledCount.value} / ${total}`;
  return "";
});

const statusLineText = computed(() => {
  if (visualStage.value === "running") return currentTickerMessage.value;
  if (visualStage.value === "failed") {
    const first = failedRows.value[0];
    return first ? `${first.title} 待处理` : "安装未完成";
  }
  if (visualStage.value === "ready") return "全部已就绪";
  if (visualStage.value === "partial") {
    const miss = missingRows.value;
    if (miss.length === 1) return `还差 ${miss[0].title}`;
    return `还差 ${miss.length} 个组件`;
  }
  return `${activeRows.value.length || 5} 个组件待就绪`;
});

const repairComponentPresets = computed<InstallerRepairComponentPreset[]>(() => {
  const remote = repairConfig.value?.components;
  return remote && remote.length > 0 ? remote : FALLBACK_REPAIR_COMPONENTS;
});

const activeRepairIssues = computed(() => {
  const found = repairComponentPresets.value.find((c) => c.id === repairComponent.value);
  return found?.issues ?? [];
});

const aiRepairRunning = computed(
  () => aiRepairBusy.value || Boolean(state.value?.aiRepair?.running)
);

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
  if (row.status === "skipped") return "state-skipped";
  if (row.status === "failed") return "state-failed";
  if (isRowActive(row)) return "state-working";
  if (isRowReady(row)) return "state-ready";
  if (state.value?.running) return "state-queued";
  return "state-idle";
}

function dockBadgeKind(row: ComponentRow): "ok" | "alt" | "fail" | null {
  if (row.status === "failed") return "fail";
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
  if (row.status === "failed") return `${row.title}：异常（点击查看详情）`;
  if (isRowActive(row)) return `${row.title}：${rowStatusText(row)}`;
  if (isRowReady(row)) {
    const activeName = row.activeProviderName;
    if (row.kind === "cli" && activeName && row.configMode !== "tokenMatrix") {
      return `${row.title}：已安装 · 当前 ${activeName}（点击展开）`;
    }
    return `${row.title}：已安装（点击展开详情）`;
  }
  return `${row.title}：待安装（点击展开详情）`;
}

function rowStatusText(row: ComponentRow): string {
  if (row.status === "downloading" && row.progressPercent != null) {
    return `${row.progressPercent}%`;
  }
  if (row.installed && row.status === "pending") {
    return "已安装";
  }
  if (row.status === "skipped" && row.kind === "cli") {
    return "未开通";
  }
  return statusLabels[row.status];
}

function isUninstallableCli(row: ComponentRow): boolean {
  return row.kind === "cli" && Boolean(row.installed);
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
    uninstalling.value ||
    switchingCli.value !== null ||
    state.value?.running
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
    showToast(`${row.title} 已切换为「${activeName}」`);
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

function requestUninstall(row: ComponentRow) {
  if (!isUninstallableCli(row) || busy.value || uninstalling.value || state.value?.running) {
    return;
  }
  errorText.value = "";
  uninstallTarget.value = row;
}

function cancelUninstall() {
  if (uninstalling.value) return;
  uninstallTarget.value = null;
}

async function confirmUninstall() {
  const target = uninstallTarget.value;
  if (!target || target.kind !== "cli" || uninstalling.value || state.value?.running) {
    return;
  }
  uninstalling.value = true;
  errorText.value = "";
  try {
    state.value = await api.uninstallCli(target.id as CliComponentId);
    uninstallTarget.value = null;
    showToast(`已卸载 ${target.title}`);
  } catch (err) {
    errorText.value = formatError(err);
    uninstallTarget.value = null;
  } finally {
    uninstalling.value = false;
  }
}

function handleKeydown(ev: KeyboardEvent) {
  if (ev.key === "Escape") {
    showAccountMenu.value = false;
    if (uninstallTarget.value && !uninstalling.value) {
      uninstallTarget.value = null;
    } else if (showAiRepair.value && !aiRepairRunning.value) {
      showAiRepair.value = false;
    } else if (showLogs.value) {
      showLogs.value = false;
    } else if (showFeedback.value && !feedbackBusy.value) {
      showFeedback.value = false;
    }
  }
}

function handleWindowClick() {
  if (showAccountMenu.value) {
    showAccountMenu.value = false;
  }
}

function handlePaste(ev: ClipboardEvent) {
  if (!showAiRepair.value || aiRepairRunning.value) return;
  const items = ev.clipboardData?.items;
  if (!items) return;
  const files: File[] = [];
  for (let i = 0; i < items.length; i += 1) {
    const item = items[i];
    if (item.kind === "file" && item.type.startsWith("image/")) {
      const f = item.getAsFile();
      if (f) files.push(f);
    }
  }
  if (files.length > 0) {
    ev.preventDefault();
    void appendRepairImageFiles(files);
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
  pollTimer = setTimeout(
    refresh,
    state.value?.running || uninstalling.value || aiRepairRunning.value ? 500 : 2000
  );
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

async function downloadUpdate() {
  errorText.value = "";
  try {
    await api.openUpdateDownload();
    updateDownloadStarted.value = true;
  } catch (err) {
    errorText.value = formatError(err);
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
  isLoggedIn,
  async (loggedIn) => {
    errorText.value = "";
    errorActionPath.value = null;
    showAccountMenu.value = false;
    if (!loggedIn) {
      showDetails.value = false;
      showLogs.value = false;
      showFeedback.value = false;
      showAiRepair.value = false;
      await nextTick();
      emailInputRef.value?.focus();
    }
  },
  { immediate: false }
);

onMounted(async () => {
  window.addEventListener("keydown", handleKeydown);
  window.addEventListener("paste", handlePaste);
  window.addEventListener("click", handleWindowClick);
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
  if (pollTimer) clearTimeout(pollTimer);
  if (toastTimer) clearTimeout(toastTimer);
  if (tickerTimer) clearInterval(tickerTimer);
  for (const t of bounceTimers.values()) clearTimeout(t);
});

async function openWebsite(path: WebsitePath | string = "home") {
  showAccountMenu.value = false;
  try {
    await api.openWebsite(path);
  } catch (err) {
    errorText.value = formatError(err);
  }
}

async function submitLogin() {
  if (!canSubmitLogin.value) return;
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
  } catch (err) {
    const parsed = parseLoginError(err);
    errorText.value = parsed.message;
    errorActionPath.value = parsed.actionPath ?? null;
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
  if (busy.value || state.value?.running) return;
  busy.value = true;
  errorText.value = "";
  errorActionPath.value = null;
  try {
    state.value = await api.disconnectKey();
    needTotp.value = false;
    totpInput.value = "";
  } catch (err) {
    errorText.value = formatError(err);
  } finally {
    busy.value = false;
  }
}

async function startInstall() {
  if (busy.value || state.value?.running) return;
  busy.value = true;
  errorText.value = "";
  try {
    state.value = await api.startInstall();
  } catch (err) {
    errorText.value = formatError(err);
  } finally {
    busy.value = false;
  }
}

async function openAiRepairModal() {
  if (state.value?.running) return;
  const firstFailed = failedRows.value[0];
  repairComponent.value = firstFailed ? firstFailed.id : "claude";
  repairIssueIds.value = [];
  repairInputError.value = "";
  aiRepairResult.value = null;
  showAiRepair.value = true;

  if (!repairConfigLoading.value) {
    repairConfigLoading.value = true;
    try {
      const cfg = await api.getRepairConfig();
      if (cfg && Array.isArray(cfg.components) && cfg.components.length > 0) {
        repairConfig.value = cfg;
        if (!cfg.components.some((c) => c.id === repairComponent.value)) {
          repairComponent.value = cfg.components[0].id;
        }
      }
    } catch {
      // 静默使用内置预设
    } finally {
      repairConfigLoading.value = false;
    }
  }
}

function closeAiRepairModal() {
  if (aiRepairRunning.value) return;
  showAiRepair.value = false;
}

function selectRepairComponent(id: string) {
  if (aiRepairRunning.value || repairComponent.value === id) return;
  repairComponent.value = id;
  repairIssueIds.value = [];
  repairInputError.value = "";
}

function toggleRepairIssue(issueId: string) {
  if (aiRepairRunning.value) return;
  const idx = repairIssueIds.value.indexOf(issueId);
  if (idx >= 0) {
    repairIssueIds.value.splice(idx, 1);
  } else {
    repairIssueIds.value.push(issueId);
  }
}

function readFileAsDataUrl(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result ?? ""));
    reader.onerror = () => reject(new Error(`读取图片 ${file.name} 失败`));
    reader.readAsDataURL(file);
  });
}

async function appendRepairImageFiles(files: File[]) {
  repairInputError.value = "";
  for (const file of files) {
    if (repairImages.value.length >= MAX_REPAIR_IMAGES) {
      repairInputError.value = `最多支持上传 ${MAX_REPAIR_IMAGES} 张截图`;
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
      repairImages.value.push({
        name: file.name || `screenshot-${repairImages.value.length + 1}.png`,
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
    void appendRepairImageFiles(files);
  }
}

function onRepairDrop(ev: DragEvent) {
  repairDragOver.value = false;
  if (aiRepairRunning.value) return;
  const files = ev.dataTransfer?.files ? Array.from(ev.dataTransfer.files) : [];
  if (files.length > 0) {
    void appendRepairImageFiles(files);
  }
}

function removeRepairImage(index: number) {
  if (aiRepairRunning.value) return;
  repairImages.value.splice(index, 1);
  repairInputError.value = "";
}

async function startManualAiRepair() {
  if (aiRepairRunning.value || state.value?.running) return;
  aiRepairBusy.value = true;
  repairInputError.value = "";
  aiRepairResult.value = null;
  try {
    const res = await api.runAiRepair({
      component: repairComponent.value,
      issueIds: [...repairIssueIds.value],
      customDescription: repairCustomDesc.value.trim(),
      images: repairImages.value.map((img) => ({
        name: img.name,
        mimeType: img.mimeType,
        dataBase64: img.dataBase64,
      })),
    });
    aiRepairResult.value = res;
    state.value = await api.snapshot();
  } catch (err) {
    repairInputError.value = formatError(err);
  } finally {
    aiRepairBusy.value = false;
  }
}

async function openTarget(app: "orca" | "ccswitch") {
  errorText.value = "";
  try {
    await api.openApp(app);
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

function openFeedbackModal() {
  showFeedback.value = true;
  feedbackError.value = "";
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
  feedbackBusy.value = true;
  feedbackError.value = "";
  feedbackReceiptId.value = "";
  try {
    const receipt = await api.submitFeedback({
      platform: feedbackPlatform.value || null,
      categories: feedbackCategories.value,
      description: feedbackDesc.value.trim(),
    });
    feedbackReceiptId.value = receipt.id;
    feedbackDesc.value = "";
  } catch (err) {
    feedbackError.value = formatError(err);
  } finally {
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
  <main class="shell" :class="{ 'is-failed-ambient': visualStage === 'failed' }">
    <!-- 流动环境极光（托出液态玻璃质感） -->
    <div class="ambient-layer" aria-hidden="true">
      <span class="ambient-blob blob-a" />
      <span class="ambient-blob blob-b" />
      <span class="ambient-blob blob-c" />
    </div>

    <!-- 悬浮轻提示 -->
    <div class="toast-float" :class="{ show: Boolean(toastText) }" role="status" aria-live="polite">
      {{ toastText }}
    </div>

    <div class="canvas">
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
          <template v-else>
            <div class="account-menu-wrap" @click.stop>
              <button
                type="button"
                class="glass-pill acct-pill"
                :title="accountLabel"
                :aria-expanded="showAccountMenu"
                aria-label="账号菜单"
                @click="showAccountMenu = !showAccountMenu"
              >
                <span class="avatar-dot" aria-hidden="true">{{ accountInitial }}</span>
                <span class="acct-text">{{ accountShortLabel }}</span>
              </button>
              <div v-if="showAccountMenu" class="glass-popover account-popover" role="menu">
                <div class="popover-email">{{ accountLabel }}</div>
                <button
                  type="button"
                  class="popover-item"
                  role="menuitem"
                  @click="openWebsite('/console/center')"
                >
                  <span>官网控制台</span>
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

            <button
              type="button"
              class="glass-pill top-ico-btn"
              title="打开官网控制台"
              aria-label="打开官网"
              @click="openWebsite('/console/center')"
            >
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6" />
                <polyline points="15 3 21 3 21 9" />
                <line x1="10" y1="14" x2="21" y2="3" />
              </svg>
            </button>
          </template>
        </div>
      </header>

      <!-- 新版本提示横幅（液态玻璃薄条，有更新时出现） -->
      <section
        v-if="showUpdateBanner && updateInfo"
        class="glass-surface update-banner"
        role="status"
        aria-live="polite"
      >
        <div class="update-banner-main">
          <div class="update-banner-title">
            <span>发现新版本 v{{ updateInfo.latestVersion }}</span>
            <span class="update-cur-tag">v{{ updateInfo.currentVersion }}</span>
          </div>
          <div class="update-banner-desc">
            {{
              updateDownloadStarted
                ? "已在浏览器开始下载，完成后运行安装即可"
                : "下载新版重新安装可自动修复旧版本问题"
            }}
          </div>
          <div v-if="updateDownloadStarted && updateInfo.installNote" class="update-banner-note">
            {{ updateInfo.installNote }}
          </div>
        </div>
        <div class="update-banner-actions">
          <button type="button" class="btn-glass-accent" @click="downloadUpdate">
            {{ updateDownloadStarted ? "重新下载 ↗" : "下载新版 ↗" }}
          </button>
          <button
            type="button"
            class="icon-close"
            aria-label="暂不升级"
            title="暂不升级"
            @click="updateDismissed = true"
          >
            ×
          </button>
        </div>
      </section>

      <!-- 阶段 1：极简液态玻璃登录 -->
      <section v-if="!isLoggedIn" key="login" class="stage login-stage view-enter">
        <div class="glass-surface login-box">
          <h1 class="login-heading">登录账号</h1>

          <form class="login-form" novalidate @submit.prevent="submitLogin">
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

            <div v-if="errorText" class="msg-banner is-error" role="alert">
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

            <button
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

      <!-- 阶段 2：扁平无框液态玻璃主舞台（5 枚官方大 Logo 作主角） -->
      <section v-else-if="state" key="workspace" class="stage workspace-stage view-enter">
        <div v-if="errorText" class="msg-banner is-error stage-error" role="alert">
          <span>{{ errorText }}</span>
        </div>

        <!-- 5 枚官方大号图标阵列（无冗余大框，完成时水球压扁弹起落下 + 水波涟漪） -->
        <div class="logo-dock" role="list" aria-label="组件状态">
          <button
            v-for="(row, idx) in orderedRows"
            :key="row.id"
            type="button"
            role="listitem"
            class="logo-orb"
            :class="[dockOrbStateClass(row), { 'water-bounce': bouncingMap[row.id] }]"
            :style="{ '--i': idx }"
            :title="dockOrbTooltip(row)"
            :aria-label="dockOrbTooltip(row)"
            @click="showDetails = !showDetails"
          >
            <span class="water-ripple" aria-hidden="true" />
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
              <svg v-else-if="dockBadgeKind(row) === 'fail'" width="10" height="10" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round">
                <path d="M8 4v4.5" />
                <circle cx="8" cy="11.5" r="0.8" fill="currentColor" />
              </svg>
            </span>
          </button>
        </div>

        <!-- 核心动作与实时进度区（扁平直铺画布，状态间丝滑过渡） -->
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
              @click="showDetails = !showDetails"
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
            <div v-if="visualStage === 'failed' && updateAvailable && updateInfo" class="failed-upgrade-tip glass-surface">
              <span>推荐下载 v{{ updateInfo.latestVersion }} 重新安装以修复问题</span>
              <button type="button" class="msg-action" @click="downloadUpdate">下载新版 ↗</button>
            </div>

            <div class="cta-wrap">
              <template v-if="visualStage === 'ready' && primaryLaunchApp">
                <button
                  type="button"
                  class="liquid-cta"
                  @click="openTarget(primaryLaunchApp)"
                >
                  {{ primaryLaunchApp === "orca" ? "打开 Orca" : "打开 CC Switch" }}
                </button>
              </template>

              <template v-else-if="visualStage === 'failed'">
                <button
                  type="button"
                  class="liquid-cta"
                  :disabled="busy || uninstalling || switchingCli !== null"
                  @click="openAiRepairModal"
                >
                  <span aria-hidden="true">✦</span>
                  <span>AI 修复</span>
                </button>
                <button
                  type="button"
                  class="glass-pill liquid-cta-ghost"
                  :disabled="busy"
                  @click="startInstall"
                >
                  重试安装
                </button>
              </template>

              <template v-else-if="visualStage === 'partial'">
                <button
                  type="button"
                  class="liquid-cta"
                  :disabled="busy"
                  @click="startInstall"
                >
                  一键补全
                </button>
              </template>

              <template v-else>
                <button
                  type="button"
                  class="liquid-cta"
                  :disabled="busy"
                  @click="startInstall"
                >
                  一键安装
                </button>
              </template>
            </div>

            <button
              type="button"
              class="status-line-btn"
              :aria-expanded="showDetails"
              @click="showDetails = !showDetails"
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
          </template>
        </div>

        <!-- 高阶详情抽屉（默认收起，点击轮播行或任意大图标丝滑展开，内置 CC Switch 统一切换器） -->
        <div class="drawer-shell" :class="{ open: showDetails }" :aria-hidden="!showDetails">
          <div class="drawer-inner" :inert="!showDetails">
            <div class="glass-surface glass-sheet" aria-label="安装详情">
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
                      <span v-if="row.version" class="sheet-ver">v{{ row.version }}</span>
                    </div>
                    <div v-if="row.status === 'failed' && row.detail" class="sheet-err">
                      {{ row.detail }}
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
                  <!-- 运行中或失败或未装 -->
                  <template v-if="state.running || !isRowReady(row) || row.status === 'failed' || row.status === 'skipped'">
                    <span
                      class="sheet-status"
                      :class="{
                        'is-ok': isRowReady(row) && row.status !== 'failed',
                        'is-active': isRowActive(row),
                        'is-fail': row.status === 'failed',
                      }"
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
                      :disabled="busy || uninstalling || switchingCli !== null"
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
                        :disabled="busy || uninstalling || switchingCli !== null"
                        @click="selectCliProvider(row, opt.id)"
                      >
                        {{ shortProviderLabel(opt) }}
                      </button>
                    </div>

                    <!-- 无多配置：简洁已安装绿勾 -->
                    <span v-else class="sheet-status is-ok">已安装</span>

                    <button
                      v-if="isUninstallableCli(row)"
                      type="button"
                      class="flat-ico-btn danger"
                      :title="`卸载 ${row.title}`"
                      :aria-label="`卸载 ${row.title}`"
                      :disabled="busy || uninstalling || switchingCli !== null"
                      @click="requestUninstall(row)"
                    >
                      <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                        <polyline points="3 6 5 6 21 6" />
                        <path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6" />
                        <path d="M10 11v6M14 11v6" />
                      </svg>
                    </button>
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
                    :disabled="busy"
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
      </section>

      <!-- 极简底栏：版本更新 + 低存在感工具图标 -->
      <footer class="shell-footer" aria-label="版本与工具">
        <div class="footer-left">
          <span v-if="currentAppVersion" class="footer-version">v{{ currentAppVersion }}</span>
          <template v-if="updateChecking">
            <span class="footer-sep" aria-hidden="true">·</span>
            <span class="footer-status">检查中…</span>
          </template>
          <template v-else-if="updateAvailable && updateInfo">
            <span class="footer-sep" aria-hidden="true">·</span>
            <button type="button" class="footer-action is-warn" @click="downloadUpdate">
              有新版 v{{ updateInfo.latestVersion }} ↗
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

        <div v-if="isLoggedIn && state" class="footer-tools">
          <button
            v-if="state.hasInstalled || installedCliRows.length > 0 || visualStage === 'failed'"
            type="button"
            class="foot-ico-btn is-repair"
            title="AI 修复"
            aria-label="AI 修复"
            :disabled="busy || uninstalling || switchingCli !== null || state.running"
            @click="openAiRepairModal"
          >
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
              <path d="M12 3l2.2 6.8L21 12l-6.8 2.2L12 21l-2.2-6.8L3 12l6.8-2.2Z" />
            </svg>
          </button>
          <button
            type="button"
            class="foot-ico-btn"
            :title="`运行日志 (${state.events.length})`"
            aria-label="运行日志"
            @click="showLogs = true"
          >
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
              <path d="M4 6h16M4 12h12M4 18h8" />
            </svg>
          </button>
          <button
            type="button"
            class="foot-ico-btn"
            title="问题反馈"
            aria-label="问题反馈"
            @click="openFeedbackModal"
          >
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
              <path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z" />
            </svg>
          </button>
        </div>
      </footer>
    </div>

    <!-- 运行日志弹窗 -->
    <div v-if="showLogs && state" class="modal-backdrop" @click.self="showLogs = false">
      <div class="glass-modal log-dialog" role="dialog" aria-modal="true" aria-labelledby="log-dialog-title">
        <div class="modal-header">
          <h2 id="log-dialog-title" class="modal-title">运行日志 ({{ state.events.length }})</h2>
          <div class="modal-header-right">
            <button
              v-if="state.events.length > 0"
              type="button"
              class="text-link is-brand"
              @click="copyText(state.events.join('\n'), 'logs')"
            >
              {{ copiedHint === "logs" ? "已复制" : "复制" }}
            </button>
            <button type="button" class="icon-close" aria-label="关闭日志" @click="showLogs = false">
              ×
            </button>
          </div>
        </div>
        <div v-if="state.events.length > 0" class="log-box">
          <div v-for="(line, idx) in state.events" :key="idx">{{ line }}</div>
        </div>
        <p v-else class="modal-empty">暂无运行记录</p>
      </div>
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

        <div class="feedback-controls">
          <select v-model="feedbackPlatform" class="glass-select is-wide">
            <option value="">自动识别组件</option>
            <option value="codex">Codex CLI</option>
            <option value="claude">Claude Code</option>
            <option value="agy">Antigravity CLI</option>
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

        <textarea
          v-model="feedbackDesc"
          class="glass-textarea"
          maxlength="1000"
          rows="3"
          placeholder="选填：简述遇到的现象"
        />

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
          <button type="button" class="btn-modal-primary" :disabled="feedbackBusy" @click="sendFeedback">
            {{ feedbackBusy ? "提交中..." : "提交反馈" }}
          </button>
        </div>
      </div>
    </div>

    <!-- AI 修复弹窗 -->
    <div v-if="showAiRepair" class="modal-backdrop" @click.self="closeAiRepairModal">
      <div class="glass-modal repair-dialog" role="dialog" aria-modal="true" aria-labelledby="ai-repair-dialog-title">
        <div class="modal-header">
          <div>
            <h2 id="ai-repair-dialog-title" class="modal-title">✦ AI 修复</h2>
            <p class="modal-subtitle">选择工具与现象，AI 自动排查配置并实测验收</p>
          </div>
          <button
            type="button"
            class="icon-close"
            aria-label="关闭 AI 修复"
            :disabled="aiRepairRunning"
            @click="closeAiRepairModal"
          >
            ×
          </button>
        </div>

        <div class="repair-section">
          <div class="repair-label">1. 哪个工具遇到问题？</div>
          <div class="chip-row">
            <button
              v-for="comp in repairComponentPresets"
              :key="comp.id"
              type="button"
              class="chip"
              :class="{ active: repairComponent === comp.id }"
              :disabled="aiRepairRunning"
              @click="selectRepairComponent(comp.id)"
            >
              {{ comp.label }}
            </button>
          </div>
        </div>

        <div v-if="activeRepairIssues.length > 0" class="repair-section">
          <div class="repair-label">2. 遇到的现象（可多选）</div>
          <div class="chip-row">
            <button
              v-for="opt in activeRepairIssues"
              :key="opt.id"
              type="button"
              class="chip"
              :class="{ active: repairIssueIds.includes(opt.id) }"
              :title="opt.description"
              :disabled="aiRepairRunning"
              @click="toggleRepairIssue(opt.id)"
            >
              {{ opt.label }}
            </button>
          </div>
        </div>

        <div class="repair-section">
          <div class="repair-label">3. 补充说明或截图（选填，最多 3 张）</div>
          <textarea
            v-model="repairCustomDesc"
            class="glass-textarea"
            rows="2"
            maxlength="1000"
            placeholder="选填：粘贴报错片段或 Ctrl/Cmd+V 粘贴截图"
            :disabled="aiRepairRunning"
          />

          <div
            class="repair-upload-zone"
            :class="{ 'is-drag': repairDragOver, 'is-disabled': aiRepairRunning || repairImages.length >= MAX_REPAIR_IMAGES }"
            @dragover.prevent="repairDragOver = true"
            @dragleave.prevent="repairDragOver = false"
            @drop.prevent="onRepairDrop"
            @click="!aiRepairRunning && repairImages.length < MAX_REPAIR_IMAGES && repairFileInputRef?.click()"
          >
            <input
              ref="repairFileInputRef"
              type="file"
              accept="image/png,image/jpeg,image/webp"
              multiple
              hidden
              :disabled="aiRepairRunning || repairImages.length >= MAX_REPAIR_IMAGES"
              @change="onRepairFileSelect"
            />
            <span>
              {{
                repairImages.length >= MAX_REPAIR_IMAGES
                  ? `已达上限（${MAX_REPAIR_IMAGES}/${MAX_REPAIR_IMAGES}）`
                  : `点击上传 / 拖入 / 粘贴截图（${repairImages.length}/${MAX_REPAIR_IMAGES}）`
              }}
            </span>
          </div>

          <div v-if="repairImages.length > 0" class="repair-thumbs">
            <div v-for="(img, idx) in repairImages" :key="idx" class="repair-thumb">
              <img :src="img.previewUrl" :alt="img.name" class="repair-thumb-img" />
              <button
                type="button"
                class="repair-thumb-remove"
                aria-label="移除截图"
                :disabled="aiRepairRunning"
                @click.stop="removeRepairImage(idx)"
              >
                ×
              </button>
            </div>
          </div>
        </div>

        <div v-if="repairInputError" class="msg-banner is-error" role="alert">
          <span>{{ repairInputError }}</span>
        </div>

        <div v-if="aiRepairRunning" class="msg-banner is-warn repair-live-box" role="status">
          <div class="repair-live-row">
            <span class="spinner spinner-warn" aria-hidden="true" />
            <span>{{ state?.aiRepair?.message || "AI 正在排查环境与配置，请稍候..." }}</span>
          </div>
          <span v-if="state?.aiRepair?.round" class="repair-round-badge">
            {{ state.aiRepair.engine ? `${state.aiRepair.engine} · ` : "" }}第 {{ state.aiRepair.round }}/{{ state.aiRepair.maxRounds || 3 }} 轮
          </span>
        </div>

        <div
          v-if="aiRepairResult && !aiRepairRunning"
          class="msg-banner repair-result-box"
          :class="aiRepairResult.ok ? 'is-ok' : 'is-error'"
          role="status"
        >
          <div class="repair-result-content">
            <div class="repair-result-title">
              {{ aiRepairResult.ok ? "修复完成并通过验收" : "修复未通过验收" }}
              <span v-if="aiRepairResult.engine" class="repair-result-meta">
                （{{ aiRepairResult.engine }} · {{ aiRepairResult.rounds }} 轮）
              </span>
            </div>
            <div class="repair-result-summary">
              {{ aiRepairResult.ok ? aiRepairResult.summary : (aiRepairResult.error || aiRepairResult.summary) }}
            </div>
          </div>
        </div>

        <div class="modal-actions">
          <button type="button" class="btn-modal-ghost" :disabled="aiRepairRunning" @click="closeAiRepairModal">
            关闭
          </button>
          <button
            type="button"
            class="btn-modal-primary"
            :disabled="aiRepairRunning || state?.running"
            @click="startManualAiRepair"
          >
            <span v-if="aiRepairRunning" class="spinner" aria-hidden="true" />
            <span>{{ aiRepairRunning ? "AI 修复中..." : "开始 AI 修复" }}</span>
          </button>
        </div>
      </div>
    </div>

    <!-- 二次确认卸载弹窗 -->
    <div v-if="uninstallTarget" class="modal-backdrop" @click.self="cancelUninstall">
      <div class="glass-modal confirm-dialog" role="alertdialog" aria-modal="true" aria-labelledby="uninstall-dialog-title">
        <h2 id="uninstall-dialog-title" class="modal-title">确认卸载 {{ uninstallTarget.title }}？</h2>
        <p class="confirm-desc">
          将移除 {{ uninstallTarget.title }} 受管程序，并清理 Token Matrix 配置（若安装前有原配置将自动恢复，原账号登录态不受影响）。
        </p>
        <p class="confirm-note">不影响 Orca 与 CC Switch，后续可随时一键补全。</p>
        <div
          v-if="uninstalling && uninstallLiveRow?.status === 'healing' && uninstallLiveRow.detail"
          class="msg-banner is-warn"
          role="status"
        >
          <span>{{ uninstallLiveRow.detail }}</span>
        </div>
        <div class="modal-actions">
          <button type="button" class="btn-modal-ghost" :disabled="uninstalling" @click="cancelUninstall">
            取消
          </button>
          <button type="button" class="btn-modal-danger" :disabled="uninstalling" @click="confirmUninstall">
            <span v-if="uninstalling" class="spinner" aria-hidden="true" />
            <span>{{
              uninstalling
                ? uninstallLiveRow?.status === "healing"
                  ? "AI 修复卸载中..."
                  : "卸载中..."
                : "确认卸载"
            }}</span>
          </button>
        </div>
      </div>
    </div>
  </main>
</template>
