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
          version: "0.177.3",
          selectedModel: null as string | null,
          installPath: null as string | null,
          detail: "",
        },
        {
          id: "claude",
          title: "Claude Code",
          kind: "cli",
          status: "pending",
          version: "2.1.334",
          selectedModel: null as string | null,
          installPath: null as string | null,
          detail: "",
        },
        {
          id: "agy",
          title: "Antigravity CLI",
          kind: "cli",
          status: "pending",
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
        if (cmd === "setup_set_install_orca") {
          mockState.installOrca = Boolean(args.enabled);
          mockState.rows[4].status = mockState.installOrca ? "pending" : "skipped";
          return structuredClone(mockState);
        }
        if (cmd === "plugin:clipboard-manager|write_text") {
          clipboardText = String(args.text ?? "");
          return clipboardText;
        }
        if (cmd === "setup_start_install") {
          mockState.running = false;
          mockState.startedAt = 1000;
          mockState.elapsedMs = 38500;
          mockState.rows[0].status = "ready";
          mockState.rows[1].status = "ready";
          mockState.rows[3].status = "ready";
          mockState.rows[4].status = "ready";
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
        if (cmd === "setup_open_app") {
          return null;
        }
        throw new Error(`Unexpected Tauri command: ${cmd}`);
      },
    };
  });

  await page.goto("/");

  // 1. 登录页纯净单焦点：无冗余导入条、无组件表、微信绿主色与首开高亮
  await expect(page.getByRole("heading", { name: "登录账号" })).toBeVisible();
  await expect(page.getByText(/一键导入/)).toHaveCount(0);
  await expect(page.locator(".comp-list")).toHaveCount(0);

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

  // 4. 安装主视口极致干净：默认隐藏全部技术组件名、版本号、模型 ID、含 Orca 开关
  await expect(page.getByRole("heading", { name: "准备就绪" })).toBeVisible();
  await expect(page.getByText("2fa@example.com")).toBeVisible();
  await expect(page.getByText("Codex CLI")).toHaveCount(0);
  await expect(page.getByText("gpt-5.3-codex")).toHaveCount(0);
  await expect(page.getByText("v0.177.3")).toHaveCount(0);
  await expect(page.getByLabel("含 Orca")).toHaveCount(0);

  const installBtn = page.getByRole("button", { name: "一键安装" });
  await expect(installBtn).toHaveClass(/guide-cta/);

  // 5. 一键安装完成后：单一高亮「打开 Orca」主按钮，不堆砌 CC Switch / 重新检查
  await installBtn.click();
  await expect(page.getByRole("heading", { name: "安装完成" })).toBeVisible();
  const openOrcaBtn = page.getByRole("button", { name: "打开 Orca" });
  await expect(openOrcaBtn).toBeVisible();
  await expect(openOrcaBtn).toHaveClass(/guide-cta/);
  await expect(page.getByRole("button", { name: "打开 CC Switch" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "重新检查" })).toHaveCount(0);

  await openOrcaBtn.click();
  await expect(openOrcaBtn).not.toHaveClass(/guide-cta/);

  // 6. 展开底部「更多选项」后，专业明细、Orca 开关、CC Switch、安装目录、恢复原配置、日志全部可用
  await page.getByRole("button", { name: /更多选项/ }).click();
  await expect(page.getByText("gpt-5.3-codex")).toBeVisible();
  await expect(page.getByText("claude-sonnet-4-6")).toBeVisible();
  await expect(page.getByText("未开通")).toBeVisible();
  await expect(page.getByText("C:\\Users\\demo\\AppData\\Local\\TokenMatrix\\bin")).toBeVisible();
  await expect(page.getByRole("button", { name: "打开 CC Switch" })).toBeVisible();
  await expect(page.getByRole("button", { name: "重新检查" })).toBeVisible();

  const orcaCheckbox = page.getByLabel("含 Orca");
  await orcaCheckbox.uncheck();
  await expect(orcaCheckbox).not.toBeChecked();
  await orcaCheckbox.check();
  await expect(orcaCheckbox).toBeChecked();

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
