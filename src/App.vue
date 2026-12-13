<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from "vue";
import { readText, writeText } from "@tauri-apps/plugin-clipboard-manager";
import BrandLogo from "./BrandLogo.vue";
import PlatformMark from "./PlatformMark.vue";
import ThemeSwitch from "./ThemeSwitch.vue";
import { api, formatError, type SetupSnapshot, type StepStatus } from "./setup";

const state = ref<SetupSnapshot | null>(null);
const keyInput = ref("");
const busy = ref(false);
const errorText = ref("");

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
  pending: "待部署",
  downloading: "极速下载中",
  installing: "静默安装中",
  healing: "Codex 自愈中",
  verifying: "并发验证中",
  ready: "已就绪",
  skipped: "已跳过",
  failed: "未完成",
};

// 与网关 POST /v1/feedback 分类白名单保持严格一致
const categoryOptions = [
  { id: "下载与安装", label: "下载与安装" },
  { id: "客户端连接", label: "客户端连接" },
  { id: "密钥与权限", label: "密钥与权限" },
  { id: "平台识别", label: "平台识别" },
  { id: "其他", label: "其他" },
];


const allReady = computed(() => {
  const rows = state.value?.rows ?? [];
  return (
    rows.length > 0 &&
    rows.some((r) => r.status === "ready") &&
    rows.every((r) => r.status === "ready" || r.status === "skipped")
  );
});

const orcaReady = computed(() =>
  (state.value?.rows ?? []).some((r) => r.id === "orca" && r.status === "ready")
);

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
      failedRow && /(模型验证|探针|连接)/.test(failedRow.detail)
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
        <span v-if="state" class="badge">{{ state.target }}</span>
        <span v-if="state?.bundleMode === 'thin'" class="badge">按需极速版</span>
        <span v-if="state?.stubBundle" class="badge warn">开发占位包</span>
      </div>
      <div style="display: flex; align-items: center; gap: 8px">
        <button class="btn ghost" @click="showFeedback ? (showFeedback = false) : openFeedbackPanel()">
          {{ showFeedback ? "收起反馈" : "问题反馈" }}
        </button>
        <ThemeSwitch />
      </div>
    </header>

    <div v-if="errorText" class="error-banner">
      <span>{{ errorText }}</span>
      <button v-if="!showFeedback" class="btn-inline" @click="openFeedbackPanel">
        上报诊断反馈
      </button>
    </div>

    <section class="card">
      <div v-if="!state?.connected" class="key-row">
        <input
          v-model="keyInput"
          type="password"
          class="key-input"
          placeholder="粘贴 Token Matrix API Key（支持网页一键唤起带入）"
          @keydown.enter="connect"
        />
        <button class="btn" type="button" :disabled="busy" @click="pasteFromClipboard">
          粘贴
        </button>
        <button class="btn primary" :disabled="busy || !keyInput.trim()" @click="connect">
          {{ busy ? "正在校验..." : "验证并连接" }}
        </button>
      </div>
      <div v-else class="key-row" style="justify-content: space-between">
        <div>
          <div style="font-size: 14px; font-weight: 600">已连接 Token Matrix 密钥</div>
          <div style="font-size: 12.5px; color: var(--text-muted); margin-top: 2px">
            当前凭据：{{ state.maskedKey }} ·
            <template v-if="state.planReady">
              已授权激活 {{ state.authorizedAgentCount }} 个编程 Agent，配置将静默落盘至 CC Switch
            </template>
            <template v-else>供应商配置将静默落盘至 CC Switch</template>
          </div>
        </div>
        <div style="display: flex; gap: 8px">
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
      <div style="display: flex; justify-content: space-between; align-items: center">
        <div style="font-weight: 600; font-size: 14px">提交脱敏诊断反馈</div>
        <span style="font-size: 12px; color: var(--text-muted)">
          自动附带当前进程脱敏日志与自愈排障摘要（密钥与个人路径已隐藏）
        </span>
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
        placeholder="选填：补充您遇到的现象或网络/杀毒软件环境（最多 1000 字，切勿粘贴明文密钥）"
      />

      <div v-if="feedbackError" class="error-banner" style="margin: 0">
        <span>{{ feedbackError }}</span>
      </div>

      <div v-if="feedbackReceiptId" class="receipt-banner">
        <span>诊断反馈已提交，回执单号：<code>{{ feedbackReceiptId }}</code></span>
        <button class="btn-inline" @click="copyText(feedbackReceiptId, '已复制单号')">
          {{ copiedHint === "已复制单号" ? "已复制" : "复制单号" }}
        </button>
      </div>

      <div style="display: flex; justify-content: space-between; align-items: center">
        <span style="font-size: 12px; color: var(--text-muted)">
          {{ feedbackDesc.length }} / 1000
        </span>
        <div style="display: flex; gap: 8px">
          <button class="btn" :disabled="feedbackBusy" @click="showFeedback = false">关闭</button>
          <button class="btn primary" :disabled="feedbackBusy" @click="sendFeedback">
            {{ feedbackBusy ? "正在加密上报..." : "提交诊断反馈" }}
          </button>
        </div>
      </div>
    </section>

    <section v-if="state" class="card">
      <div style="display: flex; justify-content: space-between; align-items: center; gap: 8px; flex-wrap: wrap">
        <div style="font-weight: 600; font-size: 15px">
          {{ state.bundleMode === "thin" ? "按需极速工作环境" : "全量离线工作环境" }}
        </div>
        <div style="display: flex; align-items: center; gap: 10px">
          <label
            style="display: inline-flex; align-items: center; gap: 6px; font-size: 12.5px; color: var(--text-muted); cursor: pointer"
          >
            <input
              type="checkbox"
              :checked="state.installOrca"
              :disabled="state.running || busy"
              @change="toggleInstallOrca"
            />
            <span>安装 Orca 桌面工作台（约 216 MB）</span>
          </label>
          <span v-if="state.elapsedMs > 0" class="badge">
            耗时 {{ (state.elapsedMs / 1000).toFixed(1) }}s
          </span>
        </div>
      </div>

      <div class="rows">
        <div
          v-for="row in state.rows"
          :key="row.id"
          class="comp-row"
          :class="{ skipped: row.status === 'skipped' }"
        >
          <div class="comp-left">
            <PlatformMark :platform="row.id" />
            <div>
              <div class="comp-title">
                {{ row.title }}
                <span v-if="row.version" style="font-weight: 400; font-size: 12px; color: var(--text-muted)">
                  v{{ row.version }}
                </span>
                <span v-if="row.selectedModel" class="model-tag">{{ row.selectedModel }}</span>
              </div>
              <div class="comp-detail">{{ row.detail }}</div>
            </div>
          </div>
          <span class="pill" :class="row.status">
            {{
              row.status === "downloading" && row.progressPercent != null
                ? `下载 ${row.progressPercent}%`
                : row.status === "skipped" && row.kind === "cli"
                  ? "未授权跳过"
                  : statusLabels[row.status]
            }}
          </span>
        </div>
      </div>

      <div class="actions-bar">
        <button
          class="btn primary"
          :disabled="!state.connected || state.running || busy"
          @click="startInstall"
        >
          {{
            state.running
              ? "正在极速部署..."
              : allReady
                ? "重新核验环境"
                : state.bundleMode === "thin"
                  ? "一键按需极速安装"
                  : "一键极速离线安装"
          }}
        </button>

        <div style="display: flex; gap: 8px">
          <button
            v-if="state.hasFailure && !showFeedback"
            class="btn"
            @click="openFeedbackPanel"
          >
            上报诊断反馈
          </button>
          <button class="btn" :disabled="state.running" @click="openTarget('ccswitch')">
            管理 CC Switch
          </button>
          <button
            class="btn primary"
            v-if="orcaReady"
            :disabled="state.running"
            @click="openTarget('orca')"
          >
            打开 Orca 开始使用
          </button>
        </div>
      </div>
    </section>

    <section v-if="state && state.events.length" class="card">
      <div class="diag-header">
        <div>
          <span style="font-size: 12.5px; font-weight: 600">实时诊断流水</span>
          <span v-if="state.logFilePath" class="log-path-hint">
            · 已脱敏落盘 {{ state.logFilePath }}
          </span>
        </div>
        <button
          class="btn-inline"
          @click="copyText(state.events.join('\n'), '已复制日志')"
        >
          {{ copiedHint === "已复制日志" ? "已复制" : "复制摘要" }}
        </button>
      </div>
      <div class="log-box">
        <div v-for="(line, idx) in state.events" :key="idx">{{ line }}</div>
      </div>
    </section>
  </main>
</template>
