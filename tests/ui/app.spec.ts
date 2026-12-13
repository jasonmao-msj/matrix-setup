import { expect, test } from "@playwright/test";

test("前端完整交互闭环：精简界面、组件说明提示、安装目录展示、默认折叠日志与问题反馈", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const mockState = {
      connected: false,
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
          selectedModel: null,
          installPath: null as string | null,
          detail: "连接密钥后自动配置",
        },
        {
          id: "claude",
          title: "Claude Code",
          kind: "cli",
          status: "pending",
          version: "2.1.334",
          selectedModel: null,
          installPath: null as string | null,
          detail: "连接密钥后自动配置",
        },
        {
          id: "agy",
          title: "Antigravity CLI",
          kind: "cli",
          status: "pending",
          version: "1.5.23",
          selectedModel: null,
          installPath: null as string | null,
          detail: "连接密钥后自动配置",
        },
        {
          id: "ccswitch",
          title: "CC Switch",
          kind: "desktop",
          status: "pending",
          version: "4.0.51",
          selectedModel: null,
          installPath: null as string | null,
          detail: "准备就绪",
        },
        {
          id: "orca",
          title: "Orca",
          kind: "desktop",
          status: "pending",
          version: "1.4.299",
          selectedModel: null,
          installPath: null as string | null,
          detail: "准备就绪",
        },
      ],
      events: ["[12:00:00] Token Matrix 安装助手已启动"],
    };

    const calls: Array<{ cmd: string; args: unknown }> = [];
    let clipboardText = "sk-tm-mock-test-key-123456";

    (window as unknown as Record<string, unknown>).__MOCK_CALLS__ = calls;
    (window as unknown as Record<string, unknown>).__SET_FAILURE__ = () => {
      mockState.hasFailure = true;
      mockState.rows[0].status = "failed";
      mockState.rows[0].detail = "安装已完成，连接检查未通过（可展开日志或提交反馈）";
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
          mockState.rows[4].status = mockState.installOrca ? "pending" : "skipped";
          mockState.rows[4].detail = mockState.installOrca ? "准备就绪" : "已跳过安装";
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
          mockState.rows[0].selectedModel = "gpt-5.3-codex";
          mockState.rows[0].detail = "已开通（5 个可用模型）";
          mockState.rows[1].selectedModel = "claude-sonnet-4-6";
          mockState.rows[1].detail = "已开通（4 个可用模型）";
          mockState.rows[2].status = "skipped";
          mockState.rows[2].detail = "当前密钥未包含，已跳过";
          return structuredClone(mockState);
        }
        if (cmd === "setup_start_install") {
          mockState.startedAt = 1000;
          mockState.elapsedMs = 42300;
          mockState.rows[0].status = "ready";
          mockState.rows[0].detail = "已完成，可直接使用";
          mockState.rows[1].status = "ready";
          mockState.rows[1].detail = "已完成，可直接使用";
          mockState.rows[3].status = "ready";
          mockState.rows[3].detail = "安装完成";
          mockState.rows[3].installPath = "C:\\Users\\demo\\AppData\\Local\\CC Switch";
          mockState.rows[4].status = "ready";
          mockState.rows[4].detail = "安装完成";
          mockState.rows[4].installPath = "C:\\Users\\demo\\AppData\\Local\\Programs\\Orca";
          mockState.events.push("[12:00:42] 安装与连接检查全部完成");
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

  // 1. 主界面精简无晦涩技术词，显示「工作组件」与安装目录，日志默认收起
  await expect(page.getByText("Token Matrix 安装助手", { exact: true })).toBeVisible();
  await expect(page.getByText("工作组件", { exact: true })).toBeVisible();
  await expect(page.getByText("C:\\Users\\demo\\AppData\\Local\\TokenMatrix\\bin")).toBeVisible();
  await expect(page.locator(".log-box")).toBeHidden();

  // 2. 组件 hover 显示通俗官方说明提示
  const codexTrigger = page.locator(".comp-tip-wrap", { hasText: "Codex CLI" });
  await codexTrigger.hover();
  await expect(codexTrigger.locator(".comp-tooltip")).toContainText("OpenAI 官方编程助手工具");

  // 3. 一键粘贴并连接密钥
  await page.getByRole("button", { name: "粘贴" }).click();
  await page.getByRole("button", { name: "连接" }).click();
  await expect(page.getByText("已开通 2 个编程助手")).toBeVisible();
  await expect(page.getByText("gpt-5.3-codex").first()).toBeVisible();
  await expect(page.getByText("claude-sonnet-4-6").first()).toBeVisible();
  await expect(page.getByText("未开通")).toBeVisible();

  // 4. 取消/恢复 Orca 安装勾选
  const orcaCheckbox = page.getByLabel("同时安装 Orca");
  await orcaCheckbox.uncheck();
  await expect(orcaCheckbox).not.toBeChecked();
  await orcaCheckbox.check();
  await expect(orcaCheckbox).toBeChecked();

  // 5. 一键安装 -> 展示进度与用时，可打开 Orca
  await page.getByRole("button", { name: "一键安装" }).click();
  await expect(page.getByRole("button", { name: "打开 Orca" })).toBeVisible();
  await expect(page.getByText("全部完成 · 用时 42.3s")).toBeVisible();

  // 6. 二次点击展开详细信息与日志
  await page.getByRole("button", { name: /查看详细信息与日志/ }).click();
  await expect(page.locator(".log-box")).toBeVisible();
  await expect(page.getByText("安装与连接检查全部完成")).toBeVisible();

  // 7. 二次确认恢复原有配置
  await page.getByRole("button", { name: "恢复原配置" }).click();
  await page.getByRole("button", { name: "确认恢复原配置" }).click();
  await expect(page.getByText("已恢复客户端原始配置备份（共还原 3 项）")).toBeVisible();

  // 8. 模拟连接检查异常 -> 上报问题 -> 自动带出服务端认可的中文分类「客户端连接」
  await page.evaluate(() => {
    (window as unknown as { __SET_FAILURE__: () => void }).__SET_FAILURE__();
  });
  await page.waitForTimeout(2100);
  await page.getByRole("button", { name: "上报问题" }).click();
  await expect(page.locator("select.feedback-select")).toHaveValue("codex");
  await page.locator("textarea.feedback-textarea").fill("Windows 防火墙环境下连接超时测试");
  await page.getByRole("button", { name: "提交反馈" }).click();
  await expect(page.getByText("550e8400-e29b-41d4-a716-446655440000")).toBeVisible();

  const feedbackCategories = await page.evaluate(() => {
    const w = window as unknown as {
      __MOCK_CALLS__?: Array<{ cmd: string; args: Record<string, unknown> }>;
    };
    const call = w.__MOCK_CALLS__?.find((c) => c.cmd === "setup_submit_feedback");
    const req = call?.args?.request;
    if (req && typeof req === "object" && "categories" in req && Array.isArray(req.categories)) {
      return req.categories;
    }
    return null;
  });
  expect(feedbackCategories).toEqual(["客户端连接"]);
  await page.getByRole("button", { name: "复制编号" }).click();
  await expect(page.getByRole("button", { name: "已复制" })).toBeVisible();
});
