<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from "vue";
import { readText, writeText } from "@tauri-apps/plugin-clipboard-manager";
import BrandLogo from "./BrandLogo.vue";
import PlatformMark from "./PlatformMark.vue";
import ThemeSwitch from "./ThemeSwitch.vue";
import {
  api,
  formatError,
  type ComponentId,
  type ComponentRow,
  type SetupSnapshot,
  type StepStatus,
} from "./setup";

const state = ref<SetupSnapshot | null>(null);
const keyInput = ref("");
const busy = ref(false);
const errorText = ref("");

const showDetails = ref(false);
const showFeedback = ref(false);
const feedbackPlatform = ref<string>("");
const feedbackCategories = ref<string[]>([]);
const feedbackDesc = ref("");
const feedbackBusy = ref(false);
const feedbackReceiptId = ref("");
const feedbackError = ref("");
const copiedHint = ref("");
const confirmingRestore = ref(false);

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

const componentDescriptions: Record<ComponentId, string> = {
  ccswitch: "开源配置管理工具，自动帮您管理各编程助手的接口配置",
  orca: "开源桌面工作台，可在图形界面里直接使用各类编程助手（约 216 MB）",
  codex: "OpenAI 官方编程助手工具",
  claude: "Anthropic 官方 Claude 编程助手",
  agy: "Google 官方 Antigravity 编程助手",
};

// 与网关 POST /v1/feedback 分类白名单保持严格一致
const categoryOptions = [
  { id: "下载与安装", label: "下载与安装" },
  { id: "客户端连接", label: "客户端连接" },
  { id: "密钥与权限", label: "密钥与权限" },
  { id: "平台识别", label: "平台识别" },
  { id: "其他", label: "其他" },
];

const activeRows = computed(() =>
  (state.value?.rows ?? []).filter((r) => r.status !== "skipped")
);

const doneCount = computed(
  () => activeRows.value.filter((r) => r.status === "ready").length
);

const failedCount = computed(
  () => activeRows.value.filter((r) => r.status === "failed").length
);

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

const showOverallProgress = computed(() => {
  const s = state.value;
  if (!s) return false;
  return s.running || s.startedAt > 0 || allReady.value || failedCount.value > 0;
});

const progressSummary = computed(() => {
  const total = activeRows.value.length;
  if (total === 0) return "";
  if (state.value?.running) {
    return `安装中 ${doneCount.value}/${total} · ${overallPercent.value}%`;
  }
  if (failedCount.value > 0) {
    return `${doneCount.value}/${total} 已完成，${failedCount.value} 项未完成`;
  }
  if (allReady.value) {
    const secs =
      state.value && state.value.elapsedMs > 0
        ? ` · 用时 ${(state.value.elapsedMs / 1000).toFixed(1)}s`
        : "";
    return `全部完成${secs}`;
  }
  return "";
});

const orcaReady = computed(() =>
  (state.value?.rows ?? []).some((r) => r.id === "orca" && r.status === "ready")
);

const ccswitchReady = computed(() =>
  (state.value?.rows ?? []).some((r) => r.id === "ccswitch" && r.status === "ready")
);

function rowStatusText(row: ComponentRow): string {
  if (row.status === "downloading" && row.progressPercent != null) {
    return `下载 ${row.progressPercent}%`;
  }
  if (row.status === "skipped" && row.kind === "cli") {
    return "未开通";
  }
  return statusLabels[row.status];
}

async function refresh() {
  try {
    state.value = await api.snapshot();
  } catch (err) {
    errorText.value = formatError(err);
  }
  pollTimer = setTimeout(refresh, state.value?.running ? 500 : 2000);
}

onMounted(() => {
  void refresh();
});

onUnmounted(() => {
  if (pollTimer) clearTimeout(pollTimer);
});

async function pasteFromClipboard() {
  if (busy.value) return;
  try {
    const clip = (await readText())?.trim() ?? "";
    if (clip) {
      keyInput.value = clip;
    }
  } catch {
    // 忽略空剪贴板或权限限制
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

async function connect() {
  if (!keyInput.value.trim() || busy.value) return;
  busy.value = true;
  errorText.value = "";
  try {
    state.value = await api.connectKey(keyInput.value.trim());
    keyInput.value = "";
  } catch (err) {
    errorText.value = formatError(err);
  } finally {
    busy.value = false;
  }
}

async function disconnect() {
  if (busy.value || state.value?.running) return;
  busy.value = true;
  errorText.value = "";
  try {
    state.value = await api.disconnectKey();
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
  errorText.value = "";
  try {
    await api.openApp(app);
  } catch (err) {
    errorText.value = formatError(err);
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
      apiKeyOverride: !state.value?.connected && keyInput.value.trim() ? keyInput.value.trim() : null,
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
      <div class="brand">
        <BrandLogo />
        <span>Token Matrix 安装助手</span>
        <span v-if="state?.stubBundle" class="badge warn">测试模式</span>
      </div>
      <div class="topbar-actions">
        <button class="btn ghost" @click="showFeedback ? (showFeedback = false) : openFeedbackPanel()">
          {{ showFeedback ? "收起反馈" : "问题反馈" }}
        </button>
        <ThemeSwitch />
      </div>
    </header>

    <div v-if="errorText" class="error-banner">
      <span>{{ errorText }}</span>
      <button v-if="!showFeedback" class="btn-inline" @click="openFeedbackPanel">
        上报问题
      </button>
    </div>

    <section class="card">
      <div v-if="!state?.connected" class="key-row">
        <input
          v-model="keyInput"
          type="password"
          class="key-input"
          placeholder="粘贴 Token Matrix API Key"
          @keydown.enter="connect"
        />
        <button class="btn" type="button" :disabled="busy" @click="pasteFromClipboard">
          粘贴
        </button>
        <button class="btn primary" :disabled="busy || !keyInput.trim()" @click="connect">
          {{ busy ? "连接中..." : "连接" }}
        </button>
      </div>
      <div v-else class="key-row key-connected">
        <div class="key-summary">
          <div class="key-title-row">
            <span class="status-dot ok" aria-hidden="true" />
            <span class="key-title">已连接</span>
            <code class="key-mask">{{ state.maskedKey }}</code>
          </div>
          <div v-if="state.planReady" class="key-sub">
            已开通 {{ state.authorizedAgentCount }} 个编程助手
          </div>
        </div>
        <div class="key-actions">
          <button
            class="btn ghost"
            type="button"
            :disabled="busy || state.running"
            @click="restoreConfigs"
          >
            {{ confirmingRestore ? "确认恢复原配置" : "恢复原配置" }}
          </button>
          <button class="btn" :disabled="busy || state.running" @click="disconnect">更换密钥</button>
        </div>
      </div>
    </section>

    <section v-if="showFeedback" class="card feedback-card">
      <div class="section-head">
        <div class="section-title">提交问题反馈</div>
        <span class="muted-hint">自动附带脱敏日志，不会泄露密钥</span>
      </div>

      <div class="feedback-controls">
        <select v-model="feedbackPlatform" class="feedback-select">
          <option value="">自动关联异常组件</option>
          <option value="ccswitch">CC Switch</option>
          <option value="orca">Orca</option>
          <option value="codex">Codex CLI</option>
          <option value="claude">Claude Code</option>
          <option value="agy">Antigravity CLI</option>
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
        rows="3"
        placeholder="选填：简单描述您遇到的问题（切勿粘贴明文密钥）"
      />

      <div v-if="feedbackError" class="error-banner" style="margin: 0">
        <span>{{ feedbackError }}</span>
      </div>

      <div v-if="feedbackReceiptId" class="receipt-banner">
        <span>已收到反馈，编号：<code>{{ feedbackReceiptId }}</code></span>
        <button class="btn-inline" @click="copyText(feedbackReceiptId, '已复制编号')">
          {{ copiedHint === "已复制编号" ? "已复制" : "复制编号" }}
        </button>
      </div>

      <div class="section-head">
        <span class="muted-hint">{{ feedbackDesc.length }} / 1000</span>
        <div class="key-actions">
          <button class="btn" :disabled="feedbackBusy" @click="showFeedback = false">关闭</button>
          <button class="btn primary" :disabled="feedbackBusy" @click="sendFeedback">
            {{ feedbackBusy ? "提交中..." : "提交反馈" }}
          </button>
        </div>
      </div>
    </section>

    <section v-if="state" class="card">
      <div class="section-head">
        <div class="section-title-group">
          <span class="section-title">工作组件</span>
          <span v-if="progressSummary" class="progress-summary" :class="{ failed: failedCount > 0, ok: allReady }">
            {{ progressSummary }}
          </span>
        </div>
        <label class="orca-toggle" :title="componentDescriptions.orca">
          <input
            type="checkbox"
            :checked="state.installOrca"
            :disabled="state.running || busy"
            @change="toggleInstallOrca"
          />
          <span>同时安装 Orca</span>
        </label>
      </div>

      <div v-if="showOverallProgress" class="overall-progress" role="progressbar" :aria-valuenow="overallPercent" aria-valuemin="0" aria-valuemax="100">
        <div
          class="overall-progress-fill"
          :class="{ ok: allReady, failed: failedCount > 0 && !state.running }"
          :style="{ width: `${overallPercent}%` }"
        />
      </div>

      <div class="rows">
        <div
          v-for="row in state.rows"
          :key="row.id"
          class="comp-row"
          :class="{ skipped: row.status === 'skipped' }"
        >
          <div class="comp-main">
            <div class="comp-left">
              <div class="comp-tip-wrap" tabindex="0" :aria-label="`${row.title}：${componentDescriptions[row.id]}`">
                <PlatformMark :platform="row.id" />
                <div class="comp-text">
                  <div class="comp-title">
                    <span>{{ row.title }}</span>
                    <span v-if="row.version" class="comp-ver">v{{ row.version }}</span>
                    <span v-if="row.selectedModel" class="model-tag">{{ row.selectedModel }}</span>
                    <span class="info-dot" aria-hidden="true">?</span>
                  </div>
                  <div class="comp-detail">
                    <span>{{ row.detail }}</span>
                    <span
                      v-if="row.kind === 'desktop' && row.installPath"
                      class="comp-loc"
                      :title="row.installPath"
                    >
                      · {{ row.installPath }}
                    </span>
                  </div>
                </div>
                <div class="comp-tooltip" role="tooltip">
                  {{ componentDescriptions[row.id] }}
                </div>
              </div>
            </div>
            <span class="pill" :class="row.status">
              {{ rowStatusText(row) }}
            </span>
          </div>

          <div
            v-if="row.status === 'downloading' && row.progressPercent != null"
            class="row-progress"
          >
            <div class="row-progress-fill" :style="{ width: `${row.progressPercent}%` }" />
          </div>
        </div>
      </div>

      <div v-if="state.installDir" class="install-dir-bar">
        <span class="install-dir-label">安装目录</span>
        <code class="path-mono" :title="state.installDir">{{ state.installDir }}</code>
        <button
          type="button"
          class="btn-inline"
          @click="copyText(state.installDir, '已复制目录')"
        >
          {{ copiedHint === "已复制目录" ? "已复制" : "复制" }}
        </button>
      </div>

      <div class="actions-bar">
        <button
          class="btn primary"
          :disabled="!state.connected || state.running || busy"
          @click="startInstall"
        >
          {{
            state.running
              ? "正在安装..."
              : failedCount > 0
                ? "重试安装"
                : allReady
                  ? "重新检查"
                  : "一键安装"
          }}
        </button>

        <div class="key-actions">
          <button
            v-if="state.hasFailure && !showFeedback"
            class="btn"
            @click="openFeedbackPanel"
          >
            上报问题
          </button>
          <button
            v-if="ccswitchReady || allReady"
            class="btn"
            :disabled="state.running"
            @click="openTarget('ccswitch')"
          >
            打开 CC Switch
          </button>
          <button
            v-if="orcaReady"
            class="btn primary"
            :disabled="state.running"
            @click="openTarget('orca')"
          >
            打开 Orca
          </button>
        </div>
      </div>
    </section>

    <section v-if="state && state.events.length" class="card details-card">
      <button
        type="button"
        class="details-toggle"
        :aria-expanded="showDetails"
        @click="showDetails = !showDetails"
      >
        <span class="details-toggle-left">
          <span class="chevron" :class="{ open: showDetails }" aria-hidden="true">▸</span>
          <span>{{ showDetails ? "收起详细信息" : "查看详细信息与日志" }}</span>
          <span class="details-count">{{ state.events.length }} 条</span>
        </span>
        <span v-if="!showDetails" class="muted-hint">点击展开</span>
      </button>

      <div v-if="showDetails" class="details-body">
        <div class="diag-header">
          <div class="diag-meta">
            <span class="badge">{{ state.target }}</span>
            <span v-if="state.logFilePath" class="log-path-hint" :title="state.logFilePath">
              日志：{{ state.logFilePath }}
            </span>
          </div>
          <button
            type="button"
            class="btn-inline"
            @click="copyText(state.events.join('\n'), '已复制日志')"
          >
            {{ copiedHint === "已复制日志" ? "已复制" : "复制日志" }}
          </button>
        </div>
        <div class="log-box">
          <div v-for="(line, idx) in state.events" :key="idx">{{ line }}</div>
        </div>
      </div>
    </section>
  </main>
</template>
