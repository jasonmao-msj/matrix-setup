import assert from "node:assert/strict";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import {
  buildDraftCaseFromReport,
  sanitizePublicText,
} from "../scripts/draft-case-from-report.mjs";
import { scanTextForPiiAndSecrets } from "./real-device/lib/case-loader.mjs";

test("draft-case-from-report.mjs 对管理后台 metrics/:id 执行公开仓强脱敏并生成合法 draft Case", async () => {
  const tmpCases = await fs.mkdtemp(path.join(os.tmpdir(), "tm-draft-cases-"));
  try {
    const sensitiveMetricsDetail = {
      id: "9f8e7d6c-1234-4abc-9def-0123456789ab",
      reportKey: "rk-client-12345",
      userId: 42019,
      userEmail: "alice.realuser@company-secret.com",
      keyFingerprint: "sk-tm-ab***89",
      appVersion: "0.4.0",
      outcome: "failed",
      aiFallback: false,
      aiFallbackCount: 0,
      aiFallbackHealed: false,
      elapsedMs: 42310,
      device: { os: "windows", arch: "x64", osVersion: "11", target: "windows-x64", installOrca: true },
      components: [
        { id: "claude", title: "Claude Code", status: "failed", detail: "LiteLLM conflict" },
        { id: "codex", title: "Codex CLI", status: "ready" },
      ],
      aiTasks: [],
      summary:
        "Claude Code 探针失败，用户路径 C:\\Users\\AliceZhang\\.claude\\settings.json 残留旧网关 192.168.10.22:7890",
      errorMessage:
        "auth failed for alice.realuser@company-secret.com with Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.payload.sig and sk-live1234567890abcdefghijklmnop",
      logs: "RAW SECRET LOG LINE MUST NEVER APPEAR IN CASE JSON sk-live9999999999999999999",
      createdAt: "2026-12-14T11:30:00.000Z",
    };

    const draft = await buildDraftCaseFromReport(sensitiveMetricsDetail, {
      sourceKind: "metrics",
      slug: "claude-proxy-regression",
      casesDir: tmpCases,
    });

    assert.equal(draft.status, "draft");
    assert.equal(draft.scene, "B-老用户脏电脑"); // IP 被脱敏为 <internal-ip>，按 Claude 冲突归入 B 类
    assert.deepEqual(draft.platforms, ["windows"]);
    assert.equal(draft.fromFeedback.reportId, "9f8e7d6c-1234-4abc-9def-0123456789ab");
    assert.equal(draft.fromFeedback.date, "2026-12-14");

    const serialized = JSON.stringify(draft);
    assert.ok(!serialized.includes("42019"), "不得泄露 userId");
    assert.ok(!serialized.includes("alice.realuser"), "不得泄露 userEmail");
    assert.ok(!serialized.includes("company-secret.com"), "不得泄露邮箱域名");
    assert.ok(!serialized.includes("sk-tm-ab"), "不得泄露 keyFingerprint");
    assert.ok(!serialized.includes("AliceZhang"), "不得泄露本机 Windows 用户名");
    assert.ok(!serialized.includes("192.168.10.22"), "不得泄露私网 IP");
    assert.ok(!serialized.includes("sk-live123456"), "不得泄露 API Key");
    assert.ok(!serialized.includes("RAW SECRET LOG LINE"), "绝不得把原始 logs 写进 Case JSON");
    assert.deepEqual(scanTextForPiiAndSecrets(serialized, draft.id), []);
  } finally {
    await fs.rm(tmpCases, { recursive: true, force: true });
  }
});

test("draft-case-from-report.mjs 支持从本地导出的 /v1/feedback JSON 起草脱敏 Case", async () => {
  const tmpCases = await fs.mkdtemp(path.join(os.tmpdir(), "tm-draft-fb-"));
  try {
    const exportedFeedback = {
      id: "550e8400-e29b-41d4-a716-446655440000",
      created_at: "2026-12-14T08:00:00Z",
      os: "macos",
      app_version: "0.4.0",
      platform: "codex",
      categories: ["安装受阻"],
      stage: "installing",
      description:
        "在 /Users/bobsmith/.codex/config.toml 中旧字段冲突导致启动警告，联系 bob@private.org",
    };

    const draft = await buildDraftCaseFromReport(exportedFeedback, {
      sourceKind: "feedback",
      slug: "codex-toml-warning",
      casesDir: tmpCases,
    });

    assert.equal(draft.status, "draft");
    assert.equal(draft.scene, "B-老用户脏电脑");
    assert.equal(draft.id, "B01-codex-toml-warning");
    assert.deepEqual(draft.platforms, ["macos"]);
    const serialized = JSON.stringify(draft);
    assert.ok(!serialized.includes("bobsmith"), "应脱敏 macOS 用户名路径");
    assert.ok(!serialized.includes("bob@private.org"), "应脱敏反馈正文中的邮箱");
    assert.deepEqual(scanTextForPiiAndSecrets(serialized, draft.id), []);

    // Sanity check direct helper
    assert.equal(
      sanitizePublicText("path /Users/charlie/a email c@d.io key sk-abcdef1234567890"),
      "path ~/a email <redacted-email> key <redacted-key>"
    );
  } finally {
    await fs.rm(tmpCases, { recursive: true, force: true });
  }
});
