import assert from "node:assert/strict";
import test from "node:test";
import type { ComponentRow } from "../src/setup.ts";
import {
  buildRunningTickerMessages,
  formatHealingTickerMessage,
  formatRowStatusText,
  formatRowStatusTooltip,
  formatRowSubDetail,
} from "../src/statusCopy.ts";

function makeRow(overrides: Partial<ComponentRow>): ComponentRow {
  return {
    id: "ccswitch",
    title: "CC Switch",
    kind: "desktop",
    status: "pending",
    installed: false,
    installedVersion: null,
    needsUpgrade: false,
    upgradeReason: null,
    version: "4.0.51",
    selectedModel: null,
    progressPercent: null,
    installPath: null,
    detail: "",
    ...overrides,
  };
}

test("formatRowStatusText：按安装、升级、复用与兜底修复场景区分状态标签", () => {
  assert.equal(
    formatRowStatusText(
      makeRow({
        status: "installing",
        needsUpgrade: true,
        detail: "正在退出旧版以准备升级...",
      })
    ),
    "升级中"
  );

  assert.equal(
    formatRowStatusText(
      makeRow({
        id: "codex",
        title: "Codex CLI",
        kind: "cli",
        status: "installing",
        installed: true,
        detail: "本机已安装 v0.159.3（直接复用）",
      })
    ),
    "已复用"
  );

  assert.equal(
    formatRowStatusText(
      makeRow({
        status: "healing",
        needsUpgrade: true,
        detail: "旧版进程退出受阻，正在自动处理 (1/3)...",
      })
    ),
    "升级处理中"
  );

  assert.equal(
    formatRowStatusText(
      makeRow({
        status: "healing",
        needsUpgrade: false,
        detail: "正在自动处理代理冲突 (1/3)...",
      })
    ),
    "修复中"
  );

  assert.equal(
    formatRowStatusText(
      makeRow({
        status: "pending",
        needsUpgrade: true,
        detail: "已下载，等待更新...",
      })
    ),
    "待更新"
  );

  assert.equal(
    formatRowStatusText(
      makeRow({
        status: "pending",
        needsUpgrade: true,
        detail: "当前 v3.20.0，需升级至 v4.0.51",
      })
    ),
    "需升级"
  );
});

test("formatHealingTickerMessage：根据后端 detail 场景透出精准修复文案，不再笼统只写异常", () => {
  assert.equal(
    formatHealingTickerMessage(
      makeRow({
        status: "healing",
        needsUpgrade: true,
        detail: "旧版进程退出受阻，正在自动处理 (1/3)...",
      })
    ),
    "正在关闭旧版 CC Switch 进程以完成升级…"
  );

  assert.equal(
    formatHealingTickerMessage(
      makeRow({
        status: "healing",
        detail: "正在自动处理代理冲突 (1/3)...",
      })
    ),
    "正在处理 CC Switch 本地代理冲突…"
  );

  assert.equal(
    formatHealingTickerMessage(
      makeRow({
        id: "codex",
        title: "Codex CLI",
        kind: "cli",
        status: "healing",
        detail: "正在自动处理模型验收异常 (1/3)...",
      })
    ),
    "正在排查 Codex CLI 连接异常…"
  );

  assert.equal(
    formatHealingTickerMessage(
      makeRow({
        status: "healing",
        needsUpgrade: true,
        detail: "正在自动处理异常 (1/3)...",
      })
    ),
    "升级 CC Switch 遇阻，正在自动处理…"
  );

  assert.equal(
    formatHealingTickerMessage(
      makeRow({
        status: "healing",
        needsUpgrade: false,
        detail: "正在自动处理异常 (1/3)...",
      })
    ),
    "自动修复 CC Switch 异常…"
  );
});

test("buildRunningTickerMessages：存在真实活跃动作时优先播报主动作，不被已复用 CLI 抢占", () => {
  const rows = [
    makeRow({
      id: "codex",
      title: "Codex CLI",
      kind: "cli",
      status: "installing",
      installed: true,
      detail: "本机已安装 v0.159.3（直接复用）",
    }),
    makeRow({
      id: "ccswitch",
      title: "CC Switch",
      kind: "desktop",
      status: "installing",
      needsUpgrade: true,
      detail: "正在退出旧版以准备升级...",
    }),
  ];

  assert.deepEqual(buildRunningTickerMessages(rows), [
    "正在退出旧版 CC Switch，准备升级…",
  ]);

  // 仅有已复用 CLI 时才回退显示已复用提示
  assert.deepEqual(buildRunningTickerMessages([rows[0]]), [
    "已复用本机 Codex CLI，等待检查…",
  ]);
});

test("formatRowSubDetail 与 formatRowStatusTooltip：活跃态透出后端 detail，不被旧 upgradeReason 遮挡", () => {
  const upgradingStop = makeRow({
    status: "installing",
    needsUpgrade: true,
    upgradeReason: "已装版本 v3.20.0 低于最低要求 v4.0.45",
    detail: "正在退出旧版以准备升级...",
  });
  assert.equal(formatRowSubDetail(upgradingStop), "正在退出旧版以准备升级...");
  assert.equal(formatRowStatusTooltip(upgradingStop, true), "正在退出旧版以准备升级...");

  const pendingUpgrade = makeRow({
    status: "pending",
    needsUpgrade: true,
    upgradeReason: "已装版本 v3.20.0 低于最低要求 v4.0.45",
    detail: "当前 v3.20.0，需升级至 v4.0.51",
  });
  assert.equal(formatRowSubDetail(pendingUpgrade), null);
  assert.equal(
    formatRowStatusTooltip(pendingUpgrade, false),
    "已装版本 v3.20.0 低于最低要求 v4.0.45"
  );

  const failedRow = makeRow({
    status: "failed",
    detail: "连接检查未通过",
  });
  assert.equal(formatRowSubDetail(failedRow), null);
});
