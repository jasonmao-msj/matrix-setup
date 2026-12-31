<script setup lang="ts">
import ccswitch from "./assets/platforms/ccswitch.png";
import orca from "./assets/platforms/orca.svg";
import codex from "./assets/platforms/codex-mark.png";
import claude from "./assets/platforms/claude-code.svg";
import agy from "./assets/platforms/antigravity.png";
import grok from "./assets/platforms/grok.svg";

defineProps<{ platform: string }>();
const marks: Record<string, string> = { ccswitch, orca, codex, claude, agy, grok };
</script>

<template>
  <span class="platform-mark-wrap" :class="`is-${platform}`">
    <img v-if="marks[platform]" class="platform-mark" :src="marks[platform]" alt="" />
    <svg v-else class="platform-mark" viewBox="0 0 40 40" fill="none" aria-hidden="true">
      <path d="m20 4 16 16-16 16L4 20z" stroke="currentColor" stroke-width="2" />
    </svg>
  </span>
</template>
