import { expect, test } from "@playwright/test";

test("前端完整交互闭环：剪贴板粘贴连接、动态模型规划与未授权跳过、一键离线安装、脱敏反馈上报与恢复原配置", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const mockState = {
      connected: false,
      maskedKey: null as string | null,
      planReady: false,
      authorizedAgentCount: 0,
      target: "windows-x64",
      bundleMode: "offline" as "offline" | "thin",
      installOrca: true,
      stubBundle: false,
      running: false,
      hasFailure: false,
      logFilePath: "C:\\Users\\demo\\AppData\\Roaming\\com.tokenmatrix.setup\\logs\\setup.log",
      startedAt: 0,
      elapsedMs: 0,
      rows: [
        {
          id: "ccswitch",
          title: "CC Switch",
          kind: "desktop",
          status: "pending",
          version: "4.0.51",
          selectedModel: null,
          detail: "等待安装",
        },
        {
          id: "orca",
          title: "Orca",
          kind: "desktop",
          status: "pending",
          version: "1.4.299",
          selectedModel: null,
          detail: "等待安装",
        },
        {
          id: "codex",
          title: "Codex CLI",
          kind: "cli",
          status: "pending",
          version: "0.177.3",
          selectedModel: null,
          detail: "等待连接密钥规划",
        },
        {
          id: "claude",
          title: "Claude Code",
          kind: "cli",
          status: "pending",
          version: "2.1.334",
          selectedModel: null,
          detail: "等待连接密钥规划",
        },
        {
          id: "agy",
          title: "Antigravity CLI",
          kind: "cli",
          status: "pending",
          version: "1.5.23",
          selectedModel: null,
          detail: "等待连接密钥规划",
        },
      ],
      events: ["[12:00:00] Token Matrix 安装助手已启动"],
    };

    const calls: Array<{ cmd: string; args: unknown }> = [];
    let clipboardText = "sk-tm-mock-test-key-123456";

    (window as unknown as Record<string, unknown>).__MOCK_CALLS__ = calls;
    (window as unknown as Record<string, unknown>).__SET_FAILURE__ = () => {
      mockState.hasFailure = true;
      mockState.rows[2].status = "failed";
      mockState.rows[2].detail = "模型验证未通过: 连接超时";
    };

    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {
      transformCallback: () => 1,
      invoke: async (cmd: string, args: Record<string, unknown> = {}) => {
        calls.push({ cmd, args });
        if (cmd === "setup_snapshot") {
          return structuredClone(mockState);
        }
        if (cmd === "setup_set_install_orca") {
          mockState.installOrca = Boolean(args.enabled);
          mockState.rows[1].status = mockState.installOrca ? "pending" : "skipped";
          return structuredClone(mockState);
        }
        if (cmd === "plugin:clipboard-manager|read_text") {
          return clipboardText;
        }
        if (cmd === "plugin:clipboard-manager|write_text") {
          clipboardText = String(args.text ?? "");
          return null;
        }
        if (cmd === "setup_connect_key") {
          mockState.connected = true;
          mockState.maskedKey = "sk-t••••3456";
          mockState.planReady = true;
          mockState.authorizedAgentCount = 2;
          mockState.rows[2].selectedModel = "gpt-5.3-codex";
          mockState.rows[2].detail = "已授权，首选模型 gpt-5.3-codex";
          mockState.rows[3].selectedModel = "claude-sonnet-4-6";
          mockState.rows[3].detail = "已授权，首选模型 claude-sonnet-4-6";
          mockState.rows[4].status = "skipped";
          mockState.rows[4].detail = "当前密钥未授权 Gemini (Antigravity CLI)，自动跳过";
          return structuredClone(mockState);
        }
        if (cmd === "setup_start_install") {
          mockState.elapsedMs = 42300;
          mockState.rows[0].status = "ready";
          mockState.rows[1].status = "ready";
          mockState.rows[2].status = "ready";
          mockState.rows[3].status = "ready";
          mockState.events.push("[12:00:42] 三路并发模型探针与静默配置全部就绪");
          return structuredClone(mockState);
        }
        if (cmd === "setup_restore_configs") {
          mockState.events.push("[12:01:00] 已恢复客户端原始配置备份（共还原 3 项）");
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

  // 1. 一键从剪贴板粘贴 API Key 并连接
  await expect(page.getByText("Token Matrix 安装助手", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "粘贴" }).click();
  await page.getByRole("button", { name: "验证并连接" }).click();

  // 2. 验证已授权 2 个 Agent、旗舰模型标签、未授权自动跳过以及取消/恢复 Orca 勾选
  await expect(page.getByText("已授权激活 2 个编程 Agent")).toBeVisible();
  await expect(page.getByText("gpt-5.3-codex").first()).toBeVisible();
  await expect(page.getByText("claude-sonnet-4-6").first()).toBeVisible();
  await expect(page.getByText("未授权跳过")).toBeVisible();
  const orcaCheckbox = page.getByLabel("安装 Orca 桌面工作台（约 216 MB）");
  await orcaCheckbox.uncheck();
  await expect(orcaCheckbox).not.toBeChecked();
  await orcaCheckbox.check();
  await expect(orcaCheckbox).toBeChecked();

  // 3. 点击一键极速离线安装 -> 全部就绪（含未授权 Skipped 组件也不阻塞打开 Orca）

  await page.getByRole("button", { name: "一键极速离线安装" }).click();
  await expect(page.getByRole("button", { name: "打开 Orca 开始使用" })).toBeVisible();
  await expect(page.getByText("耗时 42.3s")).toBeVisible();

  // 4. 二次确认恢复原有配置
  await page.getByRole("button", { name: "恢复原配置" }).click();
  await page.getByRole("button", { name: "确认恢复原配置" }).click();
  await expect(page.getByText("已恢复客户端原始配置备份（共还原 3 项）")).toBeVisible();

  // 5. 模拟异常态 -> 打开反馈面板自动关联故障组件 -> 上报获取 36 位 UUID 回执
  await page.evaluate(() => {
    (window as unknown as { __SET_FAILURE__: () => void }).__SET_FAILURE__();
  });
  await page.waitForTimeout(2100);
  await page.getByRole("button", { name: "上报诊断反馈" }).click();
  await expect(page.locator("select.feedback-select")).toHaveValue("codex");
  await page.locator("textarea.feedback-textarea").fill("Windows 防火墙环境下探针超时测试");
  await page.getByRole("button", { name: "提交诊断反馈" }).click();
  await expect(page.getByText("550e8400-e29b-41d4-a716-446655440000")).toBeVisible();
  const feedbackCategories = await page.evaluate(() => {
    const w = window as unknown as { __MOCK_CALLS__?: Array<{ cmd: string; args: Record<string, unknown> }> };
    const call = w.__MOCK_CALLS__?.find((c) => c.cmd === "setup_submit_feedback");
    const req = call?.args?.request;
    if (req && typeof req === "object" && "categories" in req && Array.isArray(req.categories)) {
      return req.categories;
    }
    return null;
  });
  expect(feedbackCategories).toEqual(["客户端连接"]);

  await page.getByRole("button", { name: "复制单号" }).click();
  await expect(page.getByRole("button", { name: "已复制" })).toBeVisible();
});
