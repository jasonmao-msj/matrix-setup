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
        if (cmd === "setup_run_ai_repair") {
          return {
            ok: true,
            component: "claude",
            engine: "Codex CLI",
            rounds: 1,
            elapsedMs: 3200,
            summary: "Claude Code 配置清洁度检查及 3/3 个主模型验收全部通过",
            error: null,
          };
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

  // 2. 未开通模型钱包友好提示（无 API 字样）
  await emailInput.fill("nokey@example.com");
  await passwordInput.fill("Pass123456");
  await loginBtn.click();
  await expect(page.getByText(/尚未开通模型钱包/)).toBeVisible();
  await expect(page.getByText(/API/i)).toHaveCount(0);
  await page.locator(".msg-banner .msg-action").click();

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

  // 6. 底栏 AI 修复图标打开弹窗并完成修复闭环
  await page.getByRole("button", { name: "AI 修复" }).click();
  const repairDialog = page.getByRole("dialog");
  await expect(repairDialog).toBeVisible();
  await repairDialog.getByRole("button", { name: "模型列表不对 / 用不了 Opus" }).click();
  await repairDialog.getByRole("button", { name: "开始 AI 修复" }).click();
  await expect(repairDialog).toContainText("修复完成并通过验收");
  await repairDialog.getByRole("button", { name: "关闭", exact: true }).click();
  await expect(repairDialog).toHaveCount(0);

  // 7. 点击状态行丝滑展开高阶详情抽屉：可见探针、安装目录与恢复原配置
  await page.locator(".status-line-btn").click();
  await expect(page.locator(".drawer-shell")).toHaveClass(/open/);
  await expect(page.locator(".glass-sheet")).toContainText("gpt-6.3-astra");
  await expect(page.locator(".glass-sheet")).toContainText("claude-opus-5-5");
  await expect(page.locator(".glass-sheet")).toContainText("C:\\Users\\demo\\AppData\\Local\\TokenMatrix\\bin");

  await page.getByRole("button", { name: "恢复原配置" }).click();
  await page.getByRole("button", { name: "确认恢复" }).click();

  // 8. 底栏日志弹窗与反馈弹窗
  await page.getByRole("button", { name: "运行日志" }).click();
  await expect(page.getByRole("dialog")).toContainText("已恢复客户端原始配置备份");
  await page.getByRole("button", { name: "关闭日志" }).click();

  await page.evaluate(() => {
    const fn = Reflect.get(window, "__SET_FAILURE__");
    if (typeof fn === "function") fn();
  });
  await page.waitForTimeout(2100);
  await page.getByRole("button", { name: "问题反馈" }).click();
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
  expect(audit.websitePaths).toEqual(["home", "/console/center"]);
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
      connected: true,
      accountEmail: "demo@example.com",
      maskedKey: "sk-t••••3456",
      planReady: true,
      authorizedAgentCount: 1,
      target: "windows-x64",
      bundleMode: "thin",
      installOrca: true,
      hasInstalled: false,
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
        if (cmd === "setup_open_update_download") return null;
        if (cmd === "setup_start_install") {
          mockState.hasFailure = true;
          mockState.rows[0].status = "failed";
          mockState.rows[0].detail = "缺少伴随文件";
          return structuredClone(mockState);
        }
        throw new Error(`Unexpected Tauri command: ${cmd}`);
      },
    });
  });

  await page.goto("/");

  const banner = page.locator(".update-banner");
  await expect(banner).toBeVisible();
  await expect(banner).toContainText("发现新版本 v0.4.2");

  await banner.getByRole("button", { name: "下载新版 ↗" }).click();
  await expect(banner).toContainText("已在浏览器开始下载");
  await expect(banner).toContainText("Windows 已保护你的电脑");

  await page.getByRole("button", { name: "暂不升级" }).click();
  await expect(banner).toHaveCount(0);

  await page.getByRole("button", { name: "一键安装" }).click();
  const failTip = page.locator(".failed-upgrade-tip");
  await expect(failTip).toBeVisible();
  await expect(failTip).toContainText("推荐下载 v0.4.2 重新安装以修复问题");
  await failTip.getByRole("button", { name: "下载新版 ↗" }).click();

  const footer = page.locator(".shell-footer");
  await expect(footer).toContainText("v0.4.1");
  await expect(footer).toContainText("有新版 v0.4.2");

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

test("再次打开即识别已就绪 + 自适应 CC Switch 切换器（2 供应商两段开关 & 3+ 供应商下拉）与单工具卸载", async ({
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
          installPath: "C:\\Users\\demo\\AppData\\Local\\TokenMatrix\\bin\\codex.exe",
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
          installPath: "C:\\Users\\demo\\AppData\\Local\\TokenMatrix\\bin\\claude.exe",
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
          installPath: "C:\\Users\\demo\\AppData\\Local\\TokenMatrix\\bin\\agy.exe",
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

  // 2C. Antigravity（1 供应商）：无切换器，仅显示「已安装」与卸载图标
  const agyRow = sheet.locator(".sheet-row", { hasText: "Antigravity CLI" });
  await expect(agyRow).toContainText("已安装");
  await expect(agyRow.locator(".glass-seg")).toHaveCount(0);

  // 2D. CC Switch / Orca 桌面端不提供卸载按钮，仅提供打开图标
  await expect(sheet.getByRole("button", { name: "卸载 Orca" })).toHaveCount(0);
  await expect(sheet.getByRole("button", { name: "卸载 CC Switch" })).toHaveCount(0);
  await expect(sheet.getByRole("button", { name: "打开 CC Switch" })).toBeVisible();

  // 3. 单独卸载 Antigravity CLI -> 二次确认先取消再执行 -> 主界面丝滑变为「一键补全」与「4 / 5」
  await sheet.getByRole("button", { name: "卸载 Antigravity CLI" }).click();
  const dialog = page.getByRole("alertdialog");
  await expect(dialog).toBeVisible();
  await dialog.getByRole("button", { name: "取消" }).click();
  await expect(dialog).toHaveCount(0);

  await sheet.getByRole("button", { name: "卸载 Antigravity CLI" }).click();
  await page.getByRole("alertdialog").getByRole("button", { name: "确认卸载" }).click();
  await expect(page.getByRole("button", { name: "一键补全" })).toBeVisible();
  await expect(page.locator(".status-line-btn")).toContainText("4 / 5");
  await expect(page.locator(".status-line-btn")).toContainText("还差 Antigravity CLI");
});
