import { expect, test } from "@playwright/test";

test("极简两步闭环：邮箱密码登录 -> 零技术堆砌一键安装 -> 打开 Orca，专业细节折叠进更多选项", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const mockState = {
      connected: false,
      accountEmail: null as string | null,
      maskedKey: null as string | null,
      planReady: false,
      authorizedAgentCount: 0,
      target: "windows-x64",
      bundleMode: "thin" as "offline" | "thin",
      installOrca: true,
      hasInstalled: false,
      aiRepair: {
        running: false,
        component: null as string | null,
        engine: null as string | null,
        round: 0,
        maxRounds: 3,
        message: "",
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
          status: "pending",
          installed: false,
          version: "0.177.3",
          selectedModel: null as string | null,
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
          version: "2.1.334",
          selectedModel: null as string | null,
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
          version: "1.5.23",
          selectedModel: null as string | null,
          installPath: null as string | null,
          detail: "",
        },
        {
          id: "ccswitch",
          title: "CC Switch",
          kind: "desktop",
          status: "pending",
          installed: false,
          version: "4.0.51",
          selectedModel: null as string | null,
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
          installPath: null as string | null,
          detail: "",
        },
      ],
      events: ["[12:00:00] Token Matrix Setup 启动"],
    };

    const calls: Array<{ cmd: string; args: Record<string, unknown> }> = [];
    let clipboardText = "";

    const mockWin = window as unknown as {
      __MOCK_CALLS__?: typeof calls;
      __SET_RUNNING__?: () => void;
      __SET_FAILURE__?: () => void;
      __TAURI_INTERNALS__?: unknown;
    };
    mockWin.__MOCK_CALLS__ = calls;
    mockWin.__SET_RUNNING__ = () => {
      mockState.running = true;
      mockState.rows[0].status = "downloading";
      mockState.rows[0].progressPercent = 48;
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
        if (cmd === "setup_snapshot") {
          return structuredClone(mockState);
        }
        if (cmd === "setup_open_website") {
          return null;
        }
        if (cmd === "setup_login_email") {
          const req = (args.request ?? {}) as {
            email?: string;
            password?: string;
            totpCode?: string | null;
          };
          if (req.email === "nokey@example.com") {
            throw {
              code: "NO_API_KEY",
              message: "该账号尚未开通模型钱包，请先前往官网向模型钱包转入余额",
              actionPath: "/console/center",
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
          mockState.rows[0].selectedModel = "gpt-5.3-codex";
          mockState.rows[1].selectedModel = "claude-sonnet-4-6";
          mockState.rows[2].status = "skipped";
          return structuredClone(mockState);
        }
        if (cmd === "setup_disconnect_key") {
          mockState.connected = false;
          mockState.accountEmail = null;
          mockState.maskedKey = null;
          mockState.planReady = false;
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
              {
                id: "codex",
                label: "Codex CLI",
                issues: [
                  {
                    id: "codex-auth-401",
                    label: "提示 401 / 要求登录 ChatGPT",
                    description: "旧 OAuth 残留",
                    symptomPrompt: "清理 auth.json",
                  },
                ],
              },
            ],
          };
        }
        if (cmd === "setup_run_ai_repair") {
          const req = (args.request ?? {}) as { component?: string };
          return {
            ok: true,
            component: req.component ?? "claude",
            engine: "Codex CLI",
            rounds: 1,
            elapsedMs: 3200,
            summary: "Claude Code 配置清洁度检查及 3/3 个主模型验收全部通过",
            error: null,
          };
        }
        if (cmd === "plugin:clipboard-manager|write_text") {
          clipboardText = String(args.text ?? "");
          return clipboardText;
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
            { model: "claude-sonnet-5-5", tier: "日常", ok: true, elapsedMs: 850, error: null },
          ];
          mockState.rows[3].status = "ready";
          mockState.rows[3].installed = true;
          mockState.rows[4].status = "ready";
          mockState.rows[4].installed = true;
          mockState.events.push("[12:00:38] 安装与连接检查全部完成");
          return structuredClone(mockState);
        }
        if (cmd === "setup_uninstall_cli") {
          const comp = String(args.component ?? "");
          const row = mockState.rows.find((r) => r.id === comp);
          if (row) {
            row.installed = false;
            row.status = "pending";
            row.detail = "已卸载";
          }
          return structuredClone(mockState);
        }
        if (cmd === "setup_restore_configs") {
          mockState.events.push("[12:01:00] 已恢复客户端原始配置备份");
          return structuredClone(mockState);
        }
        if (cmd === "setup_submit_feedback") {
          return { id: "550e8400-e29b-41d4-a716-446655440000" };
        }
        if (cmd === "setup_open_app") {
          return null;
        }
        if (cmd === "setup_check_update") {
          return {
            currentVersion: "0.3.2",
            latestVersion: "0.3.2",
            hasUpdate: false,
            publishedAt: "2026-12-13T18:52:29Z",
            fileSize: 4561058,
            installNote: null,
            source: "website",
          };
        }
        if (cmd === "setup_open_update_download") {
          return null;
        }
        throw new Error(`Unexpected Tauri command: ${cmd}`);
      },
    };
  });

  await page.goto("/");

  // 1. 登录页纯净单焦点：无冗余导入条、无组件表、微信绿主色与首开高亮；布局底栏自动完成版本检查并始终可见
  await expect(page.getByRole("heading", { name: "登录账号" })).toBeVisible();
  await expect(page.getByText(/一键导入/)).toHaveCount(0);
  await expect(page.locator(".comp-list")).toHaveCount(0);
  const footer = page.locator(".shell-footer");
  await expect(footer).toBeVisible();
  await expect(footer).toContainText("v0.3.2");
  await expect(footer).toContainText("已是最新");
  await expect(footer.getByRole("button", { name: "检查更新" })).toBeVisible();

  const emailInput = page.getByPlaceholder("邮箱");
  const passwordInput = page.getByPlaceholder("密码");
  const loginBtn = page.getByRole("button", { name: "登录", exact: true });
  const websiteBtn = page.getByRole("button", { name: /前往官网/ });

  await expect(emailInput).toHaveClass(/guide-field/);
  await expect(websiteBtn).toHaveClass(/guide-site/);
  const primaryBg = await loginBtn.evaluate((el) => getComputedStyle(el).backgroundColor);
  expect(primaryBg).toBe("rgb(7, 193, 96)");

  await websiteBtn.click();

  // 2. 未开通模型钱包时展示面向普通用户的提示与官网跳转按钮（无 API 字样）
  await emailInput.fill("nokey@example.com");
  await passwordInput.fill("Pass123456");
  await expect(loginBtn).toHaveClass(/guide-cta/);
  await loginBtn.click();
  await expect(page.getByText(/尚未开通模型钱包/)).toBeVisible();
  await expect(page.getByText(/API/i)).toHaveCount(0);
  await page.locator(".msg-banner .msg-action").click();

  // 3. 2FA 账号自动展开 6 位验证码框并登录进入安装页
  await emailInput.fill("2fa@example.com");
  await passwordInput.fill("Pass123456");
  await loginBtn.click();
  const totpInput = page.getByPlaceholder("6 位两步验证码");
  await expect(totpInput).toBeVisible();
  await totpInput.fill("123456");
  await loginBtn.click();

  // 4. 安装主视口极致干净：默认隐藏全部技术组件名、版本号、模型 ID，且不存在任何跳过 Orca 的开关
  await expect(page.getByRole("heading", { name: "准备就绪" })).toBeVisible();
  await expect(page.getByText("2fa@example.com")).toBeVisible();
  await expect(page.getByText("Codex CLI")).toHaveCount(0);
  await expect(page.getByText("gpt-5.3-codex")).toHaveCount(0);
  await expect(page.getByText("v0.177.3")).toHaveCount(0);
  await expect(page.locator("input[type='checkbox']")).toHaveCount(0);

  const installBtn = page.getByRole("button", { name: "一键安装" });
  await expect(installBtn).toHaveClass(/guide-cta/);

  // 5. 一键安装完成后：单一高亮「打开 Orca」主按钮 + 常驻「AI 修复」入口，不堆砌 CC Switch / 重新检查
  await installBtn.click();
  await expect(page.getByRole("heading", { name: "安装完成" })).toBeVisible();
  const openOrcaBtn = page.getByRole("button", { name: "打开 Orca" });
  await expect(openOrcaBtn).toBeVisible();
  await expect(openOrcaBtn).toHaveClass(/guide-cta/);
  await expect(page.getByRole("button", { name: "AI 修复" })).toBeVisible();
  await expect(page.getByRole("button", { name: "打开 CC Switch" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "重新检查" })).toHaveCount(0);

  await openOrcaBtn.click();
  await expect(openOrcaBtn).not.toHaveClass(/guide-cta/);

  // 5B. 点击常驻「AI 修复」按钮，打开弹窗并点选服务端预设问题执行修复
  await page.getByRole("button", { name: "AI 修复" }).click();
  const repairDialog = page.getByRole("dialog");
  await expect(repairDialog).toBeVisible();
  await expect(repairDialog.getByRole("button", { name: "模型列表不对 / 用不了 Opus" })).toBeVisible();
  await repairDialog.getByRole("button", { name: "模型列表不对 / 用不了 Opus" }).click();
  await repairDialog.getByRole("button", { name: "开始 AI 修复" }).click();
  await expect(repairDialog).toContainText("修复完成并通过验收");
  await expect(repairDialog).toContainText("3/3 个主模型验收全部通过");
  await repairDialog.getByRole("button", { name: "关闭", exact: true }).click();
  await expect(repairDialog).toHaveCount(0);

  // 6. 展开底部「更多选项」后，专业明细、主模型验收胶囊、Orca 必装条目、CC Switch、安装目录、恢复原配置、日志全部可用，且无 Orca 开关
  await page.getByRole("button", { name: /更多选项/ }).click();
  await expect(page.getByText("gpt-5.3-codex")).toBeVisible();
  await expect(page.getByText("claude-sonnet-4-6")).toBeVisible();
  await expect(page.getByText("claude-opus-5-5")).toBeVisible();
  await expect(page.getByText("未开通")).toBeVisible();
  await expect(page.locator(".comp-list .comp-item", { hasText: "Orca" })).toContainText("已完成");
  await expect(page.locator("input[type='checkbox']")).toHaveCount(0);
  await expect(page.getByText("C:\\Users\\demo\\AppData\\Local\\TokenMatrix\\bin")).toBeVisible();
  await expect(page.getByRole("button", { name: "打开 CC Switch" })).toBeVisible();
  await expect(page.getByRole("button", { name: "重新检查" })).toBeVisible();

  await page.getByRole("button", { name: "恢复原配置" }).click();
  await page.getByRole("button", { name: "确认恢复原配置" }).click();
  await page.getByRole("button", { name: /日志/ }).click();
  await expect(page.getByText("已恢复客户端原始配置备份")).toBeVisible();

  // 7. 故障态自动上报无需用户强点反馈，主卡片仅留重试安装，手动补充反馈保留在更多选项内
  await page.evaluate(() => {
    (window as unknown as { __SET_FAILURE__: () => void }).__SET_FAILURE__();
  });
  await page.waitForTimeout(2100);
  await expect(page.getByRole("heading", { name: "安装未完成" })).toBeVisible();
  await expect(page.getByRole("button", { name: "重试安装" })).toBeVisible();
  await expect(page.getByRole("button", { name: "反馈问题" })).toHaveCount(0);
  await page.getByRole("button", { name: "问题反馈" }).click();
  await expect(page.locator("select.feedback-select")).toHaveValue("codex");
  await page.locator("textarea.feedback-textarea").fill("连接检查超时");
  await page.getByRole("button", { name: "提交", exact: true }).click();
  await expect(page.getByText("550e8400-e29b-41d4-a716-446655440000")).toBeVisible();

  const audit = await page.evaluate(() => {
    const calls = (
      window as unknown as {
        __MOCK_CALLS__: Array<{ cmd: string; args: Record<string, unknown> }>;
      }
    ).__MOCK_CALLS__;
    const websitePaths = calls
      .filter((c) => c.cmd === "setup_open_website")
      .map((c) => c.args.path);
    const fb = calls.find((c) => c.cmd === "setup_submit_feedback");
    const request = fb?.args.request as { categories?: string[] } | undefined;
    return { websitePaths, categories: request?.categories ?? [] };
  });
  expect(audit.websitePaths).toEqual(["home", "/console/center"]);
  expect(audit.categories).toEqual(["客户端连接"]);
});

test("打开后检测到新版安装器：顶部温和推荐升级、支持一键下载、关闭后失败态仍提醒重装修复", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const updatePayload = {
      currentVersion: "0.3.2",
      latestVersion: "0.3.5",
      hasUpdate: true,
      publishedAt: "2026-12-14T08:00:00Z",
      fileSize: 4561058,
      installNote: "如出现 Windows 已保护你的电脑，点更多信息仍要运行。",
      source: "website",
    };
    const mockState = {
      appVersion: "0.3.2",
      updateInfo: null as typeof updatePayload | null,
      connected: true,
      accountEmail: "demo@example.com",
      maskedKey: "sk-t••••3456",
      planReady: true,
      authorizedAgentCount: 1,
      target: "windows-x64",
      bundleMode: "thin",
      installOrca: true,
      installDir: "C:\\Users\\demo\\AppData\\Local\\TokenMatrix\\bin",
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
          selectedModel: "gpt-5.3-codex",
          installPath: null,
          detail: "",
        },
      ],
      events: [],
    };
    const calls: Array<{ cmd: string; args: Record<string, unknown> }> = [];
    const mockWin = window as unknown as {
      __MOCK_CALLS__?: typeof calls;
      __TAURI_INTERNALS__?: unknown;
    };
    mockWin.__MOCK_CALLS__ = calls;
    mockWin.__TAURI_INTERNALS__ = {
      transformCallback: () => 1,
      invoke: async (cmd: string, args: Record<string, unknown> = {}) => {
        calls.push({ cmd, args });
        if (cmd === "setup_snapshot") {
          return structuredClone(mockState);
        }
        if (cmd === "setup_check_update") {
          mockState.updateInfo = updatePayload;
          return structuredClone(updatePayload);
        }
        if (cmd === "setup_open_update_download") {
          return null;
        }
        if (cmd === "setup_start_install") {
          mockState.hasFailure = true;
          mockState.rows[0].status = "failed";
          mockState.rows[0].detail = "缺少伴随文件";
          return structuredClone(mockState);
        }
        throw new Error(`Unexpected Tauri command: ${cmd}`);
      },
    };
  });

  await page.goto("/");

  // 1. 打开后自动触发版本检查并展示升级横幅（推荐新版重新安装修复旧问题）
  const banner = page.locator(".update-banner");
  await expect(banner).toBeVisible();
  await expect(banner).toContainText("发现新版本 v0.3.5");
  await expect(banner).toContainText("当前 v0.3.2");
  await expect(banner).toContainText("重新安装可自动修复旧版本问题");

  // 2. 点击下载新版触发受白名单保护的下载命令并展示下载提示与系统安装说明
  await banner.getByRole("button", { name: "下载新版 ↗" }).click();
  await expect(banner).toContainText("已在浏览器开始下载");
  await expect(banner).toContainText("Windows 已保护你的电脑");

  // 3. 暂不升级可关闭顶部横幅；但安装失败后失败摘要内仍提醒升级新版重新安装
  await page.getByRole("button", { name: "暂不升级" }).click();
  await expect(banner).toHaveCount(0);

  await page.getByRole("button", { name: "一键安装" }).click();
  await expect(page.getByRole("heading", { name: "安装未完成" })).toBeVisible();
  const failTip = page.locator(".failed-upgrade-tip");
  await expect(failTip).toBeVisible();
  await expect(failTip).toContainText("推荐下载 v0.3.5 重新安装以修复问题");
  await failTip.getByRole("button", { name: "下载新版 ↗" }).click();

  // 4. 顶层布局底栏无需展开「更多选项」即可看到安装器版本与新版下载入口，且「更多选项」不再藏版本行
  const footer = page.locator(".shell-footer");
  await expect(footer).toBeVisible();
  await expect(footer).toContainText("v0.3.2");
  await expect(footer).toContainText("有新版 v0.3.5");
  await expect(footer.getByRole("button", { name: "下载新版 ↗" })).toBeVisible();
  await page.getByRole("button", { name: /更多选项/ }).click();
  await expect(page.locator(".version-bar")).toHaveCount(0);

  const downloadCalls = await page.evaluate(() => {
    const raw = Reflect.get(window, "__MOCK_CALLS__");
    if (!Array.isArray(raw)) return 0;
    return raw.filter(
      (c): c is { cmd: string } =>
        Boolean(c && typeof c === "object" && "cmd" in c && c.cmd === "setup_open_update_download"),
    ).length;
  });
  expect(downloadCalls).toBe(2);
});

test("已安装 CLI 展示与单独卸载：仅 CLI 提供卸载按钮、二次确认支持取消与执行、Orca 与 CC Switch 不提供卸载", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const mockState = {
      appVersion: "0.3.2",
      updateInfo: {
        currentVersion: "0.3.2",
        latestVersion: "0.3.2",
        hasUpdate: false,
        publishedAt: "2026-12-13T18:52:29Z",
        fileSize: 4561058,
        installNote: null,
        source: "website",
      },
      connected: true,
      accountEmail: "demo@example.com",
      maskedKey: "sk-t••••3456",
      planReady: true,
      authorizedAgentCount: 3,
      target: "windows-x64",
      bundleMode: "thin",
      installOrca: true,
      installDir: "C:\\Users\\demo\\AppData\\Local\\TokenMatrix\\bin",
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
          version: "0.177.3",
          selectedModel: "gpt-5.3-codex",
          installPath: "C:\\Users\\demo\\AppData\\Local\\TokenMatrix\\bin\\codex.exe",
          detail: "已安装",
        },
        {
          id: "claude",
          title: "Claude Code",
          kind: "cli",
          status: "pending",
          installed: true,
          version: "2.1.334",
          selectedModel: "claude-sonnet-4-6",
          installPath: "C:\\Users\\demo\\AppData\\Local\\TokenMatrix\\bin\\claude.exe",
          detail: "已安装",
        },
        {
          id: "agy",
          title: "Antigravity CLI",
          kind: "cli",
          status: "pending",
          installed: false,
          version: "1.5.30",
          selectedModel: "gemini-3-flash-preview",
          installPath: null,
          detail: "",
        },
        {
          id: "ccswitch",
          title: "CC Switch",
          kind: "desktop",
          status: "ready",
          installed: true,
          version: "4.0.51",
          selectedModel: null,
          installPath: "C:\\Program Files\\CC Switch",
          detail: "本机已安装",
        },
        {
          id: "orca",
          title: "Orca",
          kind: "desktop",
          status: "ready",
          installed: true,
          version: "1.4.299",
          selectedModel: null,
          installPath: "C:\\Users\\demo\\AppData\\Local\\Orca",
          detail: "本机已安装",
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
        if (cmd === "setup_snapshot") {
          return structuredClone(mockState);
        }
        if (cmd === "setup_check_update") {
          return structuredClone(mockState.updateInfo);
        }
        if (cmd === "setup_uninstall_cli") {
          const comp = String(args.component ?? "");
          const row = mockState.rows.find((r) => r.id === comp);
          if (row) {
            row.installed = false;
            row.status = "pending";
            row.detail = "已卸载";
          }
          return structuredClone(mockState);
        }
        throw new Error(`Unexpected Tauri command: ${cmd}`);
      },
    });
  });

  await page.goto("/");

  // 1. 打开后直接看到已安装的 CLI 列表与卸载按钮；Orca / CC Switch 与未安装的 Agy 不在卸载卡片中
  const installedCard = page.locator(".installed-card");
  await expect(installedCard).toBeVisible();
  await expect(installedCard).toContainText("Codex CLI");
  await expect(installedCard).toContainText("Claude Code");
  await expect(installedCard).toContainText("已安装");
  await expect(installedCard).not.toContainText("Orca");
  await expect(installedCard).not.toContainText("CC Switch");
  await expect(installedCard).not.toContainText("Antigravity CLI");

  // 2. 点击卸载弹出二次确认弹窗；点击「取消」不执行卸载
  const codexItem = installedCard.locator(".installed-item", { hasText: "Codex CLI" });
  await codexItem.getByRole("button", { name: "卸载" }).click();
  const dialog = page.getByRole("alertdialog");
  await expect(dialog).toBeVisible();
  await expect(dialog).toContainText("确认卸载 Codex CLI？");
  await dialog.getByRole("button", { name: "取消" }).click();
  await expect(dialog).toHaveCount(0);
  await expect(codexItem).toBeVisible();

  // 3. 再次点击卸载并点击「确认卸载」，仅移除 Codex CLI，Claude Code 保持已安装
  await codexItem.getByRole("button", { name: "卸载" }).click();
  await expect(dialog).toBeVisible();
  await dialog.getByRole("button", { name: "确认卸载" }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByText("已卸载 Codex CLI")).toBeVisible();
  await expect(installedCard).not.toContainText("Codex CLI");
  await expect(installedCard).toContainText("Claude Code");

  // 4. 展开「更多选项」：仅剩余已安装的 Claude Code 有卸载按钮，CC Switch 与 Orca 绝无卸载按钮
  await page.getByRole("button", { name: /更多选项/ }).click();
  const compList = page.locator(".comp-list");
  await expect(
    compList.locator(".comp-item", { hasText: "CC Switch" }).getByRole("button", { name: "卸载" })
  ).toHaveCount(0);
  await expect(
    compList.locator(".comp-item", { hasText: "Orca" }).getByRole("button", { name: "卸载" })
  ).toHaveCount(0);
  await expect(
    compList.locator(".comp-item", { hasText: "Codex CLI" }).getByRole("button", { name: "卸载" })
  ).toHaveCount(0);

  const claudeCompRow = compList.locator(".comp-item", { hasText: "Claude Code" });
  await expect(claudeCompRow).toContainText("已安装");
  await claudeCompRow.getByRole("button", { name: "卸载" }).click();
  await expect(dialog).toContainText("确认卸载 Claude Code？");
  await dialog.getByRole("button", { name: "确认卸载" }).click();

  // 5. 全部 CLI 卸载后，已安装工具卡片自动隐藏
  await expect(installedCard).toHaveCount(0);

  const uninstallComponents = await page.evaluate(() => {
    const raw = Reflect.get(window, "__MOCK_CALLS__");
    if (!Array.isArray(raw)) return [];
    return raw
      .filter(
        (c): c is { cmd: string; args: { component?: string } } =>
          Boolean(c && typeof c === "object" && "cmd" in c && c.cmd === "setup_uninstall_cli")
      )
      .map((c) => c.args?.component);
  });
  expect(uninstallComponents).toEqual(["codex", "claude"]);
});
