import { readFileSync } from "node:fs";
import { expect, test } from "@playwright/test";

test("极简闭环：邮箱 2FA 登录 -> 液态玻璃无框一键安装与进度轮播 -> 打开 Orca、AI 修复、展开高阶详情与日志反馈", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const mockState = {
      appVersion: "0.4.2",
      connected: false,
      accountEmail: null as string | null,
      maskedKey: null as string | null,
      planReady: false,
      needsRecharge: false,
      rechargeNotice: null as string | null,
      authorizedAgentCount: 0,
      target: "windows-x64",
      bundleMode: "thin" as "offline" | "thin",
      installOrca: true,
      hasInstalled: false,
      aiRepair: {
        running: false,
        phase: "idle" as
          | "idle"
          | "preparing"
          | "running"
          | "waitingUser"
          | "verifying"
          | "succeeded"
          | "failed"
          | "cancelled",
        component: null as string | null,
        engine: null as string | null,
        round: 0,
        maxRounds: 3,
        startedAt: 0,
        elapsedMs: 0,
        message: "",
        steps: [] as Array<{
          id: number;
          kind: "read" | "write" | "verify" | "user";
          text: string;
          detail: string | null;
          timestampMs: number;
        }>,
        touchedFiles: [] as string[],
        pendingQuestion: null as null | {
          id: string;
          question: string;
          options: Array<{ id: string; label: string; recommended: boolean; danger: boolean }>;
          allowFreeText: boolean;
        },
        hasPendingNote: false,
        lastResult: null as null | {
          ok: boolean;
          component: string;
          engine: string | null;
          rounds: number;
          elapsedMs: number;
          summary: string;
          error: string | null;
          touchedFiles?: string[];
        },
      },
      installDir: "C:\\Users\\demo\\.local\\bin",
      stubBundle: false,
      running: false,
      hasFailure: false,
      logFilePath: "~\\AppData\\Roaming\\com.tokenmatrix.setup\\logs\\setup.log",
      startedAt: 0,
      elapsedMs: 0,
      rows: [
        {
          id: "codex",
          title: "Codex CLI",
          kind: "cli",
          status: "pending",
          installed: false,
          hasOriginalConfig: true,
          configMode: "tokenMatrix",
          activeProviderId: "token-matrix",
          activeProviderName: "Token Matrix",
          providers: [],
          version: "0.177.3",
          selectedModel: null as string | null,
          progressPercent: null as number | null,
          installPath: null as string | null,
          detail: "",
          modelProbes: [] as Array<{
            model: string;
            tier: string;
            ok: boolean;
            elapsedMs: number;
            error: string | null;
          }>,
        },
        {
          id: "claude",
          title: "Claude Code",
          kind: "cli",
          status: "pending",
          installed: false,
          hasOriginalConfig: false,
          configMode: "tokenMatrix",
          activeProviderId: "token-matrix",
          activeProviderName: "Token Matrix",
          providers: [],
          version: "2.1.334",
          selectedModel: null as string | null,
          progressPercent: null as number | null,
          installPath: null as string | null,
          detail: "",
          modelProbes: [] as Array<{
            model: string;
            tier: string;
            ok: boolean;
            elapsedMs: number;
            error: string | null;
          }>,
        },
        {
          id: "agy",
          title: "Antigravity CLI",
          kind: "cli",
          status: "pending",
          installed: false,
          hasOriginalConfig: false,
          configMode: "tokenMatrix",
          activeProviderId: null as string | null,
          activeProviderName: null as string | null,
          providers: [],
          version: "1.5.30",
          selectedModel: null as string | null,
          progressPercent: null as number | null,
          installPath: null as string | null,
          detail: "",
        },
        {
          id: "ccswitch",
          title: "CC Switch",
          kind: "desktop",
          status: "pending",
          installed: false,
          version: "4.0.54",
          selectedModel: null as string | null,
          progressPercent: null as number | null,
          installPath: null as string | null,
          detail: "",
        },
        {
          id: "orca",
          title: "Orca",
          kind: "desktop",
          status: "pending",
          installed: false,
          version: "1.4.299",
          selectedModel: null as string | null,
          progressPercent: null as number | null,
          installPath: null as string | null,
          detail: "",
        },
      ],
      events: ["[12:00:00] Token Matrix Setup 启动"],
    };

    const calls: Array<{ cmd: string; args: Record<string, unknown> }> = [];
    const mockWin = window as unknown as {
      __MOCK_CALLS__?: typeof calls;
      __SET_RUNNING__?: () => void;
      __SET_FAILURE__?: () => void;
      __TAURI_INTERNALS__?: unknown;
    };
    mockWin.__MOCK_CALLS__ = calls;
    mockWin.__SET_RUNNING__ = () => {
      mockState.running = true;
      mockState.rows[0].status = "ready";
      mockState.rows[0].installed = true;
      mockState.rows[1].status = "installing";
    };
    mockWin.__SET_FAILURE__ = () => {
      mockState.running = false;
      mockState.hasFailure = true;
      mockState.rows[0].status = "failed";
      mockState.rows[0].detail = "连接检查未通过";
    };

    mockWin.__TAURI_INTERNALS__ = {
      transformCallback: () => 1,
      invoke: async (cmd: string, args: Record<string, unknown> = {}) => {
        calls.push({ cmd, args });
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_open_website") return null;
        if (cmd === "setup_login_email") {
          const req = (args.request ?? {}) as {
            email?: string;
            password?: string;
            totpCode?: string | null;
          };
          if (req.email === "nokey@example.com") {
            throw {
              code: "NO_API_KEY",
              message: "该账号尚未开通模型钱包，请先前往官网充值",
              actionPath: "/console/wallet?from=installer",
            };
          }
          if (req.email === "2fa@example.com" && !req.totpCode) {
            throw {
              code: "TOTP_REQUIRED",
              message: "请输入两步验证码",
            };
          }
          mockState.connected = true;
          mockState.accountEmail = req.email ?? "demo@example.com";
          mockState.maskedKey = "sk-t••••3456";
          mockState.planReady = true;
          mockState.authorizedAgentCount = 2;
          mockState.rows[0].selectedModel = "gpt-6.3-astra";
          mockState.rows[1].selectedModel = "claude-sonnet-5-5";
          mockState.rows[2].status = "skipped";
          return structuredClone(mockState);
        }
        if (cmd === "setup_get_repair_config") {
          return {
            version: 2,
            updatedAt: "2026-12-14T00:00:00Z",
            skillMarkdown: "# Server Repair SKILL",
            components: [
              {
                id: "claude",
                label: "Claude Code",
                issues: [
                  {
                    id: "claude-model-list",
                    label: "模型列表不对 / 用不了 Opus",
                    description: "档位映射异常",
                    symptomPrompt: "检查 Claude 档位配置",
                  },
                ],
              },
            ],
          };
        }
        if (cmd === "setup_start_ai_repair") {
          const req = (args.request ?? {}) as { component?: string };
          mockState.aiRepair = {
            running: true,
            phase: "running",
            component: req.component ?? "claude",
            engine: "Codex CLI",
            round: 1,
            maxRounds: 3,
            startedAt: Date.now() - 4000,
            elapsedMs: 4000,
            message: "查看 ~/.claude/settings.json",
            steps: [
              {
                id: 1,
                kind: "read",
                text: "查看 ~/.claude/settings.json",
                detail: null,
                timestampMs: Date.now() - 2000,
              },
              {
                id: 2,
                kind: "write",
                text: "修改 ~/.claude/settings.json",
                detail: "清理冲突键 ANTHROPIC_MODEL",
                timestampMs: Date.now() - 1000,
              },
            ],
            touchedFiles: ["~/.claude/settings.json"],
            pendingQuestion: null,
            hasPendingNote: false,
            lastResult: null,
          };
          return structuredClone(mockState);
        }
        if (cmd === "setup_note_ai_repair") {
          const req = (args.request ?? {}) as { text?: string };
          mockState.aiRepair.steps.push({
            id: mockState.aiRepair.steps.length + 1,
            kind: "user",
            text: `补充：${req.text ?? ""}`,
            detail: null,
            timestampMs: Date.now(),
          });
          mockState.aiRepair.hasPendingNote = true;
          return structuredClone(mockState);
        }
        if (cmd === "setup_reorient_ai_repair") {
          mockState.aiRepair.hasPendingNote = false;
          mockState.aiRepair.phase = "waitingUser";
          mockState.aiRepair.pendingQuestion = {
            id: "q-1",
            question: "检测到旧版 claude 遮蔽了新版，怎么处理？",
            options: [
              {
                id: "prefer_new",
                label: "优先使用新版并清理冲突配置",
                recommended: true,
                danger: false,
              },
              {
                id: "keep_old",
                label: "仅修复配置文件",
                recommended: false,
                danger: false,
              },
            ],
            allowFreeText: true,
          };
          return structuredClone(mockState);
        }
        if (cmd === "setup_reply_ai_repair") {
          mockState.aiRepair.running = false;
          mockState.aiRepair.phase = "succeeded";
          mockState.aiRepair.pendingQuestion = null;
          mockState.aiRepair.elapsedMs = 9500;
          mockState.aiRepair.lastResult = {
            ok: true,
            component: "claude",
            engine: "Codex CLI",
            rounds: 1,
            elapsedMs: 9500,
            summary: "Claude Code 配置清洁度检查及 3/3 个主模型验收全部通过",
            error: null,
            touchedFiles: ["~/.claude/settings.json"],
          };
          return structuredClone(mockState);
        }
        if (cmd === "setup_cancel_ai_repair") {
          mockState.aiRepair.running = false;
          mockState.aiRepair.phase = "cancelled";
          mockState.aiRepair.pendingQuestion = null;
          return structuredClone(mockState);
        }
        if (cmd === "plugin:clipboard-manager|write_text") {
          return String(args.text ?? "");
        }
        if (cmd === "setup_start_install") {
          mockState.running = false;
          mockState.hasInstalled = true;
          mockState.startedAt = 1000;
          mockState.elapsedMs = 38500;
          mockState.rows[0].status = "ready";
          mockState.rows[0].installed = true;
          mockState.rows[0].modelProbes = [
            { model: "gpt-6.3-astra", tier: "旗舰", ok: true, elapsedMs: 900, error: null },
          ];
          mockState.rows[1].status = "ready";
          mockState.rows[1].installed = true;
          mockState.rows[1].modelProbes = [
            { model: "claude-opus-5-5", tier: "旗舰", ok: true, elapsedMs: 1100, error: null },
          ];
          mockState.rows[3].status = "ready";
          mockState.rows[3].installed = true;
          mockState.rows[4].status = "ready";
          mockState.rows[4].installed = true;
          mockState.events.push("[12:00:38] 安装与连接检查全部完成");
          return structuredClone(mockState);
        }
        if (cmd === "setup_restore_configs") {
          mockState.events.push("[12:01:00] 已恢复客户端原始配置备份");
          return structuredClone(mockState);
        }
        if (cmd === "setup_submit_feedback") {
          return { id: "550e8400-e29b-41d4-a716-446655440000" };
        }
        if (cmd === "setup_open_app") return null;
        if (cmd === "setup_check_update") {
          return {
            currentVersion: "0.4.2",
            latestVersion: "0.4.2",
            hasUpdate: false,
            publishedAt: "2026-12-14T08:00:00Z",
            fileSize: 4561058,
            installNote: null,
            source: "website",
          };
        }
        throw new Error(`Unexpected Tauri command: ${cmd}`);
      },
    };
  });

  await page.goto("/");

  // 1. 纯净液态玻璃登录页 + 底栏版本检测
  await expect(page.getByRole("heading", { name: "登录账号" })).toBeVisible();
  await expect(page.locator(".shell-footer")).toContainText("v0.4.2");
  await expect(page.locator(".shell-footer").getByRole("button", { name: "检查更新" })).toBeVisible();

  const emailInput = page.getByPlaceholder("邮箱");
  const passwordInput = page.getByPlaceholder("密码");
  const loginBtn = page.getByRole("button", { name: "登录", exact: true });
  await page.getByRole("button", { name: /官网/ }).click();

  // 2. 未开通模型钱包自然切换为充值续接态（无 API 字样，主按钮直达钱包充值页）
  await emailInput.fill("nokey@example.com");
  await passwordInput.fill("Pass123456");
  await loginBtn.click();
  await expect(page.getByText(/尚未开通模型钱包/)).toBeVisible();
  await expect(page.getByText(/API/i)).toHaveCount(0);
  await page.getByRole("button", { name: "前往官网充值 ↗" }).click();
  await expect(page.getByText(/切回此窗口/)).toBeVisible();

  // 3. 2FA 登录进入主舞台
  await emailInput.fill("2fa@example.com");
  await passwordInput.fill("Pass123456");
  await loginBtn.click();
  const totpInput = page.getByPlaceholder("6 位两步验证码");
  await expect(totpInput).toBeVisible();
  await totpInput.fill("123456");
  await loginBtn.click();

  // 4. 首次进入主舞台：无重复中心品牌 Logo、无步骤条、5 枚官方大图标居中、默认详情收起、单一「一键安装」主按钮
  await expect(page.locator(".logo-dock .logo-orb")).toHaveCount(5);
  await expect(page.locator(".drawer-shell")).not.toHaveClass(/open/);
  const installBtn = page.getByRole("button", { name: "一键安装" });
  await expect(installBtn).toBeVisible();

  // 5. 模拟安装中：展示液态进度条 + x/y 活泼播报行
  await page.evaluate(() => {
    const fn = Reflect.get(window, "__SET_RUNNING__");
    if (typeof fn === "function") fn();
  });
  await page.waitForTimeout(2100);
  await expect(page.getByRole("progressbar")).toBeVisible();
  await expect(page.locator(".status-line-btn")).toContainText("2 / 4");
  await expect(page.locator(".status-line-btn")).toContainText(/Claude Code/);

  // 回到失败态并重试一键安装 -> 完成后主按钮切为「打开 Orca」
  await page.evaluate(() => {
    const fn = Reflect.get(window, "__SET_FAILURE__");
    if (typeof fn === "function") fn();
  });
  await page.waitForTimeout(600);
  await expect(page.getByRole("button", { name: /AI 修复/ }).first()).toBeVisible();
  await page.getByRole("button", { name: "重试安装" }).click();

  const openOrcaBtn = page.getByRole("button", { name: "打开 Orca" });
  await expect(openOrcaBtn).toBeVisible();
  await expect(page.locator(".status-line-btn")).toContainText("4 / 4");
  await openOrcaBtn.click();

  // 6. 底栏 AI 修复图标进入无框原位变形交互（截图 >2MB 与 >3 张上限拦截 -> 报错浮舱 -> 实时审计 -> 插话纠偏 -> 问询浮岛 -> 完成）
  await page.getByRole("button", { name: "AI 修复" }).click();
  await expect(page.locator(".paste-composer")).toBeVisible();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await expect(page.getByPlaceholder("粘贴报错信息，可粘贴截图")).toBeVisible();

  const fileInput = page.locator('.paste-composer input[type="file"]');
  await fileInput.setInputFiles([
    {
      name: "oversize-shot.png",
      mimeType: "image/png",
      buffer: Buffer.alloc(2 * 1024 * 1024 + 64, 0x41),
    },
  ]);
  await expect(page.locator(".repair-inline-err")).toContainText("超过 2 MB 上限");

  const tinyPng = Buffer.from(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
    "base64"
  );
  await fileInput.setInputFiles([
    { name: "s1.png", mimeType: "image/png", buffer: tinyPng },
    { name: "s2.png", mimeType: "image/png", buffer: tinyPng },
    { name: "s3.png", mimeType: "image/png", buffer: tinyPng },
    { name: "s4.png", mimeType: "image/png", buffer: tinyPng },
  ]);
  await expect(page.locator(".repair-inline-err")).toContainText("最多支持 3 张截图");
  await expect(page.getByRole("button", { name: "添加截图" })).toBeDisabled();

  await page.locator(".soft-chip", { hasText: "模型列表不对" }).click();
  await page.getByRole("button", { name: /开始修复/ }).click();

  // 诊疗态：点击心电字幕展开本机改动审计抽屉，支持收起为灵动胶囊再展开
  await expect(page.locator(".pulse-ticker-btn")).toBeVisible();
  await page.locator(".pulse-ticker-btn").click();
  await expect(page.locator(".audit-sheet")).toContainText("~/.claude/settings.json");

  await page.getByRole("button", { name: "收起" }).click();
  await expect(page.locator(".mini-island-btn")).toBeVisible();
  await page.locator(".mini-island-btn").click();
  await expect(page.locator(".pulse-ticker-btn")).toBeVisible();

  // 运行中随时插话 + 立即调整 -> 进入问询浮岛 -> 点推荐选项完成修复
  await page.getByPlaceholder("补充信息，可粘贴截图").fill("公司代理端口 7897");
  await page.getByRole("button", { name: /发送/ }).click();
  await expect(page.locator(".note-ack-pill")).toBeVisible();
  await page.getByRole("button", { name: /立即调整/ }).click();

  await expect(page.locator(".ask-island")).toBeVisible();
  await expect(page.locator(".ask-island")).toContainText("检测到旧版 claude 遮蔽了新版");
  await page.locator(".ask-opt-btn.is-rec").click();

  await expect(page.locator(".done-summary")).toContainText("Claude Code 已修复");
  await page.getByRole("button", { name: "完成", exact: true }).click();
  await expect(page.locator(".paste-composer")).toHaveCount(0);

  // 7. 点击状态行丝滑展开高阶详情抽屉：可见探针、安装目录与恢复原配置
  await page.locator(".status-line-btn").click();
  await expect(page.locator(".drawer-shell")).toHaveClass(/open/);
  await expect(page.locator(".glass-sheet")).toContainText("gpt-6.3-astra");
  await expect(page.locator(".glass-sheet")).toContainText("claude-opus-5-5");
  await expect(page.locator(".glass-sheet")).toContainText("C:\\Users\\demo\\.local\\bin");

  await page.getByRole("button", { name: "恢复原配置" }).click();
  await page.getByRole("button", { name: "确认恢复" }).click();

  // 8. 底栏原位大日志抽屉（非遮罩弹窗，与详情抽屉互斥）与反馈弹窗
  await page.getByRole("button", { name: "日志", exact: true }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await expect(page.locator(".log-drawer-shell")).toHaveClass(/open/);
  await expect(page.locator(".drawer-shell")).not.toHaveClass(/open/);
  await expect(page.locator(".log-stream-box")).toContainText("已恢复客户端原始配置备份");
  await page.getByRole("button", { name: "关闭日志" }).click();
  await expect(page.locator(".log-drawer-shell")).not.toHaveClass(/open/);

  await page.evaluate(() => {
    const fn = Reflect.get(window, "__SET_FAILURE__");
    if (typeof fn === "function") fn();
  });
  await page.waitForTimeout(2100);
  await page.getByRole("button", { name: "反馈", exact: true }).click();
  const fbDialog = page.getByRole("dialog");
  await expect(fbDialog.locator("select.glass-select")).toHaveValue("codex");
  await fbDialog.locator("textarea.glass-textarea").fill("连接检查超时");
  await fbDialog.getByRole("button", { name: "提交反馈" }).click();
  await expect(fbDialog).toContainText("550e8400-e29b-41d4-a716-446655440000");

  const audit = await page.evaluate(() => {
    const rawCalls = Reflect.get(window, "__MOCK_CALLS__");
    const calls = Array.isArray(rawCalls) ? rawCalls : [];
    const websitePaths: unknown[] = [];
    let categories: unknown[] = [];
    for (const item of calls) {
      if (!item || typeof item !== "object" || !("cmd" in item) || !("args" in item)) continue;
      const args = item.args;
      if (!args || typeof args !== "object") continue;
      if (item.cmd === "setup_open_website" && "path" in args) {
        websitePaths.push(args.path);
      }
      if (item.cmd === "setup_submit_feedback" && "request" in args) {
        const req = args.request;
        if (req && typeof req === "object" && "categories" in req && Array.isArray(req.categories)) {
          categories = req.categories;
        }
      }
    }
    return { websitePaths, categories };
  });
  expect(audit.websitePaths).toEqual(["home", "/console/wallet?from=installer"]);
  expect(audit.categories).toEqual(["客户端连接"]);
});

test("版本更新检测：顶部液态横幅推荐升级、支持一键下载、关闭后失败态仍提醒新版修复", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const updatePayload = {
      currentVersion: "0.4.1",
      latestVersion: "0.4.2",
      hasUpdate: true,
      publishedAt: "2026-12-14T08:00:00Z",
      fileSize: 4561058,
      installNote: "如出现 Windows 已保护你的电脑，点更多信息仍要运行。",
      source: "website",
    };
    const mockState = {
      appVersion: "0.4.1",
      updateInfo: null as typeof updatePayload | null,
      updateState: {
        phase: "idle",
        targetVersion: null as string | null,
        downloadedBytes: 0,
        totalBytes: null as number | null,
        percent: null as number | null,
        speedBytesPerSec: null as number | null,
        sourceLabel: null as string | null,
        canApplyInPlace: true,
        inPlaceBlockReason: null as string | null,
        error: null as string | null,
      },
      postUpgradeNotice: null as {
        fromVersion: string;
        toVersion: string;
        title: string;
        summary: string;
        items: string[];
        reconcileStatus: "pendingConfirm" | "running" | "completed" | "deferred" | "needsAttention";
        deferredReason: string | null;
        pendingComponents: string[];
      } | null,
      connected: true,
      accountEmail: "demo@example.com",
      maskedKey: "sk-t••••3456",
      planReady: true,
      authorizedAgentCount: 1,
      target: "windows-x64",
      bundleMode: "thin",
      installOrca: true,
      hasInstalled: false,
      installDir: "C:\\Users\\demo\\.local\\bin",
      stubBundle: false,
      running: false,
      hasFailure: false,
      logFilePath: null,
      startedAt: 0,
      elapsedMs: 0,
      rows: [
        {
          id: "codex",
          title: "Codex CLI",
          kind: "cli",
          status: "pending",
          installed: false,
          version: "0.177.3",
          selectedModel: "gpt-6.3-astra",
          installPath: null,
          detail: "",
        },
      ],
      events: [],
    };
    const calls: Array<{ cmd: string; args: Record<string, unknown> }> = [];
    Reflect.set(window, "__MOCK_CALLS__", calls);
    Reflect.set(window, "__TAURI_INTERNALS__", {
      transformCallback: () => 1,
      invoke: async (cmd: string, args: Record<string, unknown> = {}) => {
        calls.push({ cmd, args });
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_check_update") {
          mockState.updateInfo = updatePayload;
          return structuredClone(updatePayload);
        }
        if (cmd === "setup_start_update_download") {
          if (mockState.updateState.phase === "failed") {
            mockState.updateState = {
              phase: "readyToRestart",
              targetVersion: "0.4.2",
              downloadedBytes: 4561058,
              totalBytes: 4561058,
              percent: 100,
              speedBytesPerSec: null,
              sourceLabel: "国内加速通道",
              canApplyInPlace: true,
              inPlaceBlockReason: null,
              error: null,
            };
          } else {
            mockState.updateState = {
              phase: "downloading",
              targetVersion: "0.4.2",
              downloadedBytes: 2280529,
              totalBytes: 4561058,
              percent: 50,
              speedBytesPerSec: 1500000,
              sourceLabel: "国内加速通道",
              canApplyInPlace: true,
              inPlaceBlockReason: null,
              error: null,
            };
          }
          return structuredClone(mockState);
        }
        if (cmd === "setup_cancel_update_download") {
          mockState.updateState = {
            phase: "idle",
            targetVersion: null,
            downloadedBytes: 0,
            totalBytes: null,
            percent: null,
            speedBytesPerSec: null,
            sourceLabel: null,
            canApplyInPlace: true,
            inPlaceBlockReason: null,
            error: null,
          };
          return structuredClone(mockState);
        }
        if (cmd === "setup_apply_update_and_restart") {
          mockState.updateState.phase = "applying";
          return { exiting: true, message: null };
        }
        if (cmd === "setup_open_update_download") return null;
        if (cmd === "setup_start_install") {
          mockState.hasFailure = true;
          mockState.rows[0].status = "failed";
          mockState.rows[0].detail = "缺少伴随文件";
          mockState.updateState.phase = "failed";
          mockState.updateState.targetVersion = "0.4.2";
          mockState.updateState.error = "网络波动导致下载中断";
          return structuredClone(mockState);
        }
        throw new Error(`Unexpected Tauri command: ${cmd}`);
      },
    });
  });

  await page.goto("/");

  const banner = page.locator(".update-banner");
  await expect(banner).toBeVisible();
  await expect(banner).toContainText("安装器有新版本 v0.4.2");
  await expect(banner).toContainText("建议安装新版，升级过程不影响已有配置");

  // 1. 点击立即升级：进入后台静默下载，主按钮禁用并明确展示「正在更新中…」
  await banner.getByRole("button", { name: "立即升级" }).click();
  await expect(banner).toContainText("正在后台下载 v0.4.2");
  await expect(banner).toContainText("50%");
  await expect(banner).toContainText("不影响当前操作");
  await expect(page.getByRole("button", { name: "正在更新中…" })).toBeDisabled();

  // 2. 取消后可点「稍后」隐藏横幅，主按钮恢复可点击「一键安装」
  await banner.getByRole("button", { name: "取消" }).click();
  await banner.getByRole("button", { name: "稍后" }).click();
  await expect(banner).toHaveCount(0);

  // 3. 安装失败后展示推荐在线升级提示与浏览器兜底
  await page.getByRole("button", { name: "一键安装" }).click();
  await expect(banner).toBeVisible();
  await expect(banner).toContainText("网络波动导致下载中断");
  await banner.getByRole("button", { name: "浏览器下载 ↗" }).click();

  // 4. 重试升级后进入 readyToRestart，点「立即重启升级」触发原地重启交接
  await banner.getByRole("button", { name: "重试升级" }).click();
  await expect(banner).toContainText("v0.4.2 已准备就绪");
  await banner.getByRole("button", { name: "立即重启升级" }).click();

  const footer = page.locator(".shell-footer");
  await expect(footer).toContainText("v0.4.1");

  const invoked = await page.evaluate(() => {
    const raw = Reflect.get(window, "__MOCK_CALLS__");
    if (!Array.isArray(raw)) return [];
    return raw
      .map((c) => (c && typeof c === "object" && "cmd" in c ? String(c.cmd) : ""))
      .filter(Boolean);
  });
  expect(invoked).toContain("setup_start_update_download");
  expect(invoked).toContain("setup_cancel_update_download");
  expect(invoked).toContain("setup_open_update_download");
  expect(invoked).toContain("setup_apply_update_and_restart");
});

test("安装进行中禁止立即重启升级 + 升级重启后展示挂起环境同步并支持一键应用与关闭", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const mockState = {
      appVersion: "0.5.7",
      updateInfo: {
        currentVersion: "0.5.7",
        latestVersion: "0.5.8",
        hasUpdate: true,
        publishedAt: "2026-12-16T08:00:00Z",
        fileSize: 4561058,
        installNote: null,
        source: "website",
      },
      updateState: {
        phase: "readyToRestart",
        targetVersion: "0.5.8",
        downloadedBytes: 4561058,
        totalBytes: 4561058,
        percent: 100,
        speedBytesPerSec: null,
        sourceLabel: "国内加速通道",
        canApplyInPlace: true,
        inPlaceBlockReason: null,
        error: null,
      },
      postUpgradeNotice: {
        fromVersion: "0.5.6",
        toVersion: "0.5.7",
        title: "部分更新待完成",
        summary: "有 1 项环境同步待应用",
        items: ["检测到 CC Switch 本地代理正在运行，请先退出 CC Switch 后一键同步新版配置"],
        reconcileStatus: "deferred",
        deferredReason: "检测到 CC Switch 本地代理正在运行，请先退出 CC Switch 后一键同步新版配置",
        pendingComponents: ["CC Switch 配置"],
      } as null | {
        fromVersion: string;
        toVersion: string;
        title: string;
        summary: string;
        items: string[];
        reconcileStatus: string;
        deferredReason: string | null;
        pendingComponents: string[];
      },
      connected: true,
      accountEmail: "demo@example.com",
      maskedKey: "sk-t••••3456",
      planReady: true,
      authorizedAgentCount: 1,
      target: "windows-x64",
      bundleMode: "thin",
      installOrca: true,
      hasInstalled: true,
      installDir: "C:\\Users\\demo\\.local\\bin",
      stubBundle: false,
      running: true,
      hasFailure: false,
      logFilePath: null,
      startedAt: Date.now() - 2000,
      elapsedMs: 2000,
      rows: [
        {
          id: "codex",
          title: "Codex CLI",
          kind: "cli",
          status: "installing",
          installed: false,
          version: "0.177.3",
          selectedModel: "gpt-6.3-astra",
          installPath: null,
          detail: "正在安装...",
        },
      ],
      events: [],
    };
    const calls: string[] = [];
    Reflect.set(window, "__MOCK_CMDS__", calls);
    Reflect.set(window, "__TAURI_INTERNALS__", {
      transformCallback: () => 1,
      invoke: async (cmd: string) => {
        calls.push(cmd);
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_check_update") return structuredClone(mockState.updateInfo);
        if (cmd === "setup_apply_deferred_reconcile") {
          mockState.postUpgradeNotice = {
            fromVersion: "0.5.6",
            toVersion: "0.5.7",
            title: "已完成本机同步",
            summary: "已完成本机同步",
            items: ["已同步最新模型与客户端配置"],
            reconcileStatus: "completed",
            deferredReason: null,
            pendingComponents: [],
          };
          return structuredClone(mockState);
        }
        if (cmd === "setup_dismiss_post_upgrade_notice") {
          mockState.postUpgradeNotice = null;
          return structuredClone(mockState);
        }
        throw new Error(`Unexpected Tauri command: ${cmd}`);
      },
    });
  });

  await page.goto("/");

  // 安装进行中，「立即重启升级」必须被禁用防止中途强杀
  const updateBanner = page.locator(".update-banner").first();
  await expect(updateBanner).toContainText("当前安装/修复正在进行，完成后即可一键重启升级");
  await expect(updateBanner.getByRole("button", { name: "立即重启升级" })).toBeDisabled();

  // 挂起的升级后收敛条可见且同样在 running 期间防误触，确认提示文案完整
  const postBanner = page.locator(".post-upgrade-banner");
  await expect(postBanner).toBeVisible();
  await expect(postBanner).toContainText("检测到 CC Switch 本地代理正在运行");
  await expect(postBanner.getByRole("button", { name: "一键应用" })).toBeDisabled();
  await postBanner.getByRole("button", { name: "关闭升级提示" }).click();
  await expect(postBanner).toHaveCount(0);
});

test("再次打开即识别已就绪 + 自适应 CC Switch 切换器（2 供应商两段开关 & 3+ 供应商下拉，且统一官方标准 CLI 后不提供破坏性卸载按钮）", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const mockState = {
      appVersion: "0.4.2",
      updateInfo: {
        currentVersion: "0.4.2",
        latestVersion: "0.4.2",
        hasUpdate: false,
        publishedAt: "2026-12-14T08:00:00Z",
        fileSize: 4561058,
        installNote: null,
        source: "website",
      },
      connected: true,
      accountEmail: "demo@token-matrix.ai",
      maskedKey: "sk-t••••3456",
      planReady: true,
      authorizedAgentCount: 3,
      target: "windows-x64",
      bundleMode: "thin",
      installOrca: true,
      hasInstalled: true,
      installDir: "C:\\Users\\demo\\.local\\bin",
      stubBundle: false,
      running: false,
      hasFailure: false,
      logFilePath: null,
      startedAt: 0,
      elapsedMs: 0,
      rows: [
        {
          id: "codex",
          title: "Codex CLI",
          kind: "cli",
          status: "pending",
          installed: true,
          hasOriginalConfig: true,
          configMode: "tokenMatrix" as "tokenMatrix" | "original" | "external",
          activeProviderId: "token-matrix",
          activeProviderName: "Token Matrix",
          providers: [
            { id: "token-matrix", name: "Token Matrix", isCurrent: true, isTokenMatrix: true, isOriginal: false },
            { id: "pre-install-backup", name: "安装前原配置", isCurrent: false, isTokenMatrix: false, isOriginal: true },
          ],
          version: "0.177.3",
          selectedModel: "gpt-6.3-astra",
          installPath: "C:\\Users\\demo\\AppData\\Local\\Programs\\OpenAI\\Codex\\bin\\codex.exe",
          detail: "已安装",
        },
        {
          id: "claude",
          title: "Claude Code",
          kind: "cli",
          status: "pending",
          installed: true,
          hasOriginalConfig: true,
          configMode: "external" as "tokenMatrix" | "original" | "external",
          activeProviderId: "relay-ccmaxx",
          activeProviderName: "ccmaxx",
          providers: [
            { id: "token-matrix", name: "Token Matrix", isCurrent: false, isTokenMatrix: true, isOriginal: false },
            { id: "pre-install-backup", name: "安装前原配置", isCurrent: false, isTokenMatrix: false, isOriginal: true },
            { id: "relay-ccmaxx", name: "ccmaxx", isCurrent: true, isTokenMatrix: false, isOriginal: false },
          ],
          version: "2.1.334",
          selectedModel: "claude-sonnet-5-5",
          installPath: "C:\\Users\\demo\\.local\\bin\\claude.exe",
          detail: "已安装",
        },
        {
          id: "agy",
          title: "Antigravity CLI",
          kind: "cli",
          status: "pending",
          installed: true,
          hasOriginalConfig: false,
          configMode: "tokenMatrix" as "tokenMatrix" | "original" | "external",
          activeProviderId: "token-matrix",
          activeProviderName: "Token Matrix",
          providers: [
            { id: "token-matrix", name: "Token Matrix", isCurrent: true, isTokenMatrix: true, isOriginal: false },
          ],
          version: "1.5.30",
          selectedModel: "gemini-4-carbon",
          installPath: "C:\\Users\\demo\\.local\\bin\\agy.exe",
          detail: "已安装",
        },
        {
          id: "ccswitch",
          title: "CC Switch",
          kind: "desktop",
          status: "pending",
          installed: true,
          version: "4.0.54",
          selectedModel: null,
          installPath: "C:\\Program Files\\CC Switch",
          detail: "本机已安装 v4.0.54",
        },
        {
          id: "orca",
          title: "Orca",
          kind: "desktop",
          status: "pending",
          installed: true,
          version: "1.4.299",
          selectedModel: null,
          installPath: "C:\\Users\\demo\\AppData\\Local\\Orca",
          detail: "本机已安装 v1.4.299",
        },
      ],
      events: [],
    };
    const calls: Array<{ cmd: string; args: Record<string, unknown> }> = [];
    Reflect.set(window, "__MOCK_CALLS__", calls);
    Reflect.set(window, "__TAURI_INTERNALS__", {
      transformCallback: () => 1,
      invoke: async (cmd: string, args: Record<string, unknown> = {}) => {
        calls.push({ cmd, args });
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_check_update") return structuredClone(mockState.updateInfo);
        if (cmd === "setup_open_app") return null;
        if (cmd === "setup_switch_cli_config") {
          const comp = String(args.component ?? "");
          const pid = String(args.providerId ?? "");
          const row = mockState.rows.find((r) => r.id === comp);
          if (row && "providers" in row && Array.isArray(row.providers)) {
            for (const p of row.providers) {
              p.isCurrent = p.id === pid;
            }
            const chosen = row.providers.find((p) => p.id === pid);
            if (chosen) {
              row.activeProviderId = chosen.id;
              row.activeProviderName = chosen.name;
              row.configMode = chosen.isTokenMatrix
                ? "tokenMatrix"
                : chosen.isOriginal
                  ? "original"
                  : "external";
            }
          }
          return structuredClone(mockState);
        }
        throw new Error(`Unexpected Tauri command: ${cmd}`);
      },
    });
  });

  await page.goto("/");

  // 1. 再次打开：直接识别 5/5 全部已就绪，主按钮为「打开 Orca」，5 枚官方大图标均亮起（不再显示待安装）
  await expect(page.getByRole("button", { name: "打开 Orca" })).toBeVisible();
  await expect(page.locator(".status-line-btn")).toContainText("5 / 5");
  await expect(page.locator(".status-line-btn")).toContainText("全部已就绪");
  await expect(page.locator(".logo-dock .logo-orb.state-ready")).toHaveCount(5);
  await expect(page.locator(".drawer-shell")).not.toHaveClass(/open/);

  // 2. 点击状态行展开详情抽屉
  await page.locator(".status-line-btn").click();
  await expect(page.locator(".drawer-shell")).toHaveClass(/open/);
  const sheet = page.locator(".glass-sheet");

  await expect(sheet.locator(".sheet-session-note")).toContainText("续聊前请切回原服务商");
  // 2A. Codex（2 供应商）：展示两段开关 [TM | 原配置]，支持一键切换
  const codexRow = sheet.locator(".sheet-row", { hasText: "Codex CLI" });
  await expect(codexRow.getByRole("button", { name: "TM" })).toHaveClass(/active/);
  await codexRow.getByRole("button", { name: "原配置" }).click();
  await expect(codexRow.getByRole("button", { name: "原配置" })).toHaveClass(/active/);
  await expect(page.locator(".toast-float")).toContainText("安装前原配置");

  // 2B. Claude（3 供应商，当前在 CC Switch 切到了 ccmaxx）：展示下拉选择器并可一键切回 Token Matrix
  const claudeSelect = sheet.getByRole("combobox", { name: "Claude Code 配置切换" });
  await expect(claudeSelect).toHaveValue("relay-ccmaxx");
  await claudeSelect.selectOption("token-matrix");
  await expect(claudeSelect).toHaveValue("token-matrix");
  await expect(page.locator(".toast-float")).toContainText("Token Matrix");

  // 2C. Antigravity（1 供应商）：无切换器，仅显示「已安装」
  const agyRow = sheet.locator(".sheet-row", { hasText: "Antigravity CLI" });
  await expect(agyRow).toContainText("已安装");
  await expect(agyRow.locator(".glass-seg")).toHaveCount(0);

  // 2D. 统一官方标准 CLI 后，所有工具均不提供危险的二进制卸载按钮，桌面端提供快捷打开图标
  await expect(sheet.getByRole("button", { name: /^卸载 / })).toHaveCount(0);
  await expect(sheet.getByRole("button", { name: "打开 CC Switch" })).toBeVisible();
});

test("真机体验打磨：顶栏用户名(邮箱)无冗余图标、旧版明确标示需升级、原位大日志抽屉与带中文标签底栏工具", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const mockState = {
      appVersion: "0.5.1",
      updateInfo: {
        currentVersion: "0.5.1",
        latestVersion: "0.5.1",
        hasUpdate: false,
        publishedAt: null,
        fileSize: null,
        installNote: null,
        source: "website",
      },
      connected: true,
      accountEmail: "jasonmao16@gmail.com",
      accountNickname: "Jason",
      maskedKey: "sk-t••••9999",
      planReady: true,
      authorizedAgentCount: 3,
      target: "macos-arm64",
      bundleMode: "thin",
      installOrca: true,
      hasInstalled: true,
      installDir: "/Users/jason/.local/bin",
      stubBundle: false,
      running: false,
      hasFailure: false,
      logFilePath: null,
      startedAt: 0,
      elapsedMs: 0,
      rows: [
        {
          id: "codex",
          title: "Codex CLI",
          kind: "cli",
          status: "pending",
          installed: true,
          installedVersion: "0.159.3",
          needsUpgrade: false,
          upgradeReason: null,
          hasOriginalConfig: false,
          configMode: "tokenMatrix",
          activeProviderId: "token-matrix",
          activeProviderName: "Token Matrix",
          providers: [],
          version: "0.159.3",
          selectedModel: "gpt-6.3-astra",
          installPath: "~/.local/bin",
          detail: "已安装",
        },
        {
          id: "claude",
          title: "Claude Code",
          kind: "cli",
          status: "pending",
          installed: true,
          installedVersion: "2.1.310",
          needsUpgrade: false,
          upgradeReason: null,
          hasOriginalConfig: false,
          configMode: "tokenMatrix",
          activeProviderId: "token-matrix",
          activeProviderName: "Token Matrix",
          providers: [],
          version: "2.1.310",
          selectedModel: "claude-sonnet-5-5",
          installPath: "~/.local/bin",
          detail: "已安装",
        },
        {
          id: "agy",
          title: "Antigravity CLI",
          kind: "cli",
          status: "pending",
          installed: true,
          installedVersion: "1.5.30",
          needsUpgrade: false,
          upgradeReason: null,
          hasOriginalConfig: false,
          configMode: "tokenMatrix",
          activeProviderId: "token-matrix",
          activeProviderName: "Token Matrix",
          providers: [],
          version: "1.5.30",
          selectedModel: "gemini-4-carbon",
          installPath: "~/.local/bin",
          detail: "已安装",
        },
        {
          id: "ccswitch",
          title: "CC Switch",
          kind: "desktop",
          status: "pending",
          installed: false,
          installedVersion: "3.20.0",
          needsUpgrade: true,
          upgradeReason: "已装版本 v3.20.0 低于最低要求 v4.0.50",
          version: "4.0.51",
          selectedModel: null,
          installPath: "/Applications/CC Switch.app",
          detail: "当前 v3.20.0，需升级至 v4.0.51",
        },
        {
          id: "orca",
          title: "Orca",
          kind: "desktop",
          status: "pending",
          installed: true,
          installedVersion: "1.4.308",
          needsUpgrade: false,
          upgradeReason: null,
          version: "1.4.308",
          selectedModel: null,
          installPath: "/Applications/Orca.app",
          detail: "本机已安装 v1.4.308",
        },
      ],
      events: [
        "[1797318478] Token Matrix Setup v0.5.1 启动 (macos-aarch64)",
        "[1797318479] [模型规划] 鉴权通过",
      ],
    };
    Reflect.set(window, "__TAURI_INTERNALS__", {
      transformCallback: () => 1,
      invoke: async (cmd: string) => {
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_check_update") return structuredClone(mockState.updateInfo);
        throw new Error(`Unexpected Tauri command: ${cmd}`);
      },
    });
  });

  await page.goto("/");

  // 1. 顶栏账号展示「用户名（邮箱）」且已移除冗余外链按钮
  await expect(page.locator(".acct-pill")).toContainText("Jason（jasonmao16@gmail.com）");
  await expect(page.locator(".acct-hover-tip")).toContainText("Jason（jasonmao16@gmail.com）");
  await expect(page.locator(".top-ico-btn")).toHaveCount(0);

  // 2. 旧版 CC Switch 明确显示为「一键升级 / CC Switch 需升级」，绝不误标「待安装 / 还差」
  await expect(page.getByRole("button", { name: "一键升级" })).toBeVisible();
  await expect(page.locator(".status-line-btn")).toContainText("4 / 5");
  await expect(page.locator(".status-line-btn")).toContainText("CC Switch 需升级");
  await expect(page.locator(".logo-dock .logo-orb.state-upgrade")).toHaveCount(1);

  // 展开详情：显示真实版本 v0.159.3 / v2.1.310 与 CC Switch 的 v3.20.0 → v4.0.51 + 需升级
  await page.locator(".status-line-btn").click();
  await expect(page.locator(".drawer-shell")).toHaveClass(/open/);
  const ccRow = page.locator(".sheet-row", { hasText: "CC Switch" });
  await expect(ccRow).toContainText("v3.20.0 → v4.0.51");
  await expect(ccRow).toContainText("需升级");
  await expect(page.locator(".sheet-row", { hasText: "Codex CLI" })).toContainText("v0.159.3");

  // 3. 底栏 3 个工具按钮全部带中文说明（AI 修复 / 日志 / 反馈）
  await expect(page.locator(".footer-tools .foot-tool-btn.is-repair")).toContainText("AI 修复");
  await expect(page.locator(".footer-tools")).toContainText("日志");
  await expect(page.locator(".footer-tools")).toContainText("反馈");

  // 4. 点击「日志」收起详情抽屉并在主舞台下方原位展开大日志区，时间戳转为 HH:MM:SS
  await page.getByRole("button", { name: "日志", exact: true }).click();
  await expect(page.locator(".workspace-stage")).toHaveClass(/is-drawer-open/);
  await expect(page.locator(".drawer-shell")).not.toHaveClass(/open/);
  await expect(page.locator(".log-drawer-shell")).toHaveClass(/open/);
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await expect(page.locator(".log-ts").first()).toHaveText(/^\d{2}:\d{2}:\d{2}$/);
  await expect(page.locator(".log-stream-box")).toContainText("Token Matrix Setup v0.5.1 启动");
});

test("按场景展示升级/复用/修复文案：旧版 CC Switch 温和退出显示升级中，兜底修复透出具体阻塞原因", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const mockState = {
      appVersion: "0.5.6",
      updateInfo: {
        currentVersion: "0.5.6",
        latestVersion: "0.5.6",
        hasUpdate: false,
        publishedAt: null,
        fileSize: null,
        installNote: null,
        source: "website",
      },
      connected: true,
      accountEmail: "demo@example.com",
      accountNickname: "Demo",
      maskedKey: "sk-t••••9999",
      planReady: true,
      authorizedAgentCount: 3,
      target: "macos-arm64",
      bundleMode: "thin",
      installOrca: true,
      hasInstalled: true,
      installDir: "~/.local/bin",
      stubBundle: false,
      running: true,
      hasFailure: false,
      logFilePath: null,
      startedAt: Date.now() - 5000,
      elapsedMs: 5000,
      rows: [
        {
          id: "codex",
          title: "Codex CLI",
          kind: "cli",
          status: "installing",
          installed: true,
          installedVersion: "0.159.3",
          needsUpgrade: false,
          upgradeReason: null,
          version: "0.159.3",
          selectedModel: "gpt-6.3-astra",
          installPath: "~/.local/bin",
          detail: "本机已安装 v0.159.3（直接复用）",
        },
        {
          id: "claude",
          title: "Claude Code",
          kind: "cli",
          status: "pending",
          installed: true,
          installedVersion: "2.1.310",
          needsUpgrade: false,
          upgradeReason: null,
          version: "2.1.310",
          selectedModel: "claude-sonnet-5-5",
          installPath: "~/.local/bin",
          detail: "已安装",
        },
        {
          id: "agy",
          title: "Antigravity CLI",
          kind: "cli",
          status: "pending",
          installed: true,
          installedVersion: "1.5.30",
          needsUpgrade: false,
          upgradeReason: null,
          version: "1.5.30",
          selectedModel: "gemini-4-carbon",
          installPath: "~/.local/bin",
          detail: "已安装",
        },
        {
          id: "ccswitch",
          title: "CC Switch",
          kind: "desktop",
          status: "installing",
          installed: false,
          installedVersion: "3.20.0",
          needsUpgrade: true,
          upgradeReason: "已装版本 v3.20.0 低于最低要求 v4.0.45",
          version: "4.0.51",
          selectedModel: null,
          installPath: "/Applications/CC Switch.app",
          detail: "正在退出旧版以准备升级...",
        },
        {
          id: "orca",
          title: "Orca",
          kind: "desktop",
          status: "pending",
          installed: true,
          installedVersion: "1.4.310",
          needsUpgrade: false,
          upgradeReason: null,
          version: "1.4.310",
          selectedModel: null,
          installPath: "/Applications/Orca.app",
          detail: "本机已安装 v1.4.310",
        },
      ],
      events: [],
    };
    Reflect.set(window, "__SET_CCSWITCH_STAGE__", (stage: "upgrade-heal" | "proxy-heal") => {
      const cc = mockState.rows[3];
      if (stage === "upgrade-heal") {
        cc.status = "healing";
        cc.needsUpgrade = true;
        cc.detail = "旧版进程退出受阻，正在自动处理 (1/3)...";
      } else {
        cc.status = "healing";
        cc.needsUpgrade = false;
        cc.upgradeReason = null;
        cc.detail = "正在自动处理代理冲突 (1/3)...";
      }
    });
    Reflect.set(window, "__TAURI_INTERNALS__", {
      transformCallback: () => 1,
      invoke: async (cmd: string) => {
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_check_update") return structuredClone(mockState.updateInfo);
        throw new Error(`Unexpected Tauri command: ${cmd}`);
      },
    });
  });

  await page.goto("/");

  // 1. 正常旧版 CC Switch 温和退出准备升级：播报优先展示退出旧版升级而非异常修复
  await expect(page.locator(".status-line-btn")).toContainText("正在退出旧版 CC Switch，准备升级…");
  await page.locator(".status-line-btn").click();
  await expect(page.locator(".drawer-shell")).toHaveClass(/open/);

  const codexRow = page.locator(".sheet-row", { hasText: "Codex CLI" });
  await expect(codexRow.locator(".sheet-status")).toHaveText("已复用");

  const ccRow = page.locator(".sheet-row", { hasText: "CC Switch" });
  await expect(ccRow).toContainText("v3.20.0 → v4.0.51");
  await expect(ccRow.locator(".sheet-status")).toHaveText("升级中");
  await expect(ccRow.locator(".sheet-sub")).toHaveText("正在退出旧版以准备升级...");

  // 2. 极端情况下进程退出受阻转入升级兜底修复：明确标示升级处理中并展示具体阻塞细节
  await page.evaluate(() => {
    const fn: unknown = Reflect.get(window, "__SET_CCSWITCH_STAGE__");
    if (typeof fn === "function") fn("upgrade-heal");
  });
  await expect(page.locator(".status-line-btn")).toContainText(
    "正在关闭旧版 CC Switch 进程以完成升级…"
  );
  await expect(ccRow.locator(".sheet-status")).toHaveText("升级处理中");
  await expect(ccRow.locator(".sheet-status")).toHaveAttribute(
    "title",
    "旧版进程退出受阻，正在自动处理 (1/3)..."
  );
  await expect(ccRow.locator(".sheet-sub")).toHaveText("旧版进程退出受阻，正在自动处理 (1/3)...");

  // 3. 非升级态本地代理冲突：明确显示修复中与本地代理冲突播报
  await page.evaluate(() => {
    const fn: unknown = Reflect.get(window, "__SET_CCSWITCH_STAGE__");
    if (typeof fn === "function") fn("proxy-heal");
  });
  await expect(page.locator(".status-line-btn")).toContainText("正在处理 CC Switch 本地代理冲突…");
  await expect(ccRow.locator(".sheet-status")).toHaveText("修复中");
  await expect(ccRow.locator(".sheet-sub")).toHaveText("正在自动处理代理冲突 (1/3)...");
});

test("问题反馈弹窗：文本框粘贴图片、缩略图展示、点击看原图/点空白关闭、第 6 张才提示、排序、删除再贴与有序提交", async ({
  page,
}) => {
  // 真实按 tauri.conf.json 的生产 img-src CSP 约束页面，防止 WebView 拦截 blob: 缩略图/原图漏检
  const tauriConf = JSON.parse(
    readFileSync(new URL("../../src-tauri/tauri.conf.json", import.meta.url), "utf8")
  ) as { app?: { security?: { csp?: string } } };
  const imgSrcDirective = (tauriConf.app?.security?.csp ?? "")
    .split(";")
    .map((part) => part.trim())
    .find((part) => part.startsWith("img-src "));
  expect(imgSrcDirective).toBeTruthy();
  await page.route("**/", async (route) => {
    const req = route.request();
    if (req.resourceType() !== "document") {
      await route.continue();
      return;
    }
    const resp = await route.fetch();
    await route.fulfill({
      response: resp,
      headers: {
        ...resp.headers(),
        "content-security-policy": imgSrcDirective!,
      },
    });
  });

  await page.addInitScript(() => {
    const mockState = {
      appVersion: "0.5.8",
      updateInfo: {
        currentVersion: "0.5.8",
        latestVersion: "0.5.8",
        hasUpdate: false,
        publishedAt: null,
        fileSize: null,
        installNote: null,
        source: "website",
      },
      updateState: {
        phase: "idle",
        targetVersion: null,
        downloadedBytes: 0,
        totalBytes: null,
        percent: null,
        speedBytesPerSec: null,
        sourceLabel: null,
        canApplyInPlace: true,
        inPlaceBlockReason: null,
        error: null,
      },
      postUpgradeNotice: null,
      connected: true,
      accountEmail: "demo@token-matrix.ai",
      maskedKey: "sk-t****3456",
      planReady: true,
      authorizedAgentCount: 3,
      target: "windows-x64",
      bundleMode: "thin",
      installOrca: true,
      hasInstalled: true,
      aiRepair: {
        running: false,
        phase: "idle",
        component: null,
        engine: null,
        round: 0,
        maxRounds: 3,
        startedAt: 0,
        elapsedMs: 0,
        message: "",
        steps: [],
        touchedFiles: [],
        pendingQuestion: null,
        hasPendingNote: false,
        lastResult: null,
      },
      installDir: "C:\\Users\\demo\\AppData\\Local\\TokenMatrix\\bin",
      stubBundle: false,
      running: false,
      hasFailure: false,
      logFilePath: "~\\AppData\\Roaming\\com.tokenmatrix.setup\\logs\\setup.log",
      startedAt: 0,
      elapsedMs: 0,
      rows: [
        {
          id: "codex",
          title: "Codex CLI",
          kind: "cli",
          status: "ready",
          installed: true,
          hasOriginalConfig: true,
          configMode: "tokenMatrix",
          activeProviderId: "token-matrix",
          activeProviderName: "Token Matrix",
          providers: [],
          version: "0.177.4",
          selectedModel: "gpt-5.3-codex",
          installPath: "C:\\Users\\demo\\.local\\bin\\codex.exe",
          detail: "已就绪",
        },
      ],
      events: [],
    };
    const submittedFeedbacks: Array<Record<string, unknown>> = [];
    Reflect.set(window, "__SUBMITTED_FEEDBACKS__", submittedFeedbacks);
    Reflect.set(window, "__TAURI_INTERNALS__", {
      transformCallback: () => 1,
      invoke: async (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_check_update") return structuredClone(mockState.updateInfo);
        if (cmd === "setup_submit_feedback") {
          submittedFeedbacks.push((args?.request as Record<string, unknown>) ?? {});
          return { id: "11223344-5566-4777-8888-99aabbccddee" };
        }
        throw new Error(`Unexpected Tauri command: ${cmd}`);
      },
    });
  });

  await page.goto("/");

  // 1. 打开问题反馈弹窗，页面不得主动暴露“最多 5 张”或“0/5”上限提示文案
  await page.getByRole("button", { name: "反馈" }).click();
  const dialog = page.locator(".feedback-dialog");
  await expect(dialog).toBeVisible();
  await expect(dialog).not.toContainText("最多");
  await expect(dialog).not.toContainText("/ 5");
  await expect(dialog.locator(".feedback-thumb-strip")).toHaveCount(0);

  // 辅助函数：在反馈文本框中派发带真实 PNG 文件的 paste 事件
  const pastePng = async (
    name: string,
    colorRgb: [number, number, number],
    size: [number, number] = [24, 24]
  ) => {
    await page.evaluate(
      async ({ fileName, rgb, dims }) => {
        const canvas = document.createElement("canvas");
        canvas.width = dims[0];
        canvas.height = dims[1];
        const ctx = canvas.getContext("2d")!;
        ctx.fillStyle = `rgb(${rgb[0]}, ${rgb[1]}, ${rgb[2]})`;
        ctx.fillRect(0, 0, dims[0], dims[1]);
        ctx.fillStyle = "#ffffff";
        ctx.fillRect(4, 4, Math.max(8, dims[0] / 3), Math.max(8, dims[1] / 3));
        const blob = await new Promise<Blob>((resolve) =>
          canvas.toBlob((b) => resolve(b!), "image/png")
        );
        const file = new File([blob], fileName, { type: "image/png" });
        const dt = new DataTransfer();
        dt.items.add(file);
        const ev = new ClipboardEvent("paste", {
          bubbles: true,
          cancelable: true,
          clipboardData: dt,
        });
        const textarea = document.querySelector(".feedback-textarea")!;
        textarea.dispatchEvent(ev);
      },
      { fileName: name, rgb: colorRgb, dims: size }
    );
  };

  // 2. 依次粘贴 5 张截图：缩略图显示在输入框下方，且满 5 张时仍无超限报错
  await pastePng("shot-1.png", [220, 40, 40]);
  await pastePng("shot-2.png", [40, 180, 70]);
  await pastePng("shot-3.png", [40, 90, 220]);
  await pastePng("shot-4.png", [230, 170, 20]);
  await pastePng("shot-5.png", [150, 50, 210]);

  const thumbs = dialog.locator(".feedback-thumb-item");
  await expect(thumbs).toHaveCount(5);
  await expect(dialog.locator(".feedback-image-notice")).toHaveCount(0);

  // 断言每张缩略图在生产 img-src CSP 下都真实解码渲染成功（非破图）
  await expect
    .poll(async () =>
      dialog.locator(".feedback-thumb-img").evaluateAll((imgs) =>
        imgs.every((el) => {
          const img = el as HTMLImageElement;
          return img.complete && img.naturalWidth > 0 && img.naturalHeight > 0;
        })
      )
    )
    .toBe(true);

  // 3. 粘贴第 6 张图时才提示超限，且缩略图保持 5 张
  await pastePng("shot-6.png", [10, 10, 10]);
  await expect(thumbs).toHaveCount(5);
  await expect(dialog.locator(".feedback-image-notice")).toContainText("最多只能添加 5 张图片");

  // 4. 点击第 2 张缩略图打开原图灯箱；点图片本身不关闭，点其他空白区域立即关闭原图且保留反馈弹窗
  await thumbs.nth(1).locator(".feedback-thumb-btn").click();
  const lightbox = page.locator(".image-lightbox-backdrop");
  await expect(lightbox).toBeVisible();
  await expect(lightbox.locator(".image-lightbox-meta")).toContainText("2 / 5");
  await expect(lightbox.locator(".image-lightbox-meta")).toContainText("shot-2.png");
  await expect
    .poll(async () =>
      lightbox.locator(".image-lightbox-img").evaluate((el) => {
        const img = el as HTMLImageElement;
        return img.complete && img.naturalWidth > 0 && img.naturalHeight > 0;
      })
    )
    .toBe(true);

  await lightbox.locator(".image-lightbox-img").click();
  await expect(lightbox).toBeVisible();

  // 点击灯箱左上角空白区域关闭原图
  await lightbox.click({ position: { x: 8, y: 8 } });
  await expect(lightbox).toHaveCount(0);
  await expect(dialog).toBeVisible();

  // 5. 移动顺序：先点击第 1 张“向右移动”，再把第 5 张拖拽到第 1 张位置
  await thumbs.nth(0).hover();
  await thumbs.nth(0).getByRole("button", { name: "向右移动第 1 张图片" }).click();
  await expect(thumbs.nth(0).locator("img")).toHaveAttribute("alt", "shot-2.png");
  await expect(thumbs.nth(1).locator("img")).toHaveAttribute("alt", "shot-1.png");

  await thumbs.nth(4).dragTo(thumbs.nth(0));
  await expect(thumbs.nth(0).locator("img")).toHaveAttribute("alt", "shot-5.png");

  // 6. 删除第 2 张小图 -> 清除超限提示 -> 再次粘贴新图成功回到 5 张
  await thumbs.nth(1).getByRole("button", { name: "删除第 2 张图片" }).click();
  await expect(thumbs).toHaveCount(4);
  await expect(dialog.locator(".feedback-image-notice")).toHaveCount(0);

  // 粘贴一张超过 1600px 的高分辨率截图，验证客户端自动缩放并转码压缩（不原样传超大 PNG）
  await pastePng("shot-4k.png", [0, 190, 190], [2200, 1400]);
  await expect(thumbs).toHaveCount(5);
  await expect(thumbs.nth(4).locator("img")).toHaveAttribute("alt", /^shot-4k\.(png|webp|jpg)$/);

  // 7. 提交反馈：验证传给后端的图片数组严格保持用户排好的顺序，提交成功后清空缩略图
  await dialog.locator(".feedback-textarea").fill("附图定位报错");
  await dialog.getByRole("button", { name: "提交反馈" }).click();
  await expect(dialog).toContainText("11223344-5566-4777-8888-99aabbccddee");
  await expect(dialog.locator(".feedback-thumb-strip")).toHaveCount(0);

  const submitted = await page.evaluate(() => {
    const list = Reflect.get(window, "__SUBMITTED_FEEDBACKS__") as Array<{
      description: string;
      images?: Array<{ name: string; mimeType: string; dataBase64: string }>;
    }>;
    return list;
  });
  expect(submitted).toHaveLength(1);
  expect(submitted[0].description).toBe("附图定位报错");
  const submittedNames = submitted[0].images?.map((i) => i.name) ?? [];
  expect(submittedNames.slice(0, 4)).toEqual([
    "shot-5.png",
    "shot-1.png",
    "shot-3.png",
    "shot-4.png",
  ]);
  expect(submittedNames[4]).toMatch(/^shot-4k\.(png|webp|jpg)$/);
  for (const img of submitted[0].images ?? []) {
    expect(["image/png", "image/webp", "image/jpeg"]).toContain(img.mimeType);
    expect(img.dataBase64.length).toBeGreaterThan(20);
  }
});

test("登录页零余额反馈独立重验，清除过期两步码，提交后仍保留安装门槛", async ({ page }) => {
  await page.setViewportSize({ width: 480, height: 560 });
  await page.addInitScript(() => {
    const attempts = { login: 0, feedback: 0, other: 0 };
    Reflect.set(window, "__attempts", attempts);
    Reflect.set(window, "__TAURI_INTERNALS__", {
      transformCallback: () => 1,
      invoke: async (cmd: string, args: Record<string, unknown> = {}) => {
        if (cmd === "setup_snapshot") return {
          connected: false, planReady: false, running: false, rows: [], events: [],
        };
        if (cmd === "setup_check_update") return null;
        if (cmd === "setup_login_email") {
          attempts.login++;
          if (attempts.login === 1) throw { code: "TOTP_REQUIRED", message: "请输入两步验证码" };
          if (attempts.login === 2 || attempts.login === 4) throw {
            code: "INSUFFICIENT_QUOTA", message: "余额不足，充值满 ¥10 后即可安装",
          };
          throw { code: "INVALID_CREDENTIALS", message: "邮箱或密码不对" };
        }
        if (cmd === "setup_submit_login_feedback") {
          attempts.feedback++;
          const auth = args.login as Record<string, unknown>;
          const request = args.request as Record<string, unknown>;
          if (auth.email !== ["fixture", "example.invalid"].join("@") ||
              auth.password !== "pass-for-test" ||
              request.description !== "无法安装" ||
              Object.keys(request).sort().join() !== "categories,description,platform") {
            throw new Error("反馈内容与登录凭据必须分开提交");
          }
          if (auth.totpCode !== "234567") {
            throw { code: "TOTP_INVALID", message: "请重新输入两步验证码" };
          }
          return { id: "00000000-0000-4000-8000-000000000004" };
        }
        attempts.other++;
        return null;
      },
    });
  });
  await page.goto("/");
  const entry = page.getByRole("button", { name: "反馈", exact: true });
  const login = page.getByRole("button", { name: "登录", exact: true });
  const password = page.getByPlaceholder("密码", { exact: true });
  await expect(entry).toHaveCount(0);
  await page.getByPlaceholder("邮箱").fill(["fixture", "example.invalid"].join("@"));
  await password.fill("pass-for-test");
  await login.click();
  await page.getByPlaceholder("6 位两步验证码").fill("123456");
  await login.click();
  await expect(page.locator(".recharge-banner")).toContainText("余额不足");
  await expect(entry).toBeInViewport({ ratio: 1 });
  await entry.click();
  const dialog = page.getByRole("dialog", { name: "问题反馈" });
  const submit = dialog.getByRole("button", { name: "提交反馈" });
  const code = dialog.getByLabel("反馈两步验证码");
  await expect(dialog).toContainText("重新验证当前账号");
  await expect(code).toBeInViewport({ ratio: 1 });
  await expect(code).toHaveValue("");
  await expect(submit).toBeDisabled();
  await dialog.locator("textarea").fill("无法安装");
  await code.fill("000000");
  await submit.click();
  await expect(dialog).toContainText("请重新输入两步验证码");
  await expect(submit).toBeInViewport({ ratio: 1 });
  await expect(code).toHaveValue("");
  await expect(dialog.locator("textarea")).toHaveValue("无法安装");
  await code.fill("234567");
  await submit.click();
  await expect(dialog).toContainText("00000000-0000-4000-8000-000000000004");
  await expect(dialog.locator(".is-ok")).toBeInViewport({ ratio: 1 });
  await expect(code).toHaveValue("");
  await dialog.locator("textarea").fill("上个账号的草稿");
  await dialog.locator("textarea").evaluate(async (field) => {
    const canvas = document.createElement("canvas");
    const image = await new Promise<Blob>((resolve) => canvas.toBlob((b) => resolve(b!)));
    const data = new DataTransfer();
    data.items.add(new File([image], "fixture.png", { type: "image/png" }));
    field.dispatchEvent(new ClipboardEvent("paste", { clipboardData: data, bubbles: true }));
  });
  await expect(dialog.locator(".feedback-thumb-item")).toHaveCount(1);
  await dialog.getByRole("button", { name: "关闭反馈" }).click();
  await expect(page.getByRole("button", { name: "前往官网充值 ↗" })).toBeVisible();
  await expect(page.getByRole("button", { name: "一键安装" })).toHaveCount(0);
  await page.getByPlaceholder("邮箱").fill(["second", "example.invalid"].join("@"));
  await expect(password).toHaveValue("");
  await expect(page.getByPlaceholder("6 位两步验证码")).toHaveCount(0);
  await password.fill("wrong-for-test");
  await expect(entry).toHaveCount(0);
  await login.click();
  await expect(page.getByRole("alert")).toContainText("邮箱或密码不对");
  await expect(entry).toHaveCount(0);
  await password.fill("new-pass-for-test");
  await login.click();
  await entry.click();
  await expect(dialog.locator("textarea")).toHaveValue("");
  await expect(dialog.locator(".feedback-thumb-item")).toHaveCount(0);
  await expect(dialog.locator(".is-ok")).toHaveCount(0);
  expect(await page.evaluate(() => Reflect.get(window, "__attempts"))).toEqual({
    login: 4, feedback: 2, other: 0,
  });
});

test("余额不足自然跳转充值与切回自动续接：登录页充值续接 + 验活余额不足跳钱包切回自动续跑安装", async ({
  page,
}) => {
  await page.addInitScript(() => {
    let rechargedForLogin = false;
    let rechargedForInstall = false;
    let installAttempts = 0;
    let recheckCalls = 0;

    const mockState = {
      appVersion: "0.5.9",
      connected: false,
      accountEmail: null as string | null,
      maskedKey: null as string | null,
      planReady: false,
      needsRecharge: false,
      rechargeNotice: null as string | null,
      authorizedAgentCount: 0,
      target: "macos-arm64",
      bundleMode: "thin" as const,
      installOrca: true,
      hasInstalled: false,
      aiRepair: {
        running: false,
        phase: "idle" as const,
        component: null,
        engine: null,
        round: 0,
        maxRounds: 3,
        startedAt: 0,
        elapsedMs: 0,
        message: "",
        steps: [],
        touchedFiles: [],
        pendingQuestion: null,
        hasPendingNote: false,
        lastResult: null,
      },
      installDir: "~/.local/bin",
      stubBundle: false,
      running: false,
      hasFailure: false,
      logFilePath: "~/Library/Application Support/com.tokenmatrix.setup/logs/setup.log",
      startedAt: 0,
      elapsedMs: 0,
      rows: [
        {
          id: "codex",
          title: "Codex CLI",
          kind: "cli",
          status: "pending",
          installed: false,
          version: "0.177.4",
          selectedModel: null as string | null,
          detail: "",
          modelProbes: [],
        },
        {
          id: "claude",
          title: "Claude Code",
          kind: "cli",
          status: "pending",
          installed: false,
          version: "2.1.334",
          selectedModel: null as string | null,
          detail: "",
          modelProbes: [],
        },
        {
          id: "agy",
          title: "Antigravity CLI",
          kind: "cli",
          status: "pending",
          installed: false,
          version: "1.5.30",
          selectedModel: null as string | null,
          detail: "",
          modelProbes: [],
        },
        {
          id: "ccswitch",
          title: "CC Switch",
          kind: "desktop",
          status: "pending",
          installed: false,
          version: "4.0.54",
          selectedModel: null as string | null,
          detail: "",
        },
        {
          id: "orca",
          title: "Orca",
          kind: "desktop",
          status: "pending",
          installed: false,
          version: "1.4.299",
          selectedModel: null as string | null,
          detail: "",
        },
      ],
      events: ["[12:00:00] Token Matrix Setup 启动"],
    };

    const websitePaths: string[] = [];
    const mockWin = window as unknown as {
      __MARK_LOGIN_RECHARGED__?: () => void;
      __MARK_INSTALL_RECHARGED__?: () => void;
      __GET_AUDIT__?: () => {
        websitePaths: string[];
        installAttempts: number;
        recheckCalls: number;
      };
      __TAURI_INTERNALS__?: unknown;
    };
    mockWin.__MARK_LOGIN_RECHARGED__ = () => {
      rechargedForLogin = true;
    };
    mockWin.__MARK_INSTALL_RECHARGED__ = () => {
      rechargedForInstall = true;
    };
    mockWin.__GET_AUDIT__ = () => ({ websitePaths, installAttempts, recheckCalls });

    mockWin.__TAURI_INTERNALS__ = {
      transformCallback: () => 1,
      invoke: async (cmd: string, args: Record<string, unknown> = {}) => {
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_check_update") return null;
        if (cmd === "setup_open_website") {
          websitePaths.push(String(args.path ?? ""));
          return null;
        }
        if (cmd === "setup_login_email") {
          if (!rechargedForLogin) {
            throw {
              code: "NO_API_KEY",
              message: "该账号尚未开通模型钱包，请先前往官网充值",
              actionPath: "/console/wallet?from=installer",
            };
          }
          mockState.connected = true;
          mockState.accountEmail = "fresh@example.com";
          mockState.maskedKey = "sk-t••••9999";
          mockState.planReady = true;
          mockState.needsRecharge = false;
          mockState.authorizedAgentCount = 3;
          return structuredClone(mockState);
        }
        if (cmd === "setup_start_install") {
          installAttempts += 1;
          if (!rechargedForInstall) {
            mockState.needsRecharge = true;
            mockState.rechargeNotice = "当前模型钱包余额 ¥5.00，充值满 ¥10 后即可继续";
            mockState.hasFailure = true;
            mockState.rows[0].status = "failed";
            mockState.rows[0].detail = "当前模型钱包余额 ¥5.00，充值满 ¥10 后即可继续";
            return structuredClone(mockState);
          }
          mockState.needsRecharge = false;
          mockState.rechargeNotice = null;
          mockState.hasFailure = false;
          mockState.hasInstalled = true;
          for (const row of mockState.rows) {
            row.status = "ready";
            row.installed = true;
            row.detail = "已就绪";
          }
          return structuredClone(mockState);
        }
        if (cmd === "setup_recheck_balance") {
          recheckCalls += 1;
          if (rechargedForInstall) {
            mockState.needsRecharge = false;
            mockState.rechargeNotice = null;
            mockState.hasFailure = false;
            mockState.rows[0].status = "pending";
            mockState.rows[0].detail = "";
          }
          return structuredClone(mockState);
        }
        return null;
      },
    };
  });

  await page.goto("/");

  // 1. 登录阶段遇到未开通模型钱包 -> 保留已填邮箱密码，主按钮自然切换为「前往官网充值 ↗」
  await page.getByPlaceholder("邮箱").fill("fresh@example.com");
  await page.getByPlaceholder("密码").fill("Pass123456");
  await page.getByRole("button", { name: "登录", exact: true }).click();

  await expect(page.locator(".msg-banner.is-error")).toHaveCount(0);
  await expect(page.locator(".recharge-banner")).toContainText("尚未开通模型钱包");
  await expect(page.getByRole("button", { name: "反馈", exact: true })).toHaveCount(0);
  await expect(page.getByPlaceholder("邮箱")).toHaveValue("fresh@example.com");
  await expect(page.getByPlaceholder("密码")).toHaveValue("Pass123456");

  // 2. 点击「前往官网充值 ↗」跳转至 /console/wallet?from=installer
  await page.getByRole("button", { name: "前往官网充值 ↗" }).click();
  await expect(page.locator(".recharge-banner")).toContainText("完成充值后切回此窗口，将自动继续登录");

  // 3. 尚未付款先切回窗口 -> 静默复检仍保持温和等待态，不弹红错、不丢凭据
  await page.evaluate(() => {
    window.dispatchEvent(new Event("blur"));
    window.dispatchEvent(new Event("focus"));
  });
  await expect(page.locator(".msg-banner.is-error")).toHaveCount(0);
  await expect(page.getByRole("button", { name: "前往官网充值 ↗" })).toBeVisible();

  // 4. 在浏览器完成支付后再次切回窗口 -> 自动静默续接登录进入工作台
  await page.waitForTimeout(1600);
  await page.evaluate(() => {
    const fn = Reflect.get(window, "__MARK_LOGIN_RECHARGED__");
    if (typeof fn === "function") fn();
    window.dispatchEvent(new Event("blur"));
    window.dispatchEvent(new Event("focus"));
  });

  await expect(page.getByRole("button", { name: "一键安装" })).toBeVisible();
  await expect(page.locator(".toast-float")).toContainText("余额已生效");

  // 5. 点击「一键安装」后余额低于 ¥10 -> 工作台自然切为充值续接态（展示具体余额与满 ¥10 提示，隐藏 AI 修复与一键安装）
  await page.getByRole("button", { name: "一键安装" }).click();
  await expect(page.locator(".recharge-stage-tip")).toContainText("当前模型钱包余额 ¥5.00，充值满 ¥10 后即可继续");
  await expect(page.getByRole("button", { name: "前往官网充值 ↗" })).toBeVisible();
  await expect(page.getByRole("button", { name: "我已充值，继续" })).toBeVisible();
  await expect(page.getByRole("button", { name: /AI 修复/ })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "一键安装" })).toHaveCount(0);

  // 6. 点击工作台「前往官网充值 ↗」，在浏览器充值完成后切回窗口 -> 自动调用 setup_recheck_balance 并自动续跑安装直至就绪
  await page.getByRole("button", { name: "前往官网充值 ↗" }).click();
  await expect(page.locator(".recharge-stage-tip")).toContainText("完成支付后切回此窗口自动继续");

  await page.waitForTimeout(1600);
  await page.evaluate(() => {
    const fn = Reflect.get(window, "__MARK_INSTALL_RECHARGED__");
    if (typeof fn === "function") fn();
    window.dispatchEvent(new Event("blur"));
    window.dispatchEvent(new Event("focus"));
  });

  await expect(page.getByRole("button", { name: "打开 Orca" })).toBeVisible();

  const audit = await page.evaluate(() => {
    const fn = Reflect.get(window, "__GET_AUDIT__");
    return typeof fn === "function" ? fn() : null;
  });
  expect(audit).toEqual({
    websitePaths: [
      "/console/wallet?from=installer",
      "/console/wallet?from=installer",
    ],
    installAttempts: 2,
    recheckCalls: 1,
  });
});

test("打开 Orca 钱包引导：待激活展示「最后一步 · 开启 AI 对话」呼吸气泡与流光按钮 -> 点击接入 -> 就绪后自然淡出", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const mockState = {
      appVersion: "0.5.16",
      connected: true,
      accountEmail: "wallet@example.com",
      accountNickname: "WalletUser",
      maskedKey: "sk-t••••9988",
      planReady: true,
      needsRecharge: false,
      rechargeNotice: null as string | null,
      authorizedAgentCount: 3,
      target: "windows-x64",
      bundleMode: "thin" as const,
      installOrca: true,
      hasInstalled: true,
      orcaWalletPluginStatus: "pending" as "none" | "pending" | "activating" | "ready",
      aiRepair: {
        running: false,
        phase: "idle" as const,
        component: null,
        engine: null,
        round: 0,
        maxRounds: 3,
        startedAt: 0,
        elapsedMs: 0,
        message: "",
        steps: [],
        touchedFiles: [],
        pendingQuestion: null,
        hasPendingNote: false,
        lastResult: null,
      },
      installDir: "C:\\Users\\demo\\.local\\bin",
      stubBundle: false,
      running: false,
      hasFailure: false,
      logFilePath: null,
      startedAt: Date.now() - 40000,
      elapsedMs: 40000,
      rows: [
        { id: "codex", title: "Codex CLI", kind: "cli", status: "ready", installed: true, version: "0.177.4", selectedModel: "gpt-6.3-astra", detail: "已就绪", modelProbes: [] },
        { id: "claude", title: "Claude Code", kind: "cli", status: "ready", installed: true, version: "2.1.334", selectedModel: "claude-sonnet-5-5", detail: "已就绪", modelProbes: [] },
        { id: "agy", title: "Antigravity CLI", kind: "cli", status: "ready", installed: true, version: "1.5.30", selectedModel: "gemini-4-carbon", detail: "已就绪", modelProbes: [] },
        { id: "ccswitch", title: "CC Switch", kind: "desktop", status: "ready", installed: true, version: "4.0.54", selectedModel: null, detail: "已就绪", modelProbes: [] },
        { id: "orca", title: "Orca", kind: "desktop", status: "ready", installed: true, version: "1.4.316", selectedModel: null, detail: "已就绪", modelProbes: [] },
      ],
      events: [],
    };

    const openedApps: string[] = [];
    const w = window as unknown as Record<string, unknown>;
    w.__OPENED_APPS__ = openedApps;
    w.__SET_WALLET_STATUS__ = (st: "none" | "pending" | "activating" | "ready") => {
      mockState.orcaWalletPluginStatus = st;
    };
    w.__TAURI_INTERNALS__ = {
      transformCallback: () => 1,
      invoke: async (cmd: string, args: Record<string, unknown> = {}) => {
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_check_update") return null;
        if (cmd === "setup_open_app") {
          const app = String(args.app ?? "");
          openedApps.push(app);
          if (app === "orca" && mockState.orcaWalletPluginStatus === "pending") {
            mockState.orcaWalletPluginStatus = "activating";
          }
          return null;
        }
        return null;
      },
    };
  });

  await page.goto("/");

  // 1. 待激活态：打开 Orca 按钮带流光溢彩类，右上角悬浮「最后一步 · 开启 AI 对话」呼吸气泡
  const openBtn = page.getByRole("button", { name: "打开 Orca" });
  await expect(openBtn).toBeVisible();
  await expect(openBtn).toHaveClass(/is-orca-shimmer/);
  await expect(openBtn.locator(".cta-shimmer-track")).toBeVisible();

  const bubble = page.locator(".wallet-sync-bubble");
  await expect(bubble).toBeVisible();
  await expect(bubble).toHaveClass(/is-pending/);
  await expect(bubble).toHaveText("最后一步 · 开启 AI 对话");

  // 2. 点击打开 Orca -> 立即切换为「正在接入 AI 工作台…」
  await openBtn.click();
  await expect(bubble).toHaveClass(/is-activating/);
  await expect(bubble).toHaveText("正在接入 AI 工作台…");

  // 3. 后台完成安装 -> 短暂展示「已全部就绪」，随后自然淡出并关闭按钮流光
  await page.evaluate(() => {
    const fn = Reflect.get(window, "__SET_WALLET_STATUS__");
    if (typeof fn === "function") fn("ready");
  });
  await expect(bubble).toHaveClass(/is-ready/, { timeout: 3000 });
  await expect(bubble).toHaveText("已全部就绪");
  await expect(openBtn).not.toHaveClass(/is-orca-shimmer/);

  await expect(bubble).toBeHidden({ timeout: 4500 });
});

test("订阅配额/时段窗口触顶与订阅路径白名单：区分模型钱包余额不足并跳转 /console/subscription?from=installer", async ({
  page,
}) => {
  await page.addInitScript(() => {
    let overageEnabled = false;
    const websitePaths: string[] = [];

    const mockState = {
      appVersion: "0.5.20",
      connected: true,
      accountEmail: "sub-only@example.com",
      accountNickname: "SubOnly",
      maskedKey: "sk-t••••2026",
      planReady: true,
      needsRecharge: false,
      rechargeNotice: null as string | null,
      rechargeActionPath: null as string | null,
      authorizedAgentCount: 3,
      target: "macos-arm64",
      bundleMode: "thin" as const,
      installOrca: true,
      hasInstalled: false,
      aiRepair: {
        running: false,
        phase: "idle" as const,
        component: null,
        engine: null,
        round: 0,
        maxRounds: 3,
        startedAt: 0,
        elapsedMs: 0,
        message: "",
        steps: [],
        touchedFiles: [],
        pendingQuestion: null,
        hasPendingNote: false,
        lastResult: null,
      },
      installDir: "~/.local/bin",
      stubBundle: false,
      running: false,
      hasFailure: false,
      logFilePath: null,
      startedAt: 0,
      elapsedMs: 0,
      rows: [
        { id: "codex", title: "Codex CLI", kind: "cli", status: "pending", installed: false, version: "0.177.4", selectedModel: null, detail: "", modelProbes: [] },
        { id: "claude", title: "Claude Code", kind: "cli", status: "pending", installed: false, version: "2.1.334", selectedModel: null, detail: "", modelProbes: [] },
        { id: "agy", title: "Antigravity CLI", kind: "cli", status: "pending", installed: false, version: "1.5.30", selectedModel: null, detail: "", modelProbes: [] },
        { id: "ccswitch", title: "CC Switch", kind: "desktop", status: "pending", installed: false, version: "4.0.54", selectedModel: null, detail: "" },
        { id: "orca", title: "Orca", kind: "desktop", status: "pending", installed: false, version: "1.4.316", selectedModel: null, detail: "" },
      ],
      events: [],
    };

    const w = window as unknown as Record<string, unknown>;
    w.__ENABLE_OVERAGE__ = () => {
      overageEnabled = true;
    };
    w.__GET_SUB_PATHS__ = () => websitePaths;
    w.__TAURI_INTERNALS__ = {
      transformCallback: () => 1,
      invoke: async (cmd: string, args: Record<string, unknown> = {}) => {
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_check_update") return null;
        if (cmd === "setup_open_website") {
          websitePaths.push(String(args.path ?? ""));
          return null;
        }
        if (cmd === "setup_start_install") {
          if (!overageEnabled) {
            mockState.needsRecharge = true;
            mockState.rechargeNotice =
              "当前订阅配额或时段窗口已触顶，请等待自动恢复，或前往官网工作台开启模型钱包超额使用";
            mockState.rechargeActionPath = "/console/subscription?from=installer";
            mockState.hasFailure = true;
            mockState.rows[1].status = "failed";
            mockState.rows[1].detail = mockState.rechargeNotice;
            return structuredClone(mockState);
          }
          mockState.needsRecharge = false;
          mockState.rechargeNotice = null;
          mockState.rechargeActionPath = null;
          mockState.hasFailure = false;
          mockState.hasInstalled = true;
          for (const row of mockState.rows) {
            row.status = "ready";
            row.installed = true;
            row.detail = "已就绪";
          }
          return structuredClone(mockState);
        }
        if (cmd === "setup_recheck_balance") {
          if (overageEnabled) {
            mockState.needsRecharge = false;
            mockState.rechargeNotice = null;
            mockState.rechargeActionPath = null;
            mockState.hasFailure = false;
            mockState.rows[1].status = "pending";
            mockState.rows[1].detail = "";
          }
          return structuredClone(mockState);
        }
        return null;
      },
    };
  });

  await page.goto("/");
  await page.getByRole("button", { name: "一键安装" }).click();

  const tip = page.locator(".recharge-stage-tip");
  await expect(tip).toContainText("当前订阅配额或时段窗口已触顶");
  await expect(tip).toContainText("超额使用");
  await expect(tip).not.toContainText("套餐");
  await expect(tip).not.toContainText("余额不足");

  await page.getByRole("button", { name: "前往官网管理订阅 ↗" }).click();
  await expect(tip).toContainText("已在浏览器打开订阅页");

  await page.evaluate(() => {
    const fn = Reflect.get(window, "__ENABLE_OVERAGE__");
    if (typeof fn === "function") fn();
  });
  await page.getByRole("button", { name: "已开启或恢复，继续" }).click();
  await expect(page.getByRole("button", { name: "打开 Orca" })).toBeVisible();

  const paths = await page.evaluate(() => {
    const fn = Reflect.get(window, "__GET_SUB_PATHS__");
    return typeof fn === "function" ? fn() : [];
  });
  expect(paths).toEqual(["/console/subscription?from=installer"]);
});

test("服务端自定义门禁 notice（不含硬编码关键词）：startInstall 抛错先拉 snapshot 命中 needsRecharge 并弹出开通订阅门禁", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const websitePaths: string[] = [];
    const customNotice = "账号暂未激活桌面使用资格，请先前往官网开通";
    const mockState = {
      appVersion: "0.5.20",
      connected: true,
      accountEmail: "custom-gate@example.com",
      accountNickname: "CustomGate",
      maskedKey: "sk-t••••3030",
      planReady: true,
      needsRecharge: false,
      rechargeNotice: null as string | null,
      rechargeActionPath: null as string | null,
      authorizedAgentCount: 3,
      target: "macos-arm64",
      bundleMode: "thin" as const,
      installOrca: true,
      hasInstalled: false,
      aiRepair: {
        running: false,
        phase: "idle" as const,
        component: null,
        engine: null,
        round: 0,
        maxRounds: 3,
        startedAt: 0,
        elapsedMs: 0,
        message: "",
        steps: [],
        touchedFiles: [],
        pendingQuestion: null,
        hasPendingNote: false,
        lastResult: null,
      },
      installDir: "~/.local/bin",
      stubBundle: false,
      running: false,
      hasFailure: false,
      logFilePath: null,
      startedAt: 0,
      elapsedMs: 0,
      rows: [
        { id: "codex", title: "Codex CLI", kind: "cli", status: "pending", installed: false, version: "0.177.4", selectedModel: null, detail: "", modelProbes: [] },
        { id: "claude", title: "Claude Code", kind: "cli", status: "pending", installed: false, version: "2.1.334", selectedModel: null, detail: "", modelProbes: [] },
        { id: "agy", title: "Antigravity CLI", kind: "cli", status: "pending", installed: false, version: "1.5.30", selectedModel: null, detail: "", modelProbes: [] },
        { id: "ccswitch", title: "CC Switch", kind: "desktop", status: "pending", installed: false, version: "4.0.54", selectedModel: null, detail: "" },
        { id: "orca", title: "Orca", kind: "desktop", status: "pending", installed: false, version: "1.4.316", selectedModel: null, detail: "" },
      ],
      events: [],
    };

    const w = window as unknown as Record<string, unknown>;
    w.__GET_CUSTOM_GATE_PATHS__ = () => websitePaths;
    w.__TAURI_INTERNALS__ = {
      transformCallback: () => 1,
      invoke: async (cmd: string, args: Record<string, unknown> = {}) => {
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_check_update") return null;
        if (cmd === "setup_open_website") {
          websitePaths.push(String(args.path ?? ""));
          return null;
        }
        if (cmd === "setup_start_install") {
          // 模拟后端先写入 needsRecharge + 自定义 notice + 合法 actionPath，然后以不含硬编码关键词的 Err 返回
          mockState.needsRecharge = true;
          mockState.rechargeNotice = customNotice;
          mockState.rechargeActionPath = "/console/subscription?from=installer";
          throw customNotice;
        }
        return null;
      },
    };
  });

  await page.goto("/");
  await page.getByRole("button", { name: "一键安装" }).click();

  await expect(page.locator(".msg-banner.is-error")).toHaveCount(0);
  const tip = page.locator(".recharge-stage-tip");
  await expect(tip).toContainText("账号暂未激活桌面使用资格，请先前往官网开通");
  await page.getByRole("button", { name: "前往官网开通订阅 ↗" }).click();

  const paths = await page.evaluate(() => {
    const fn = Reflect.get(window, "__GET_CUSTOM_GATE_PATHS__");
    return typeof fn === "function" ? fn() : [];
  });
  expect(paths).toEqual(["/console/subscription?from=installer"]);
});

test("6 大组件主舞台：展示 Grok Build 图标与模型探针，老用户增量补齐不遮挡窗口", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const mockState = {
      appVersion: "0.5.24",
      connected: true,
      accountEmail: "grok-user@example.com",
      accountNickname: "GrokUser",
      maskedKey: "sk-t••••4747",
      planReady: true,
      needsRecharge: false,
      rechargeNotice: null,
      rechargeActionPath: null,
      authorizedAgentCount: 4,
      target: "macos-arm64",
      bundleMode: "thin" as const,
      installOrca: true,
      hasInstalled: true,
      aiRepair: {
        running: false,
        phase: "idle" as const,
        component: null,
        engine: null,
        round: 0,
        maxRounds: 3,
        startedAt: 0,
        elapsedMs: 0,
        message: "",
        steps: [],
        touchedFiles: [],
        pendingQuestion: null,
        hasPendingNote: false,
        lastResult: null,
      },
      installDir: "~/.local/bin",
      stubBundle: false,
      running: false,
      hasFailure: false,
      logFilePath: null,
      startedAt: 0,
      elapsedMs: 0,
      rows: [
        { id: "codex", title: "Codex CLI", kind: "cli", status: "ready", installed: true, version: "0.178.0", selectedModel: "gpt-6.3-astra", detail: "已就绪", modelProbes: [] },
        { id: "claude", title: "Claude Code", kind: "cli", status: "ready", installed: true, version: "2.1.334", selectedModel: "claude-sonnet-5-5", detail: "已就绪", modelProbes: [] },
        { id: "agy", title: "Antigravity CLI", kind: "cli", status: "ready", installed: true, version: "1.5.30", selectedModel: "gemini-4-carbon", detail: "已就绪", modelProbes: [] },
        {
          id: "grok",
          title: "Grok Build",
          kind: "cli",
          status: "ready",
          installed: true,
          version: "1.0.122",
          selectedModel: "grok-4.7",
          detail: "已就绪",
          modelProbes: [{ model: "grok-4.7", tier: "旗舰", ok: true, elapsedMs: 650, error: null }],
        },
        { id: "ccswitch", title: "CC Switch", kind: "desktop", status: "ready", installed: true, version: "4.0.65", selectedModel: null, detail: "已就绪" },
        { id: "orca", title: "Orca", kind: "desktop", status: "ready", installed: true, version: "1.4.327", selectedModel: null, detail: "已就绪" },
      ],
      events: [],
    };
    Reflect.set(window, "__TAURI_INTERNALS__", {
      transformCallback: () => 1,
      invoke: async (cmd: string) => {
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_check_update") return null;
        return null;
      },
    });
  });

  await page.setViewportSize({ width: 600, height: 640 });
  await page.goto("/");

  await expect(page.locator(".logo-dock .logo-orb")).toHaveCount(6);
  await page.locator(".status-line-btn").click();
  await expect(page.locator(".drawer-shell")).toHaveClass(/open/);
  await expect(page.locator(".glass-sheet")).toContainText("Grok Build");
  await expect(page.locator(".glass-sheet")).toContainText("grok-4.7");
});

test("启动只读更新说明卡片：结构化列表、零 config.toml 文案、立即同步/稍后、同步中状态芯片与完成后恢复全部已就绪", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const mockState = {
      appVersion: "0.6.1",
      updateInfo: {
        currentVersion: "0.6.1",
        latestVersion: "0.6.1",
        hasUpdate: false,
        publishedAt: null,
        fileSize: null,
        installNote: null,
        source: "website",
      },
      updateState: {
        phase: "idle",
        targetVersion: null,
        downloadedBytes: 0,
        totalBytes: null,
        percent: null,
        speedBytesPerSec: null,
        sourceLabel: null,
        canApplyInPlace: true,
        inPlaceBlockReason: null,
        error: null,
      },
      postUpgradeNotice: {
        fromVersion: "0.6.0",
        toVersion: "0.6.1",
        title: "新功能待同步",
        summary: "新功能待同步",
        items: [
          "优化 Grok 模型显示名称（如 Grok 4.7）",
          "内置统一媒体工具（支持对话直接生图与生视频）",
          "同步最新模型与客户端配置",
        ],
        reconcileStatus: "pendingConfirm",
        deferredReason: null,
        pendingComponents: ["统一媒体工具"],
      },
      connected: true,
      accountEmail: "demo@example.com",
      maskedKey: "sk-t••••3456",
      planReady: true,
      authorizedAgentCount: 4,
      target: "windows-x64",
      bundleMode: "thin",
      installOrca: true,
      hasInstalled: true,
      installDir: "C:\\Users\\demo\\.local\\bin",
      stubBundle: false,
      running: false,
      hasFailure: false,
      logFilePath: null,
      startedAt: 0,
      elapsedMs: 0,
      rows: [
        { id: "codex", title: "Codex CLI", kind: "cli", status: "ready", installed: true, version: "0.178.0", selectedModel: "gpt-6.3-astra", detail: "已就绪", modelProbes: [] },
        { id: "grok", title: "Grok Build", kind: "cli", status: "ready", installed: true, version: "1.0.122", selectedModel: "grok-4.7", detail: "已就绪", modelProbes: [] },
        { id: "orca", title: "Orca", kind: "desktop", status: "ready", installed: true, version: "1.4.327", selectedModel: null, detail: "已就绪" },
      ],
      events: [],
    };
    let resolveConfirm: (() => void) | null = null;
    Reflect.set(window, "__RESOLVE_RECONCILE__", () => resolveConfirm?.());
    Reflect.set(window, "__TAURI_INTERNALS__", {
      transformCallback: () => 1,
      invoke: async (cmd: string) => {
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_check_update") return structuredClone(mockState.updateInfo);
        if (cmd === "setup_apply_deferred_reconcile") {
          mockState.postUpgradeNotice = {
            ...mockState.postUpgradeNotice,
            title: "正在同步环境与配置…",
            summary: "正在同步环境与配置…",
            items: ["正在同步配置与组件，请稍候…"],
            reconcileStatus: "running",
          };
          await new Promise<void>((resolve) => {
            resolveConfirm = resolve;
          });
          mockState.postUpgradeNotice = {
            fromVersion: "0.6.0",
            toVersion: "0.6.1",
            title: "已完成本机同步",
            summary: "已完成本机同步",
            items: [
              "已同步最新模型与客户端配置",
              "已配置统一媒体工具（支持对话直接生图与生视频）",
              "若已打开 Orca，重启即可生效",
            ],
            reconcileStatus: "completed",
            deferredReason: null,
            pendingComponents: [],
          };
          return structuredClone(mockState);
        }
        if (cmd === "setup_dismiss_post_upgrade_notice") {
          return { ...structuredClone(mockState), postUpgradeNotice: null };
        }
        return null;
      },
    });
  });

  await page.setViewportSize({ width: 600, height: 640 });
  await page.goto("/");

  // 1. 待确认同步卡片采用清晰列表布局，无「发现新版本」和 config.toml 字样，下方不与「全部已就绪」冲突
  const card = page.locator(".post-upgrade-banner");
  await expect(card).toBeVisible();
  await expect(card).toContainText("新功能待同步");
  await expect(card).not.toContainText("发现新版本");
  await expect(card.locator("ul.update-banner-list li")).toHaveCount(3);
  await expect(card.getByRole("button", { name: "立即同步" })).toBeVisible();
  await expect(card.getByRole("button", { name: "稍后" })).toBeVisible();
  await expect(page.locator(".status-line-btn")).toContainText("3 / 3");
  await expect(page.locator(".status-line-btn")).toContainText("已安装 · 有新功能待同步");
  await expect(page.locator(".status-line-btn")).not.toContainText("全部已就绪");
  await expect(page.locator("body")).not.toContainText("config.toml");

  // 2. 点击「立即同步」后同步中状态芯片显示「正在同步中…」，主按钮禁用并显示「正在更新中…」
  await card.getByRole("button", { name: "立即同步" }).click();
  await expect(page.getByRole("button", { name: "正在更新中…" })).toBeDisabled();
  await expect(card.locator(".update-running-chip")).toContainText("正在同步中…");

  // 3. 同步完成后变为「已完成本机同步」，下方状态恢复「全部已就绪」
  await page.evaluate(() => {
    const fn = Reflect.get(window, "__RESOLVE_RECONCILE__");
    if (typeof fn === "function") fn();
  });
  await expect(card).toContainText("已完成本机同步");
  await expect(card).toContainText("v0.6.1");
  await expect(card.locator("ul.update-banner-list li")).toHaveCount(3);
  await expect(page.locator(".status-line-btn")).toContainText("3 / 3");
  await expect(page.locator(".status-line-btn")).toContainText("全部已就绪");
  await expect(page.locator(".ready-restart-hint")).toHaveText("若已打开 Orca，重启即可生效");
  await expect(page.locator("body")).not.toContainText("config.toml");
});

test("文案去歧义专项：软件升级横幅与 6/6 本机新功能待同步（含 pendingConfirm/deferred/needsAttention/completed 状态切换）", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const mockState = {
      appVersion: "0.6.2",
      updateInfo: {
        currentVersion: "0.6.2",
        latestVersion: "0.6.3",
        hasUpdate: true,
        publishedAt: "2026-12-31T08:00:00Z",
        fileSize: 10485760,
        installNote: null,
        source: "website",
      },
      updateState: {
        phase: "idle",
        targetVersion: null,
        downloadedBytes: 0,
        totalBytes: null,
        percent: null,
        speedBytesPerSec: null,
        sourceLabel: null,
        canApplyInPlace: true,
        inPlaceBlockReason: null,
        error: null,
      },
      postUpgradeNotice: {
        fromVersion: "0.6.2",
        toVersion: "0.6.2",
        title: "新功能待同步",
        summary: "新功能待同步",
        items: ["升级内置统一媒体工具（优化生图与生视频体验）"],
        reconcileStatus: "pendingConfirm" as
          | "pendingConfirm"
          | "running"
          | "completed"
          | "deferred"
          | "needsAttention",
        deferredReason: null as string | null,
        pendingComponents: ["统一媒体工具"],
      },
      connected: true,
      accountEmail: "demo@example.com",
      maskedKey: "sk-t••••4567",
      planReady: true,
      authorizedAgentCount: 4,
      target: "macos-arm64",
      bundleMode: "thin",
      installOrca: true,
      hasInstalled: true,
      installDir: "~/.local/bin",
      stubBundle: false,
      running: false,
      hasFailure: false,
      logFilePath: null,
      startedAt: 0,
      elapsedMs: 0,
      rows: [
        { id: "codex", title: "Codex CLI", kind: "cli", status: "ready", installed: true, version: "0.178.0", selectedModel: "gpt-6.3-astra", detail: "已就绪", modelProbes: [] },
        { id: "claude", title: "Claude Code", kind: "cli", status: "ready", installed: true, version: "2.1.334", selectedModel: "claude-sonnet-5-5", detail: "已就绪", modelProbes: [] },
        { id: "agy", title: "Antigravity CLI", kind: "cli", status: "ready", installed: true, version: "1.5.30", selectedModel: "gemini-4-carbon", detail: "已就绪", modelProbes: [] },
        { id: "grok", title: "Grok Build", kind: "cli", status: "ready", installed: true, version: "1.0.122", selectedModel: "grok-4.7", detail: "已就绪", modelProbes: [] },
        { id: "ccswitch", title: "CC Switch", kind: "desktop", status: "ready", installed: true, version: "4.0.65", selectedModel: null, detail: "已就绪" },
        { id: "orca", title: "Orca", kind: "desktop", status: "ready", installed: true, version: "1.4.327", selectedModel: null, detail: "已就绪" },
      ],
      events: [],
    };
    Reflect.set(
      window,
      "__SET_NOTICE_STATUS__",
      (status: "pendingConfirm" | "deferred" | "needsAttention" | "completed") => {
        mockState.postUpgradeNotice.reconcileStatus = status;
        if (status === "completed") {
          mockState.postUpgradeNotice.title = "已完成本机同步";
          mockState.postUpgradeNotice.summary = "已完成本机同步";
          mockState.postUpgradeNotice.pendingComponents = [];
        }
      }
    );
    Reflect.set(window, "__TAURI_INTERNALS__", {
      transformCallback: () => 1,
      invoke: async (cmd: string) => {
        if (cmd === "setup_snapshot") return structuredClone(mockState);
        if (cmd === "setup_check_update") return structuredClone(mockState.updateInfo);
        if (cmd === "setup_apply_deferred_reconcile") {
          mockState.postUpgradeNotice = {
            fromVersion: "0.6.2",
            toVersion: "0.6.2",
            title: "已完成本机同步",
            summary: "已完成本机同步",
            items: ["已配置统一媒体工具（支持对话直接生图与生视频）"],
            reconcileStatus: "completed",
            deferredReason: null,
            pendingComponents: [],
          };
          return structuredClone(mockState);
        }
        return null;
      },
    });
  });

  await page.goto("/");

  // 1. 软件升级横幅：明确区分「安装器有新版本 v0.6.3」与「立即升级」按钮
  const upgradeBanner = page.locator(".update-banner:not(.post-upgrade-banner)");
  await expect(upgradeBanner).toBeVisible();
  await expect(upgradeBanner).toContainText("安装器有新版本 v0.6.3");
  await expect(upgradeBanner).not.toContainText("发现新版本");
  await expect(upgradeBanner.getByRole("button", { name: "立即升级" })).toBeVisible();
  await expect(upgradeBanner.getByRole("button", { name: "稍后" })).toBeVisible();

  // 2. 本机同步卡片 PendingConfirm：标题「新功能待同步」、按钮「立即同步」，下方显示「6 / 6 已安装 · 有新功能待同步」
  const syncCard = page.locator(".post-upgrade-banner");
  const statusLine = page.locator(".status-line-btn");
  await expect(syncCard).toBeVisible();
  await expect(syncCard).toContainText("新功能待同步");
  await expect(syncCard).toContainText("升级内置统一媒体工具（优化生图与生视频体验）");
  await expect(syncCard).not.toContainText("发现新版本");
  await expect(syncCard.getByRole("button", { name: "立即同步" })).toBeVisible();
  await expect(statusLine).toContainText("6 / 6");
  await expect(statusLine).toContainText("已安装 · 有新功能待同步");
  await expect(statusLine).not.toContainText("全部已就绪");

  // 3. deferred 与 needsAttention 状态同样维持「已安装 · 有新功能待同步」
  await page.evaluate(() => {
    const fn = Reflect.get(window, "__SET_NOTICE_STATUS__");
    if (typeof fn === "function") fn("deferred");
  });
  await expect(statusLine).toContainText("已安装 · 有新功能待同步", { timeout: 3500 });
  await expect(statusLine).not.toContainText("全部已就绪");

  await page.evaluate(() => {
    const fn = Reflect.get(window, "__SET_NOTICE_STATUS__");
    if (typeof fn === "function") fn("needsAttention");
  });
  await expect(statusLine).toContainText("已安装 · 有新功能待同步", { timeout: 3500 });
  await expect(statusLine).not.toContainText("全部已就绪");

  // 4. 恢复待同步并点击「立即同步」完成后，标题变为「已完成本机同步」，下方恢复「6 / 6 全部已就绪」
  await page.evaluate(() => {
    const fn = Reflect.get(window, "__SET_NOTICE_STATUS__");
    if (typeof fn === "function") fn("pendingConfirm");
  });
  await expect(syncCard.getByRole("button", { name: "立即同步" })).toBeVisible({ timeout: 3500 });
  await syncCard.getByRole("button", { name: "立即同步" }).click();
  await expect(syncCard).toContainText("已完成本机同步");
  await expect(syncCard).toContainText("v0.6.2");
  await expect(statusLine).toContainText("6 / 6");
  await expect(statusLine).toContainText("全部已就绪");
});

test("窄屏三种原生客户端可按行选回官方，保留选中原会话提示", async ({ page }) => {
  await page.setViewportSize({ width: 480, height: 560 });
  await page.addInitScript(() => {
    const rows = [["claude", "Claude Code"], ["agy", "Antigravity CLI"], ["grok", "Grok Build"]]
      .map(([id, title]) => ({
        id, title, kind: "cli", status: "ready", installed: true, hasOriginalConfig: true,
        configMode: "tokenMatrix", detail: "已安装", activeProviderName: "Token Matrix",
        providers: [
          { id: "token-matrix", name: "Token Matrix", isCurrent: true, isTokenMatrix: true, isOriginal: false },
          { id: "pre-install-backup", name: title + " 官方", isCurrent: false, isTokenMatrix: false, isOriginal: true },
        ],
      }));
    const state = { connected: true, planReady: true, hasInstalled: true, rows, events: [], authorizedAgentCount: 3 };
    Reflect.set(window, "__TAURI_INTERNALS__", {
      transformCallback: () => 1,
      invoke: async (cmd: string, args: Record<string, unknown> = {}) => {
        if (cmd === "setup_snapshot") return structuredClone(state);
        if (cmd === "setup_check_update") return null;
        if (cmd !== "setup_switch_cli_config") throw Error("意外操作");
        const row = rows.find((r) => r.id === args.component)!;
        for (const option of row.providers) {
          option.isCurrent = option.id === args.providerId;
          if (option.isCurrent) {
            row.configMode = option.isOriginal ? "original" : "tokenMatrix";
            row.activeProviderName = option.name;
          }
        }
        return structuredClone(state);
      },
    });
  });
  await page.goto("/");
  await page.locator(".status-line-btn").click();
  const sheet = page.locator(".glass-sheet");
  await expect(sheet.locator(".sheet-session-note")).toContainText("选中原会话");
  for (const title of ["Claude Code", "Antigravity CLI", "Grok Build"]) {
    const row = sheet.locator(".sheet-row", { hasText: title });
    const official = row.getByRole("button", { name: "官方", exact: true });
    await official.click();
    await expect(official).toHaveClass(/active/);
    await row.getByRole("button", { name: "TM", exact: true }).click();
    await expect(official).not.toHaveClass(/active/);
  }
  await expect(sheet.locator(".sheet-session-note")).toBeInViewport();
  expect(await sheet.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
});
