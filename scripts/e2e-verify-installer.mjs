import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { spawn, spawnSync } from "node:child_process";
import { createReadStream, existsSync } from "node:fs";
import { mkdtemp, readFile, rm, stat } from "node:fs/promises";
import { homedir, tmpdir } from "node:os";
import { dirname, join } from "node:path";

const FIVE_MINUTES_MS = 5 * 60 * 1000;

function parseArgs(argv) {
  const opts = {
    mode: "offline-bundle-check",
    executable: process.env.DESKTOP_EXECUTABLE || "",
    requireAllAgents: process.env.REQUIRE_ALL_AGENTS === "true",
  };
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--mode" && argv[i + 1]) opts.mode = argv[++i];
    else if (argv[i] === "--executable" && argv[i + 1]) opts.executable = argv[++i];
    else if (argv[i] === "--require-all-agents") opts.requireAllAgents = true;
  }
  return opts;
}

async function sha256File(filePath) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(filePath)) {
    hash.update(chunk);
  }
  return hash.digest("hex");
}

function resolveInstalledBundleDir(executablePath) {
  if (process.platform === "darwin") {
    // .../Token Matrix.app/Contents/MacOS/matrix-setup -> .../Contents/Resources/bundle
    return join(dirname(executablePath), "..", "Resources", "bundle");
  }
  // Windows NSIS & Linux DEB (/usr/lib/Token Matrix/bundle)
  const candidates = [
    join(dirname(executablePath), "resources", "bundle"),
    join(dirname(executablePath), "bundle"),
    "/usr/lib/Token Matrix/bundle",
    "/usr/lib/Token Matrix/resources/bundle",
    "/usr/lib/token-matrix/bundle",
    "/usr/lib/token-matrix/resources/bundle",
    "/usr/lib/matrix-setup/bundle",
    "/usr/lib/matrix-setup/resources/bundle",
  ];
  for (const c of candidates) {
    if (existsSync(join(c, "bundle-manifest.json"))) return c;
  }
  return candidates[0];
}

async function verifyEmbeddedOfflineBundle(executablePath) {
  assert.ok(executablePath && existsSync(executablePath), `未找到已安装的桌面可执行文件: ${executablePath}`);
  const bundleDir = resolveInstalledBundleDir(executablePath);
  const manifestPath = join(bundleDir, "bundle-manifest.json");
  assert.ok(existsSync(manifestPath), `安装包内缺少离线清单: ${manifestPath}`);

  const manifest = JSON.parse(await readFile(manifestPath, "utf8"));
  assert.equal(manifest.stub, false, "正式安装包严禁携带 --stub 开发占位清单");

  if (manifest.mode === "thin") {
    assert.ok(
      !existsSync(join(bundleDir, "payload")),
      "瘦安装器 (mode=thin) 不应内嵌 payload 大体积二进制目录"
    );
    for (const id of ["ccswitch", "orca", "codex", "claude", "agy"]) {
      const comp = manifest.components[id];
      assert.ok(comp, `瘦安装器清单缺少核心组件: ${id}`);
      assert.match(comp.sha256, /^[0-9a-f]{64}$/, `${id} 缺少有效 SHA-256 校验值`);
      assert.ok(comp.size > 1024 * 1024, `${id} 清单原始体积异常 (${comp.size} bytes)`);
      assert.ok(comp.filename && comp.filename.length > 0, `${id} 缺少目标文件名`);
      console.log(
        `[e2e] 已核验瘦安装器组件清单 ${id.padEnd(9)} v${comp.version} (raw=${(comp.size / 1048576).toFixed(1)} MB, wire=${((comp.compressedSize || comp.size) / 1048576).toFixed(1)} MB, compression=${comp.compression || "none"})`
      );
    }
    return;
  }

  for (const id of ["ccswitch", "orca", "codex", "claude", "agy"]) {
    const comp = manifest.components[id];
    assert.ok(comp, `离线清单缺少核心组件: ${id}`);
    const artifactPath = join(bundleDir, comp.relativePath);
    assert.ok(existsSync(artifactPath), `安装包内缺少离线原生制品: ${artifactPath}`);

    const info = await stat(artifactPath);
    assert.ok(
      info.size > 1024 * 1024,
      `离线制品 ${id} 体积异常偏小 (${info.size} bytes)，疑似未嵌入真实二进制`
    );

    const actualSha = await sha256File(artifactPath);
    assert.equal(
      actualSha,
      comp.sha256,
      `安装包内 ${id} 磁盘 SHA-256 与清单不一致`
    );
    console.log(
      `[e2e] 已核验内嵌离线制品 ${id.padEnd(9)} v${comp.version} (${(info.size / 1024 / 1024).toFixed(1)} MB, sha256=${actualSha.slice(0, 12)}...)`
    );

    if (comp.kind === "cli") {
      if (comp.format === "codex_package") {
        const tarList = spawnSync("tar", ["-tzf", artifactPath], {
          encoding: "utf8",
          timeout: 20_000,
          stdio: ["ignore", "pipe", "pipe"],
        });
        assert.equal(
          tarList.status,
          0,
          `内嵌 Codex 官方完整包解压列举失败 (exit=${tarList.status}): ${tarList.stderr}`
        );
        const members = (tarList.stdout || "").split(/\r?\n/);
        assert.ok(
          members.some((m) => m === "codex-package.json" || m.endsWith("/codex-package.json")),
          "内嵌 Codex 官方完整包缺少 codex-package.json"
        );
        console.log(`[e2e] 内嵌 Codex 官方完整包结构核验通过 (${members.length} 个条目)`);
      } else {
        const verRun = spawnSync(artifactPath, ["--version"], {
          encoding: "utf8",
          timeout: 20_000,
          stdio: ["ignore", "pipe", "pipe"],
        });
        assert.equal(
          verRun.status,
          0,
          `内嵌原生 CLI ${id} 无法在当前运行机启动 (--version exit=${verRun.status}): ${verRun.stderr}`
        );
        console.log(`[e2e] 内嵌 CLI 原生可执行性核验通过: ${id} -> ${(verRun.stdout || "").trim()}`);
      }
    }
  }
}

const SPECIALIZED_RE =
  /(?:^|[-_/])(embed|embedding|embeddings|rerank|reranker|moderation|ocr|tts|asr|whisper|transcribe|transcription|speech|audio|voice|realtime|image|images|imagen|dall-e|flux|sdxl|stable-diffusion|video|veo|sora)(?:$|[-_/0-9])/i;

async function queryExpectedAuthorizedAgents(apiKey) {
  const res = await fetch("https://token-matrix.com/v1/models", {
    headers: { Authorization: `Bearer ${apiKey}` },
    redirect: "error",
  });
  assert.equal(res.status, 200, `前置核验线上 /v1/models 失败: HTTP ${res.status}`);
  const doc = await res.json();
  assert.ok(Array.isArray(doc?.data), "/v1/models 响应缺少 data 数组");

  const expected = new Set();
  for (const item of doc.data) {
    const id = String(item?.model || item?.id || "").trim();
    const family = String(item?.family || "").trim().toLowerCase();
    const tools = Array.isArray(item?.tools)
      ? item.tools.map((t) => String(t).trim().toLowerCase())
      : [];
    if (!id || !family || SPECIALIZED_RE.test(id.toLowerCase())) continue;
    if (family === "gpt" && tools.includes("codex")) expected.add("codex");
    if (family === "claude" && tools.includes("claude code")) expected.add("claude");
    if (family === "gemini" && tools.includes("antigravity cli")) expected.add("agy");
  }
  assert.ok(expected.size > 0, "当前测试密钥未授权任何可用编程 Agent");
  return [...expected].sort();
}

function officialCliBinPath(agent) {
  const home = homedir();
  const exeSuffix = process.platform === "win32" ? ".exe" : "";
  if (process.platform === "win32" && agent === "codex") {
    const localAppData = process.env.LOCALAPPDATA || join(home, "AppData", "Local");
    return join(localAppData, "Programs", "OpenAI", "Codex", "bin", `codex${exeSuffix}`);
  }
  return join(home, ".local", "bin", `${agent}${exeSuffix}`);
}

function verifyDesktopInstalledOnDisk() {
  if (process.platform === "win32") {
    const localAppData = process.env.LOCALAPPDATA || join(homedir(), "AppData", "Local");
    const progFiles = process.env.ProgramFiles || "C:\\Program Files";
    const orcaCandidates = [
      join(localAppData, "Programs", "Orca", "Orca.exe"),
      join(localAppData, "Programs", "orca", "Orca.exe"),
      join(progFiles, "Orca", "Orca.exe"),
    ];
    const ccCandidates = [
      join(localAppData, "Programs", "CC Switch", "cc-switch.exe"),
      join(localAppData, "Programs", "cc-switch", "cc-switch.exe"),
      join(progFiles, "CC Switch", "cc-switch.exe"),
    ];
    assert.ok(
      orcaCandidates.some((p) => existsSync(p)),
      `未在 Windows 标准安装目录检测到静默部署后的 Orca.exe`
    );
    assert.ok(
      ccCandidates.some((p) => existsSync(p)),
      `未在 Windows 标准安装目录检测到静默部署后的 cc-switch.exe`
    );

    const regOut = spawnSync("reg.exe", ["query", "HKCU\\Environment", "/v", "Path"], {
      encoding: "utf8",
    });
    assert.equal(regOut.status, 0, "读取 HKCU\\Environment\\Path 注册表项失败");
    const regPathLower = regOut.stdout.toLowerCase();
    assert.ok(
      regPathLower.includes("programs\\openai\\codex\\bin") || regPathLower.includes(".local\\bin"),
      "用户持久注册表 PATH 未包含官方标准 CLI 目录（Programs\\OpenAI\\Codex\\bin 或 .local\\bin）"
    );
    assert.ok(
      !regPathLower.includes("tokenmatrix\\bin"),
      "用户持久注册表 PATH 仍残留旧版私有 TokenMatrix\\bin 目录"
    );
  } else if (process.platform === "darwin") {
    const home = homedir();
    assert.ok(
      existsSync("/Applications/Orca.app") || existsSync(join(home, "Applications/Orca.app")),
      "未在 macOS Applications 目录检测到静默部署后的 Orca.app"
    );
    assert.ok(
      existsSync("/Applications/CC Switch.app") ||
        existsSync(join(home, "Applications/CC Switch.app")),
      "未在 macOS Applications 目录检测到静默部署后的 CC Switch.app"
    );
  } else if (process.platform === "linux") {
    const appsDir = join(homedir(), ".local", "share", "token-matrix", "apps");
    assert.ok(
      existsSync(join(appsDir, "orca.AppImage")),
      "未在 Linux 用户应用目录检测到静默部署后的 orca.AppImage"
    );
    assert.ok(
      existsSync(join(appsDir, "ccswitch.AppImage")),
      "未在 Linux 用户应用目录检测到静默部署后的 ccswitch.AppImage"
    );
  }
}

async function runLiveAcceptance(opts) {
  if (process.env.RUNNER_ENVIRONMENT !== "github-hosted" && process.env.ALLOW_LOCAL_LIVE_E2E !== "1") {
    throw new Error("线上真实安装验收仅允许在一次性 GitHub 托管运行机上执行");
  }
  const apiKey = (process.env.TOKEN_MATRIX_E2E_KEY || "").trim();
  delete process.env.TOKEN_MATRIX_E2E_KEY;
  assert.ok(apiKey.length >= 8, "缺少 TOKEN_MATRIX_E2E_KEY 测试密钥");

  await verifyEmbeddedOfflineBundle(opts.executable);
  const expectedAgents = await queryExpectedAuthorizedAgents(apiKey);
  if (opts.requireAllAgents) {
    assert.deepEqual(
      expectedAgents,
      ["agy", "claude", "codex"],
      `发布级全量验收要求测试密钥同时授权全部 3 个 Agent，实际仅授权: ${expectedAgents.join(", ")}`
    );
  }

  const workDir = await mkdtemp(join(tmpdir(), "tm-e2e-live-"));
  const resultPath = join(workDir, "autorun-result.json");
  const startTime = Date.now();

  try {
    console.log("[e2e] 正在拉起已安装的 Token Matrix 桌面助手执行全自动零弹窗离线安装与三路并发探针...");
    const child = spawn(opts.executable, [], {
      cwd: workDir,
      env: {
        ...process.env,
        MATRIX_SETUP_AUTORUN_RESULT: resultPath,
        MATRIX_SETUP_E2E_KEY_STDIN: "1",
      },
      stdio: ["pipe", "ignore", "pipe"],
    });

    child.stdin.write(`${apiKey}\n`);
    child.stdin.end();

    let stderrTail = "";
    child.stderr.on("data", (chunk) => {
      stderrTail = (stderrTail + chunk.toString("utf8")).slice(-4000);
    });

    const deadline = startTime + FIVE_MINUTES_MS;
    while (!existsSync(resultPath)) {
      if (Date.now() >= deadline) {
        child.kill("SIGKILL");
        throw new Error(`端到端安装与三路并发探针超过 5 分钟红线 (>= 300s)！`);
      }
      if (child.exitCode !== null && !existsSync(resultPath)) {
        throw new Error(`桌面进程提前退出 (code=${child.exitCode}) 且未产出验收报告: ${stderrTail}`);
      }
      await new Promise((r) => setTimeout(r, 500));
    }

    const wallElapsedMs = Date.now() - startTime;
    try {
      child.kill();
    } catch {
      // 进程已自行退出
    }

    const report = JSON.parse(await readFile(resultPath, "utf8"));
    console.log(
      `[e2e] 收到桌面端验收报告: ready=${report.ready}, wallElapsed=${(wallElapsedMs / 1000).toFixed(1)}s, internalElapsed=${(report.elapsedMs / 1000).toFixed(1)}s`
    );

    if (!report.ready) {
      throw new Error(
        `端到端验收未全部就绪: error=${report.error || "none"}, rows=${JSON.stringify(report.rows)}`
      );
    }

    assert.equal(report.stubBundle, false, "验收报告显示使用了 stub 离线包");
    assert.ok(
      wallElapsedMs < FIVE_MINUTES_MS && report.elapsedMs < FIVE_MINUTES_MS,
      `总耗时超出 5 分钟目标: wall=${wallElapsedMs}ms, internal=${report.elapsedMs}ms`
    );
    assert.deepEqual(
      [...report.authorizedAgents].sort(),
      expectedAgents,
      "实际激活的 Agent 集合与网关授权列表不一致"
    );

    // 独立核验官方标准目录中的 CLI、桌面工作台与静默落盘的客户端 Live 配置
    const home = homedir();
    for (const agent of expectedAgents) {
      const cliBin = officialCliBinPath(agent);
      assert.ok(existsSync(cliBin), `官方标准目录未找到已安装的 ${cliBin}`);
      const ver = spawnSync(cliBin, ["--version"], { encoding: "utf8", timeout: 15_000 });
      assert.equal(ver.status, 0, `已安装的 ${agent} 执行 --version 失败`);

      if (agent === "codex") {
        assert.ok(existsSync(join(home, ".codex", "config.toml")), "缺少静默落盘的 ~/.codex/config.toml");
        assert.ok(
          existsSync(join(home, ".codex", "packages", "standalone", "current", "codex-package.json")),
          "缺少官方 Codex Standalone 完整包元数据 ~/.codex/packages/standalone/current/codex-package.json"
        );
      } else if (agent === "claude") {
        assert.ok(existsSync(join(home, ".claude", "settings.json")), "缺少静默落盘的 ~/.claude/settings.json");
      } else if (agent === "agy") {
        assert.ok(
          existsSync(join(home, ".gemini", "config", "config.json")),
          "缺少静默落盘的 ~/.gemini/config/config.json"
        );
      }
    }

    verifyDesktopInstalledOnDisk();

    // 独立核验本地 logs/setup.log 落盘且严格零明文密钥泄露
    assert.ok(report.logFilePath && existsSync(report.logFilePath), "未生成本地 logs/setup.log 诊断日志");
    const logContent = await readFile(report.logFilePath, "utf8");
    assert.ok(logContent.length > 0, "本地 logs/setup.log 内容为空");
    assert.ok(!logContent.includes(apiKey), "安全红线触发：logs/setup.log 中发现未脱敏的 API Key！");

    console.log(
      `[e2e] 全链路验收通过！耗时 ${(wallElapsedMs / 1000).toFixed(1)}s (< 300s)，已核验 CC Switch、Orca 及授权 Agent: ${expectedAgents.join(", ")}`
    );
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
}

const opts = parseArgs(process.argv.slice(2));
if (opts.mode === "live") {
  await runLiveAcceptance(opts);
} else {
  await verifyEmbeddedOfflineBundle(opts.executable);
}
