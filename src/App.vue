<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from "vue";
import BrandLogo from "./BrandLogo.vue";
import PlatformMark from "./PlatformMark.vue";
import ThemeSwitch from "./ThemeSwitch.vue";
import { api, formatError, type SetupSnapshot, type StepStatus } from "./setup";

const state = ref<SetupSnapshot | null>(null);
const keyInput = ref("");
const busy = ref(false);
const errorText = ref("");
let pollTimer: ReturnType<typeof setTimeout> | undefined;

const statusLabels: Record<StepStatus, string> = {
  pending: "待部署",
  installing: "离线安装中",
  healing: "Codex 自愈中",
  verifying: "并发验证中",
  ready: "已就绪",
  failed: "未完成",
};

const allReady = computed(() => {
  const rows = state.value?.rows ?? [];
  return rows.length > 0 && rows.every((r) => r.status === "ready");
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

async function openTarget(app: "orca" | "ccswitch") {
  errorText.value = "";
  try {
    await api.openApp(app);
  } catch (err) {
    errorText.value = formatError(err);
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
        <span v-if="state?.stubBundle" class="badge warn">开发占位离线包</span>
      </div>
      <ThemeSwitch />
    </header>

    <div v-if="errorText" class="error-banner">{{ errorText }}</div>

    <section class="card">
      <div v-if="!state?.connected" class="key-row">
        <input
          v-model="keyInput"
          type="password"
          class="key-input"
          placeholder="粘贴 Token Matrix API Key（支持网页一键唤起带入）"
          @keydown.enter="connect"
        />
        <button class="btn primary" :disabled="busy || !keyInput.trim()" @click="connect">
          保存并继续
        </button>
      </div>
      <div v-else class="key-row" style="justify-content: space-between">
        <div>
          <div style="font-size: 14px; font-weight: 600">已连接 Token Matrix 密钥</div>
          <div style="font-size: 12.5px; color: var(--text-muted); margin-top: 2px">
            当前凭据：{{ state.maskedKey }} · 供应商配置将静默落盘至 CC Switch
          </div>
        </div>
        <button class="btn" :disabled="busy || state.running" @click="disconnect">更换密钥</button>
      </div>
    </section>

    <section v-if="state" class="card">
      <div style="display: flex; justify-content: space-between; align-items: center">
        <div style="font-weight: 600; font-size: 15px">全量离线工作环境</div>
        <span v-if="state.elapsedMs > 0" class="badge">
          耗时 {{ (state.elapsedMs / 1000).toFixed(1) }}s
        </span>
      </div>

      <div class="rows">
        <div v-for="row in state.rows" :key="row.id" class="comp-row">
          <div class="comp-left">
            <PlatformMark :platform="row.id" />
            <div>
              <div class="comp-title">
                {{ row.title }}
                <span v-if="row.version" style="font-weight: 400; font-size: 12px; color: var(--text-muted)">
                  v{{ row.version }}
                </span>
              </div>
              <div class="comp-detail">{{ row.detail }}</div>
            </div>
          </div>
          <span class="pill" :class="row.status">{{ statusLabels[row.status] }}</span>
        </div>
      </div>

      <div class="actions-bar">
        <button
          class="btn primary"
          :disabled="!state.connected || state.running || busy"
          @click="startInstall"
        >
          {{ state.running ? "正在极速部署..." : allReady ? "重新核验环境" : "一键极速离线安装" }}
        </button>

        <div style="display: flex; gap: 8px">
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
      <div style="font-size: 12.5px; font-weight: 600; margin-bottom: 8px">实时诊断流水</div>
      <div class="log-box">
        <div v-for="(line, idx) in state.events" :key="idx">{{ line }}</div>
      </div>
    </section>
  </main>
</template>
