<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, reactive, ref, watch } from "vue";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import BrandLogo from "./BrandLogo.vue";
import PlatformMark from "./PlatformMark.vue";
import {
  api,
  formatError,
  parseLoginError,
  type ComponentRow,
  type SetupSnapshot,
  type StepStatus,
  type WebsitePath,
} from "./setup";

const GUIDE_STORAGE_KEY = "token-matrix.setup.guide.v1";

interface GuideProgress {
  loginFocused: boolean;
  installStarted: boolean;
  launchedApp: boolean;
}

function loadGuideProgress(): GuideProgress {
  try {
    const raw = localStorage.getItem(GUIDE_STORAGE_KEY);
    if (raw) {
      const parsed = JSON.parse(raw) as Partial<GuideProgress>;
      return {
        loginFocused: Boolean(parsed.loginFocused),
        installStarted: Boolean(parsed.installStarted),
        launchedApp: Boolean(parsed.launchedApp),
      };
    }
  } catch {
    // 忽略本地存储受限场景
  }
  return { loginFocused: false, installStarted: false, launchedApp: false };
}

function persistGuideProgress(progress: GuideProgress) {
  try {
    localStorage.setItem(GUIDE_STORAGE_KEY, JSON.stringify(progress));
  } catch {
    // 忽略本地存储受限场景
  }
}

const state = ref<SetupSnapshot | null>(null);
const emailInput = ref("");
const passwordInput = ref("");
const totpInput = ref("");
const needTotp = ref(false);
const showPassword = ref(false);
const busy = ref(false);

const errorText = ref("");
const errorActionPath = ref<string | null>(null);

const showMore = ref(false);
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

const emailInputRef = ref<HTMLInputElement | null>(null);
const totpInputRef = ref<HTMLInputElement | null>(null);
const guide = reactive<GuideProgress>(loadGuideProgress());

let pollTimer: ReturnType<typeof setTimeout> | undefined;

const statusLabels: Record<StepStatus, string> = {
  pending: "待安装",
  downloading: "下载中",
  installing: "安装中",
  healing: "修复中",
  verifying: "检查中",
  ready: "已完成",
  skipped: "已跳过",
  failed: "未完成",
};

// id 严格对应网关 POST /v1/feedback 分类白名单，label 面向普通用户去技术黑话
const categoryOptions = [
  { id: "下载与安装", label: "下载与安装" },
  { id: "客户端连接", label: "客户端连接" },
  { id: "密钥与权限", label: "账号与权限" },
  { id: "平台识别", label: "环境识别" },
  { id: "其他", label: "其他" },
];

const isLoggedIn = computed(() => Boolean(state.value?.connected));

const accountLabel = computed(() => {
  if (!state.value?.connected) return "";
  return state.value.accountEmail || "已登录";
});

const canSubmitLogin = computed(() => {
  if (busy.value) return false;
  if (!emailInput.value.trim() || !passwordInput.value) return false;
  if (needTotp.value && totpInput.value.trim().length < 6) return false;
  return true;
});

// 首次打开高亮引导状态
const highlightEmailField = computed(
  () => !isLoggedIn.value && !guide.loginFocused && !emailInput.value.trim()
);
const highlightLoginButton = computed(
  () => !isLoggedIn.value && !guide.installStarted && canSubmitLogin.value
);
const highlightSiteButton = computed(() => !isLoggedIn.value && !guide.loginFocused);

const activeRows = computed(() =>
  (state.value?.rows ?? []).filter((r) => r.status !== "skipped")
);

const failedRows = computed(() =>
  activeRows.value.filter((r) => r.status === "failed")
);

const failedCount = computed(() => failedRows.value.length);

const allReady = computed(() => {
  const rows = activeRows.value;
  return rows.length > 0 && rows.every((r) => r.status === "ready");
});

const overallPercent = computed(() => {
  const rows = activeRows.value;
  if (rows.length === 0) return 0;
  let sum = 0;
  for (const r of rows) {
    if (r.status === "ready" || r.status === "failed") {
      sum += 100;
    } else if (r.status === "verifying") {
      sum += 85;
    } else if (r.status === "installing" || r.status === "healing") {
      sum += 65;
    } else if (r.status === "downloading") {
      sum += Math.round((r.progressPercent ?? 20) * 0.55);
    }
  }
  return Math.round(sum / rows.length);
});

type InstallPhase = "idle" | "running" | "ready" | "failed";

const installPhase = computed<InstallPhase>(() => {
  if (state.value?.running) return "running";
  if (failedCount.value > 0) return "failed";
  if (allReady.value) return "ready";
  return "idle";
});

const runningStageLabel = computed(() => {
  const rows = activeRows.value;
  if (rows.some((r) => r.status === "downloading")) return "正在下载...";
  if (rows.some((r) => r.status === "healing")) return "正在自动处理异常...";
  if (rows.some((r) => r.status === "installing")) return "正在配置环境...";
  if (rows.some((r) => r.status === "verifying")) return "正在验证...";
  return "正在准备...";
});

const orcaReady = computed(() =>
  (state.value?.rows ?? []).some((r) => r.id === "orca" && r.status === "ready")
);

const ccswitchReady = computed(() =>
  (state.value?.rows ?? []).some((r) => r.id === "ccswitch" && r.status === "ready")
);

const primaryLaunchApp = computed<"orca" | "ccswitch" | null>(() => {
  if (!allReady.value) return null;
  if (orcaReady.value) return "orca";
  if (ccswitchReady.value) return "ccswitch";
  return null;
});

const highlightInstallButton = computed(
  () =>
    isLoggedIn.value &&
    installPhase.value === "idle" &&
    !guide.installStarted &&
    (state.value?.startedAt ?? 0) === 0
);

const highlightLaunchButton = computed(
  () =>
    isLoggedIn.value &&
    installPhase.value === "ready" &&
    !guide.launchedApp &&
    primaryLaunchApp.value !== null
);

function markGuideDone(key: keyof GuideProgress) {
  if (!guide[key]) {
    guide[key] = true;
    persistGuideProgress(guide);
  }
}

function rowStatusText(row: ComponentRow): string {
  if (row.status === "downloading" && row.progressPercent != null) {
    return `下载 ${row.progressPercent}%`;
  }
  if (row.status === "skipped" && row.kind === "cli") {
    return "未开通";
  }
  return statusLabels[row.status];
}

function isRowActive(row: ComponentRow): boolean {
  return (
    row.status === "downloading" ||
    row.status === "installing" ||
    row.status === "verifying"
  );
}

async function refresh() {
  try {
    state.value = await api.snapshot();
  } catch (err) {
    errorText.value = formatError(err);
  }
  pollTimer = setTimeout(refresh, state.value?.running ? 500 : 2000);
}

watch(
  isLoggedIn,
  async (loggedIn) => {
    errorText.value = "";
    errorActionPath.value = null;
    if (!loggedIn) {
      showMore.value = false;
      showLogs.value = false;
      showFeedback.value = false;
      await nextTick();
      emailInputRef.value?.focus();
    }
  },
  { immediate: false }
);

onMounted(async () => {
  await refresh();
  if (!isLoggedIn.value) {
    await nextTick();
    emailInputRef.value?.focus();
  }
});

onUnmounted(() => {
  if (pollTimer) clearTimeout(pollTimer);
});

async function openWebsite(path: WebsitePath | string = "home") {
  try {
    await api.openWebsite(path);
  } catch (err) {
    errorText.value = formatError(err);
  }
}

async function submitLogin() {
  if (!canSubmitLogin.value) return;
  markGuideDone("loginFocused");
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
  markGuideDone("installStarted");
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

async function toggleInstallOrca(ev: Event) {
  if (busy.value || state.value?.running) return;
  const checked = (ev.target as HTMLInputElement).checked;
  errorText.value = "";
  try {
    state.value = await api.setInstallOrca(checked);
  } catch (err) {
    errorText.value = formatError(err);
  }
}

async function openTarget(app: "orca" | "ccswitch") {
  markGuideDone("launchedApp");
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

function openFeedbackPanel() {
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
    setTimeout(() => {
      if (copiedHint.value === label) copiedHint.value = "";
    }, 2000);
  } catch {
    // 忽略剪贴板权限异常
  }
}
</script>

<template>
  <main class="shell">
    <header class="topbar">
      <div class="topbar-left">
        <BrandLogo size="sm" />
        <span v-if="state?.stubBundle" class="stub-tag">测试</span>
      </div>

      <div class="topbar-right">
        <template v-if="!isLoggedIn">
          <button
            type="button"
            class="site-btn"
            :class="{ 'guide-site': highlightSiteButton }"
            @click="openWebsite('home')"
          >
            <span>前往官网</span>
            <span aria-hidden="true">↗</span>
          </button>
        </template>
        <template v-else>
          <span class="account-pill" :title="accountLabel">
            <span class="account-dot" aria-hidden="true" />
            <span class="account-label">{{ accountLabel }}</span>
          </span>
          <button
            type="button"
            class="site-btn is-ghost"
            :disabled="busy || state?.running"
            @click="logout"
          >
            切换
          </button>
          <button
            type="button"
            class="site-btn is-ghost"
            title="打开官网"
            @click="openWebsite('/console/center')"
          >
            官网 ↗
          </button>
        </template>
      </div>
    </header>

    <nav class="stepper" aria-label="步骤">
      <span class="step-node" :class="isLoggedIn ? 'done' : 'active'">
        <span class="step-index">{{ isLoggedIn ? "✓" : "1" }}</span>
        <span>登录</span>
      </span>
      <span class="step-line" :class="{ done: isLoggedIn }" aria-hidden="true" />
      <span
        class="step-node"
        :class="allReady ? 'done' : isLoggedIn ? 'active' : ''"
      >
        <span class="step-index">{{ allReady ? "✓" : "2" }}</span>
        <span>{{ allReady ? "完成" : "安装" }}</span>
      </span>
    </nav>

    <!-- 阶段 1：登录 -->
    <section v-if="!isLoggedIn" key="login" class="stage view-enter">
      <div class="card focus-card">
        <h1 class="card-heading">登录账号</h1>

        <form class="login-form" novalidate @submit.prevent="submitLogin">
          <div class="field">
            <input
              ref="emailInputRef"
              v-model="emailInput"
              type="email"
              class="input"
              :class="{ 'guide-field': highlightEmailField }"
              autocomplete="email"
              placeholder="邮箱"
              :disabled="busy"
              @input="markGuideDone('loginFocused')"
            />
          </div>

          <div class="field">
            <input
              v-model="passwordInput"
              :type="showPassword ? 'text' : 'password'"
              class="input has-suffix"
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
              class="input is-mono"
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
            class="btn btn-primary btn-lg btn-block"
            :class="{ 'guide-cta': highlightLoginButton }"
            :disabled="!canSubmitLogin"
          >
            <span v-if="busy" class="spinner" aria-hidden="true" />
            <span>{{ busy ? "登录中..." : "登录" }}</span>
          </button>
        </form>

        <div class="login-links">
          <button
            type="button"
            class="text-link is-brand"
            @click="openWebsite('register')"
          >
            注册账号 ↗
          </button>
          <button
            type="button"
            class="text-link"
            @click="openWebsite('forgot')"
          >
            忘记密码
          </button>
        </div>
      </div>
    </section>

    <!-- 阶段 2：安装（极简主视口，所有专业细节收进底部更多选项） -->
    <section
      v-else-if="state"
      key="install"
      class="stage view-enter"
      :class="{ 'is-expanded': showMore || showFeedback }"
    >
      <div v-if="errorText" class="msg-banner is-error stage-alert" role="alert">
        <span>{{ errorText }}</span>
      </div>

      <div class="card focus-card install-hero-card">
        <!-- 状态徽章 -->
        <div class="hero-orb" :class="`is-${installPhase}`" aria-hidden="true">
          <span v-if="installPhase === 'running'" class="orb-ring" />
          <svg v-if="installPhase === 'ready'" viewBox="0 0 28 28" fill="none">
            <path
              d="M7 14.5 12 19.5 21 9.5"
              stroke="currentColor"
              stroke-width="2.6"
              stroke-linecap="round"
              stroke-linejoin="round"
            />
          </svg>
          <svg v-else-if="installPhase === 'failed'" viewBox="0 0 28 28" fill="none">
            <path
              d="M14 8.5v7.5"
              stroke="currentColor"
              stroke-width="2.5"
              stroke-linecap="round"
            />
            <circle cx="14" cy="19.5" r="1.6" fill="currentColor" />
          </svg>
          <svg v-else viewBox="0 0 28 28" fill="none">
            <circle cx="9.5" cy="9.5" r="2.7" fill="#ffffff" />
            <circle cx="18.5" cy="9.5" r="2.7" fill="#4ac984" />
            <circle cx="9.5" cy="18.5" r="2.7" fill="#4ac984" />
            <circle cx="18.5" cy="18.5" r="2.7" fill="#ffffff" />
          </svg>
        </div>

        <!-- 状态标题 -->
        <h1 class="hero-title">
          {{
            installPhase === "ready"
              ? "安装完成"
              : installPhase === "running"
                ? "正在安装"
                : installPhase === "failed"
                  ? "安装未完成"
                  : "准备就绪"
          }}
        </h1>

        <!-- 安装中：仅展示干净总进度条与当前轻动作 -->
        <div v-if="installPhase === 'running'" class="hero-progress">
          <div class="hero-progress-meta">
            <span>{{ runningStageLabel }}</span>
            <span class="hero-percent">{{ overallPercent }}%</span>
          </div>
          <div
            class="overall-bar"
            role="progressbar"
            :aria-valuenow="overallPercent"
            aria-valuemin="0"
            aria-valuemax="100"
          >
            <div class="overall-bar-fill" :style="{ width: `${overallPercent}%` }" />
          </div>
        </div>

        <!-- 异常时仅精简列出未完成项（失败已自动上报，无需用户手动提交） -->
        <div v-if="installPhase === 'failed'" class="failed-brief">
          <div v-for="row in failedRows" :key="row.id" class="failed-row">
            <span class="failed-name">{{ row.title }}</span>
            <span v-if="row.detail" class="failed-detail">{{ row.detail }}</span>
          </div>
        </div>

        <!-- 单一主操作区 -->
        <div class="hero-actions">
          <template v-if="installPhase === 'ready' && primaryLaunchApp">
            <button
              type="button"
              class="btn btn-primary btn-lg btn-block"
              :class="{ 'guide-cta': highlightLaunchButton }"
              @click="openTarget(primaryLaunchApp)"
            >
              {{ primaryLaunchApp === "orca" ? "打开 Orca" : "打开 CC Switch" }}
            </button>
          </template>

          <template v-else-if="installPhase === 'failed'">
            <button
              type="button"
              class="btn btn-primary btn-lg btn-block"
              :disabled="busy"
              @click="startInstall"
            >
              重试安装
            </button>
          </template>

          <template v-else>
            <button
              type="button"
              class="btn btn-primary btn-lg btn-block"
              :class="{ 'guide-cta': highlightInstallButton }"
              :disabled="state.running || busy"
              @click="startInstall"
            >
              <span v-if="state.running" class="spinner" aria-hidden="true" />
              <span>{{ state.running ? "正在安装..." : "一键安装" }}</span>
            </button>
          </template>
        </div>
      </div>

      <!-- 精简反馈区（按需展开） -->
      <section v-if="showFeedback" class="card feedback-card">
        <div class="feedback-head">
          <span class="feedback-title">问题反馈</span>
          <button
            type="button"
            class="text-link"
            :disabled="feedbackBusy"
            @click="showFeedback = false"
          >
            关闭
          </button>
        </div>

        <div class="feedback-controls">
          <select v-model="feedbackPlatform" class="feedback-select">
            <option value="">自动识别</option>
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
          class="feedback-textarea"
          maxlength="1000"
          rows="2"
          placeholder="选填：简述现象"
        />

        <div v-if="feedbackError" class="msg-banner is-error">
          <span>{{ feedbackError }}</span>
        </div>

        <div v-if="feedbackReceiptId" class="msg-banner is-ok">
          <span>编号：<code>{{ feedbackReceiptId }}</code></span>
          <button
            type="button"
            class="msg-action"
            @click="copyText(feedbackReceiptId, 'receipt')"
          >
            {{ copiedHint === "receipt" ? "已复制" : "复制" }}
          </button>
        </div>

        <div class="more-row">
          <span class="progress-meta">{{ feedbackDesc.length }} / 1000</span>
          <button
            type="button"
            class="btn btn-primary btn-sm"
            :disabled="feedbackBusy"
            @click="sendFeedback"
          >
            {{ feedbackBusy ? "提交中..." : "提交" }}
          </button>
        </div>
      </section>

      <!-- 底部折叠抽屉（所有专业明细、开关与高级工具集中隐藏于此） -->
      <div class="more-panel">
        <button
          type="button"
          class="more-trigger"
          :aria-expanded="showMore"
          @click="showMore = !showMore"
        >
          <span class="chevron" :class="{ open: showMore }" aria-hidden="true">▸</span>
          <span>{{ showMore ? "收起更多" : "更多选项" }}</span>
        </button>

        <div v-if="showMore" class="card more-body">
          <div class="more-head">
            <span class="more-section-label">安装详情</span>
            <label class="orca-switch">
              <input
                type="checkbox"
                :checked="state.installOrca"
                :disabled="state.running || busy"
                @change="toggleInstallOrca"
              />
              <span>含 Orca</span>
            </label>
          </div>

          <div class="comp-list">
            <div
              v-for="row in state.rows"
              :key="row.id"
              class="comp-item"
              :class="{
                'is-active': isRowActive(row),
                'is-failed': row.status === 'failed',
                'is-skipped': row.status === 'skipped',
              }"
            >
              <div class="comp-main">
                <div class="comp-left">
                  <PlatformMark :platform="row.id" />
                  <div class="comp-name-line">
                    <span class="comp-name">{{ row.title }}</span>
                    <span v-if="row.version" class="comp-ver">v{{ row.version }}</span>
                    <span v-if="row.selectedModel" class="model-chip">{{ row.selectedModel }}</span>
                  </div>
                </div>
                <span class="pill" :class="row.status">
                  {{ rowStatusText(row) }}
                </span>
              </div>

              <div
                v-if="row.status === 'downloading' && row.progressPercent != null"
                class="row-bar"
              >
                <div class="row-bar-fill" :style="{ width: `${row.progressPercent}%` }" />
              </div>

              <div v-if="row.status === 'failed' && row.detail" class="comp-err-line">
                {{ row.detail }}
              </div>
            </div>
          </div>

          <div v-if="state.installDir" class="dir-bar">
            <span class="dir-label">安装目录</span>
            <code class="path-mono" :title="state.installDir">{{ state.installDir }}</code>
            <button
              type="button"
              class="text-link is-brand"
              @click="copyText(state.installDir, 'dir')"
            >
              {{ copiedHint === "dir" ? "已复制" : "复制" }}
            </button>
          </div>

          <div class="more-row">
            <div class="more-tools">
              <button
                v-if="allReady && primaryLaunchApp === 'orca' && ccswitchReady"
                type="button"
                class="btn btn-sm"
                :disabled="state.running"
                @click="openTarget('ccswitch')"
              >
                打开 CC Switch
              </button>
              <button
                v-if="allReady"
                type="button"
                class="btn btn-sm"
                :disabled="state.running || busy"
                @click="startInstall"
              >
                重新检查
              </button>
              <button
                type="button"
                class="btn btn-sm"
                :disabled="busy || state.running"
                @click="restoreConfigs"
              >
                {{ confirmingRestore ? "确认恢复原配置" : "恢复原配置" }}
              </button>
              <button
                type="button"
                class="btn btn-sm"
                @click="showLogs = !showLogs"
              >
                {{ showLogs ? "收起日志" : `日志 (${state.events.length})` }}
              </button>
              <button
                type="button"
                class="btn btn-sm"
                @click="showFeedback ? (showFeedback = false) : openFeedbackPanel()"
              >
                问题反馈
              </button>
            </div>

            <button
              v-if="showLogs && state.events.length"
              type="button"
              class="text-link is-brand"
              @click="copyText(state.events.join('\n'), 'logs')"
            >
              {{ copiedHint === "logs" ? "已复制" : "复制日志" }}
            </button>
          </div>

          <div v-if="showLogs && state.events.length" class="log-box">
            <div v-for="(line, idx) in state.events" :key="idx">{{ line }}</div>
          </div>
        </div>
      </div>
    </section>
  </main>
</template>
