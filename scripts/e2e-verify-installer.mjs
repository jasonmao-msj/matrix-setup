import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { spawn, spawnSync } from "node:child_process";
import { createReadStream, createWriteStream, existsSync } from "node:fs";
import { chmod, copyFile, mkdtemp, readFile, rm, stat } from "node:fs/promises";
import { homedir, tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { pipeline } from "node:stream/promises";
import { createGunzip } from "node:zlib";

const FIVE_MINUTES_MS = 5 * 60 * 1000;

function parseArgs(argv) {
  const opts = {
    mode: "offline-bundle-check",
    executable: process.env.DESKTOP_EXECUTABLE || "",
    componentsDir: process.env.TM_THIN_COMPONENTS_DIR || "",
    requireAllAgents: process.env.REQUIRE_ALL_AGENTS === "true",
  };
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--mode" && argv[i + 1]) opts.mode = argv[++i];
    else if (argv[i] === "--executable" && argv[i + 1]) opts.executable = argv[++i];
    else if (argv[i] === "--components-dir" && argv[i + 1]) opts.componentsDir = argv[++i];
    else if (argv[i] === "--require-all-agents") opts.requireAllAgents = true;
  }
  return opts;
}

function hostMatchesBundleTarget(bundleTarget) {
  const hostOs =
    process.platform === "win32"
      ? "windows"
      : process.platform === "darwin"
        ? "macos"
        : "linux";
  const hostArch = process.arch === "arm64" ? "arm64" : "x64";
  return bundleTarget === `${hostOs}-${hostArch}`;
}

function resolveThinTargetDir(componentsDir, bundleTarget) {
  if (!componentsDir) return null;
  const sub = join(componentsDir, bundleTarget);
  if (existsSync(join(sub, "target-components.json"))) return sub;
  if (existsSync(join(componentsDir, "target-components.json"))) return componentsDir;
  return null;
}

async function verifyCliArtifactRunnable(id, comp, rawArtifactPath, scratchDir) {
  const cliEnv = {
    ...process.env,
    DISABLE_AUTOUPDATER: "1",
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
    AGY_CLI_DISABLE_AUTO_UPDATE: "true",
  };
  if (comp.format === "codex_package") {
    const extractDir = join(scratchDir, "codex-pkg");
    await rm(extractDir, { recursive: true, force: true });
    const { mkdir } = await import("node:fs/promises");
    await mkdir(extractDir, { recursive: true });
    const tarExtract = spawnSync("tar", ["-xzf", rawArtifactPath, "-C", extractDir], {
      encoding: "utf8",
      timeout: 30_000,
      stdio: ["ignore", "pipe", "pipe"],
    });
    assert.equal(
      tarExtract.status,
      0,
      `Codex 官方完整包解压失败 (exit=${tarExtract.status}): ${tarExtract.stderr}`
    );
    assert.ok(
      existsSync(join(extractDir, "codex-package.json")),
      "Codex 官方完整包缺少 codex-package.json"
    );
    if (hostMatchesBundleTarget(comp._target || "")) {
      const codexExe = join(
        extractDir,
        "bin",
        process.platform === "win32" ? "codex.exe" : "codex"
      );
      assert.ok(existsSync(codexExe), `Codex 官方完整包缺少可执行文件: ${codexExe}`);
      if (process.platform !== "win32") {
        await chmod(codexExe, 0o755);
      }
      const verRun = spawnSync(codexExe, ["--version"], {
        encoding: "utf8",
        timeout: 60_000,
        env: cliEnv,
        stdio: ["ignore", "pipe", "pipe"],
      });
      assert.equal(
        verRun.status,
        0,
        `Codex 原生二进制无法在当前运行机启动 (--version exit=${verRun.status}): ${verRun.stderr}`
      );
      console.log(`[e2e] Codex 官方完整包结构与原生启动核验通过: ${(verRun.stdout || "").trim()}`);
    } else {
      console.log("[e2e] Codex 官方完整包结构核验通过（跨架构目标跳过本机执行）");
    }
    return;
  }

  if (!hostMatchesBundleTarget(comp._target || "")) {
    return;
  }
  if (process.platform !== "win32") {
    await chmod(rawArtifactPath, 0o755);
  }
  const verRun = spawnSync(rawArtifactPath, ["--version"], {
    encoding: "utf8",
    timeout: 60_000,
    env: cliEnv,
    stdio: ["ignore", "pipe", "pipe"],
  });
  assert.equal(
    verRun.status,
    0,
    `原生 CLI ${id} 无法在当前运行机启动 (--version exit=${verRun.status}): ${verRun.stderr}`
  );
  console.log(`[e2e] CLI 原生可执行性核验通过: ${id} -> ${(verRun.stdout || "").trim()}`);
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

async function verifyBundledTmMedia(bundleDir, bundleTarget) {
  const isWindowsTarget = String(bundleTarget || "").startsWith("windows-");
  const binName = isWindowsTarget ? "tm-media.exe" : "tm-media";
  const binPath = join(bundleDir, "tools", binName);
  assert.ok(existsSync(binPath), `安装包内缺少内置统一媒体 MCP 工具: ${binPath}`);

  const info = await stat(binPath);
  assert.ok(
    info.size > 100 * 1024,
    `内置 tm-media 体积异常偏小 (${info.size} bytes)，疑似未嵌入真实二进制`
  );
  const sha = await sha256File(binPath);
  console.log(
    `[e2e] 已核验内置 tm-media (${(info.size / 1048576).toFixed(1)} MB, sha256=${sha.slice(0, 12)}...)`
  );

  if (hostMatchesBundleTarget(bundleTarget)) {
    let runPath = binPath;
    let scratchDir = "";
    try {
      if (process.platform !== "win32") {
        // Linux DEB 等系统级安装目录（如 /usr/lib/...）归 root 所有，非 root 用户
        // 对原文件 chmod 会触发 EPERM；拷贝至临时目录再赋权可同时验证真实可执行性。
        scratchDir = await mkdtemp(join(tmpdir(), "tm-e2e-tm-media-"));
        runPath = join(scratchDir, binName);
        await copyFile(binPath, runPath);
        await chmod(runPath, 0o755);
      }
      const verRun = spawnSync(runPath, ["--version"], {
        encoding: "utf8",
        timeout: 15_000,
        stdio: ["ignore", "pipe", "pipe"],
      });
      assert.equal(
        verRun.status,
        0,
        `内置 tm-media --version 启动失败 (exit=${verRun.status}): ${verRun.stderr}`
      );
      const out = String(verRun.stdout || "").trim();
      assert.match(out, /^tm-media\s+\d+\.\d+\.\d+/, `tm-media --version 输出异常: ${out}`);
      console.log(`[e2e] 原生启动核验通过 tm-media: ${out}`);
    } finally {
      if (scratchDir) {
        await rm(scratchDir, { recursive: true, force: true });
      }
    }
  }
}

async function verifyEmbeddedOfflineBundle(executablePath, componentsDir = "") {
  assert.ok(executablePath && existsSync(executablePath), `未找到已安装的桌面可执行文件: ${executablePath}`);
  const bundleDir = resolveInstalledBundleDir(executablePath);
  const manifestPath = join(bundleDir, "bundle-manifest.json");
  assert.ok(existsSync(manifestPath), `安装包内缺少离线清单: ${manifestPath}`);

  const manifest = JSON.parse(await readFile(manifestPath, "utf8"));
  assert.equal(manifest.stub, false, "正式安装包严禁携带 --stub 开发占位清单");
  await verifyBundledTmMedia(bundleDir, manifest.target);

  if (manifest.mode === "thin") {
    assert.ok(
      !existsSync(join(bundleDir, "payload")),
      "瘦安装器 (mode=thin) 不应内嵌 payload 大体积二进制目录"
    );
    const thinTargetDir = resolveThinTargetDir(componentsDir, manifest.target);
    if (!thinTargetDir && process.env.CI === "true") {
      assert.fail(
        `CI 验收瘦安装器 (target=${manifest.target}) 时必须通过 --components-dir 或 TM_THIN_COMPONENTS_DIR 提供导出的预压缩组件目录，禁止仅检查 JSON 清单即放行`
      );
    }

    let targetCatalog = null;
    if (thinTargetDir) {
      targetCatalog = JSON.parse(
        await readFile(join(thinTargetDir, "target-components.json"), "utf8")
      );
      assert.equal(
        targetCatalog.target,
        manifest.target,
        "导出组件清单 target 与安装包内嵌 bundle-manifest.json 不一致"
      );
    }

    const scratchDir = thinTargetDir
      ? await mkdtemp(join(tmpdir(), "tm-e2e-thin-verify-"))
      : "";
    try {
      for (const id of ["ccswitch", "orca", "codex", "claude", "agy", "grok"]) {
        const comp = manifest.components[id];
        assert.ok(comp, `瘦安装器清单缺少核心组件: ${id}`);
        assert.match(comp.sha256, /^[0-9a-f]{64}$/, `${id} 缺少有效 SHA-256 校验值`);
        assert.ok(comp.size > 1024 * 1024, `${id} 清单原始体积异常 (${comp.size} bytes)`);
        assert.ok(comp.filename && comp.filename.length > 0, `${id} 缺少目标文件名`);
        console.log(
          `[e2e] 已核验瘦安装器组件清单 ${id.padEnd(9)} v${comp.version} (raw=${(comp.size / 1048576).toFixed(1)} MB, wire=${((comp.compressedSize || comp.size) / 1048576).toFixed(1)} MB, compression=${comp.compression || "none"})`
        );

        if (thinTargetDir && targetCatalog) {
          const exported = targetCatalog.components?.[id];
          assert.ok(exported, `target-components.json 缺少导出组件: ${id}`);
          assert.equal(exported.sha256, comp.sha256, `${id} 导出清单原始 SHA-256 与内嵌清单不一致`);
          const assetPath = join(thinTargetDir, exported.assetName);
          assert.ok(existsSync(assetPath), `缺少导出的预压缩制品文件: ${assetPath}`);

          const wireSha = await sha256File(assetPath);
          assert.equal(
            wireSha,
            exported.compressedSha256,
            `${id} 预压缩包磁盘 SHA-256 与 target-components.json 不一致`
          );

          const rawOutPath = join(scratchDir, comp.filename);
          if ((exported.compression || "none") === "gzip") {
            await pipeline(
              createReadStream(assetPath),
              createGunzip(),
              createWriteStream(rawOutPath)
            );
          } else {
            await copyFile(assetPath, rawOutPath);
          }

          const rawInfo = await stat(rawOutPath);
          assert.equal(
            rawInfo.size,
            comp.size,
            `${id} 解压后原始字节大小 (${rawInfo.size}) 与内嵌清单 (${comp.size}) 不一致`
          );
          const rawSha = await sha256File(rawOutPath);
          assert.equal(
            rawSha,
            comp.sha256,
            `${id} 解压后原始二进制 SHA-256 与内嵌清单不一致`
          );
          console.log(
            `[e2e] 已核验导出预压缩制品 ${id.padEnd(9)} wireSha=${wireSha.slice(0, 12)}... -> rawSha=${rawSha.slice(0, 12)}...`
          );

          if (comp.kind === "cli") {
            await verifyCliArtifactRunnable(
              id,
              { ...comp, _target: manifest.target },
              rawOutPath,
              scratchDir
            );
          }
        }
      }
    } finally {
      if (scratchDir) {
        await rm(scratchDir, { recursive: true, force: true });
      }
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
      const scratchDir = await mkdtemp(join(tmpdir(), "tm-e2e-offline-cli-"));
      try {
        await verifyCliArtifactRunnable(
          id,
          { ...comp, _target: manifest.target },
          artifactPath,
          scratchDir
        );
      } finally {
        await rm(scratchDir, { recursive: true, force: true });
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
    if (
      family === "grok" &&
      tools.some((t) => ["grok build", "grok-build", "grok", "grok cli", "grok-cli", "grok_cli"].includes(t))
    ) {
      expected.add("grok");
    }
  }
  assert.ok(expected.size > 0, "当前测试密钥未授权任何可用编程 Agent");
  return [...expected].sort();
}

function officialCliBinPath(agent) {
  const home = homedir();
  const exeSuffix = process.platform === "win32" ? ".exe" : "";
  if (agent === "grok") {
    return join(home, ".grok", "bin", `grok${exeSuffix}`);
  }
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

  await verifyEmbeddedOfflineBundle(opts.executable, opts.componentsDir);
  const expectedAgents = await queryExpectedAuthorizedAgents(apiKey);
  if (opts.requireAllAgents) {
    assert.deepEqual(
      expectedAgents,
      ["agy", "claude", "codex", "grok"],
      `发布级全量验收要求测试密钥同时授权全部 4 个 Agent，实际仅授权: ${expectedAgents.join(", ")}`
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
      } else if (agent === "grok") {
        assert.ok(
          existsSync(join(home, ".grok", "config.toml")),
          "缺少静默落盘的 ~/.grok/config.toml"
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
  await verifyEmbeddedOfflineBundle(opts.executable, opts.componentsDir);
}
