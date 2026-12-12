<script setup lang="ts">
import { computed, onUnmounted, ref, watchEffect } from "vue";

type Mode = "system" | "light" | "dark";
const storageKey = "token-matrix.appearance";

function readMode(): Mode {
  try {
    const value = localStorage.getItem(storageKey);
    return value === "dark" || value === "light" ? value : "system";
  } catch { return "system"; }
}

const mode = ref<Mode>(readMode());
const systemTheme = window.matchMedia("(prefers-color-scheme: dark)");
const systemDark = ref(systemTheme.matches);
const syncSystem = () => { systemDark.value = systemTheme.matches; };
systemTheme.addEventListener("change", syncSystem);
onUnmounted(() => systemTheme.removeEventListener("change", syncSystem));
const systemMode = computed(() => systemDark.value ? "dark" : "light");
const appearance = computed(() => mode.value === "system" ? systemMode.value : mode.value);
const toggleLabel = computed(() => appearance.value === "dark" ? "切换为浅色" : "切换为深色");
watchEffect(() => { document.documentElement.dataset.theme = appearance.value; });

function toggleTheme() {
  const next = appearance.value === "dark" ? "light" : "dark";
  mode.value = next === systemMode.value ? "system" : next;
  try { localStorage.setItem(storageKey, mode.value); }
  catch { /* 存储不可用时仍在当前窗口应用外观。 */ }
}
</script>

<template>
  <button type="button" class="theme-switch" :aria-label="toggleLabel" :title="toggleLabel" @click="toggleTheme">
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path v-if="appearance === 'light'" d="M20.5 14a8.6 8.6 0 0 1-10.5-11 9 9 0 1 0 10.5 11z" />
      <path v-else d="M16 12a4 4 0 1 1-8 0 4 4 0 0 1 8 0z M12 2v2 M12 20v2 M2 12h2 M20 12h2 M5 5l1.5 1.5 M17.5 17.5 19 19 M19 5l-1.5 1.5 M6.5 17.5 5 19" />
    </svg>
  </button>
</template>
