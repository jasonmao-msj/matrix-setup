<script setup lang="ts">
withDefaults(
  defineProps<{
    size?: "sm" | "md";
  }>(),
  { size: "md" }
);
</script>

<template>
  <span class="brand-lockup" :class="size === 'sm' ? 'is-sm' : ''">
    <span class="brand-mark" aria-hidden="true">
      <svg viewBox="0 0 24 24">
        <circle cx="8" cy="8" r="2.5" fill="#4ac984" />
        <circle cx="16" cy="8" r="2.5" fill="#e7f8ee" opacity="0.92" />
        <circle cx="8" cy="16" r="2.5" fill="#e7f8ee" opacity="0.92" />
        <circle cx="16" cy="16" r="2.5" fill="#07c160" />
      </svg>
    </span>
    <span class="brand-wordmark">TokenMatrix</span>
  </span>
</template>
