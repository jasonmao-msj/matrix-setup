import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  buildSignToolArgs,
  buildVerifyArgs,
  redactSecret,
  resolveSiblingLangDll,
  signAndVerifyFile,
  signTargetWithCompanionPlugins,
} from "../scripts/windows-sign.mjs";

const root = fileURLToPath(new URL("../", import.meta.url));
const tauriDir = join(root, "src-tauri");

const REQUIRED_TAURI_NSIS_LANG_STRINGS = [
  "addOrReinstall",
  "alreadyInstalled",
  "alreadyInstalledLong",
  "appRunning",
  "noPermissionToCloseApp",
  "appRunningOkKill",
  "chooseMaintenanceOption",
  "chooseHowToInstall",
  "createDesktop",
  "dontUninstall",
  "dontUninstallDowngrade",
  "failedToKillApp",
  "installingWebview2",
  "newerVersionInstalled",
  "older",
  "olderOrUnknownVersionInstalled",
  "silentDowngrades",
  "unableToUninstall",
  "uninstallApp",
  "uninstallBeforeInstalling",
  "unknown",
  "webview2AbortError",
  "webview2DownloadError",
  "webview2DownloadSuccess",
  "webview2Downloading",
  "webview2InstallError",
  "webview2InstallSuccess",
  "deleteAppData",
];

function parseLangStrings(content: string, langMacro: string): Map<string, string> {
  const map = new Map<string, string>();
  const re = new RegExp(`^LangString\\s+(\\S+)\\s+\\$\\{${langMacro}\\}\\s+"([^"]*)"\\s*$`, "gm");
  for (const match of content.matchAll(re)) {
    map.set(match[1], match[2]);
  }
  return map;
}

test("tauri.conf.json 启用 NSIS 中英双语、防呆 Hook 且不硬编码 signCommand", async () => {
  const conf = JSON.parse(await readFile(join(tauriDir, "tauri.conf.json"), "utf8"));
  const win = conf.bundle?.windows;
  assert.ok(win, "bundle.windows 缺失");
  assert.equal(win.signCommand, undefined, "tauri.conf.json 不应硬编码 signCommand 以免影响无证书本地/PR构建");

  const nsis = win.nsis;
  assert.deepEqual(nsis.languages, ["SimpChinese", "English"]);
  assert.equal(nsis.installerHooks, "nsis/hooks.nsh");
  assert.ok(existsSync(join(tauriDir, nsis.installerHooks)), "installerHooks 文件不存在");

  for (const lang of nsis.languages) {
    const relPath = nsis.customLanguageFiles?.[lang];
    assert.ok(relPath, `缺少 customLanguageFiles.${lang}`);
    assert.ok(existsSync(join(tauriDir, relPath)), `语言文件不存在: ${relPath}`);
  }
});

test("NSIS 中英语言文件覆盖全部 28 个 Tauri 2.13 LangString 且保留关键占位符与覆盖安装引导", async () => {
  const checks = [
    {
      relPath: "nsis/languages/SimpChinese.nsh",
      macro: "LANG_SIMPCHINESE",
      expectDontUninstall: "直接覆盖安装",
      expectUnableHint: "直接覆盖安装",
    },
    {
      relPath: "nsis/languages/English.nsh",
      macro: "LANG_ENGLISH",
      expectDontUninstall: "Do not uninstall",
      expectUnableHint: "Do not uninstall",
    },
  ];

  for (const c of checks) {
    const raw = await readFile(join(tauriDir, c.relPath), "utf8");
    const entries = parseLangStrings(raw, c.macro);
    for (const key of REQUIRED_TAURI_NSIS_LANG_STRINGS) {
      assert.ok(entries.has(key), `${c.relPath} 缺少 LangString: ${key}`);
    }
    assert.match(entries.get("olderOrUnknownVersionInstalled") ?? "", /\$ExistingVersionKind/);
    assert.match(entries.get("webview2DownloadError") ?? "", /\$Webview2DownloadResult/);
    assert.match(entries.get("webview2InstallError") ?? "", /\$Webview2InstallExitCode/);
    assert.match(entries.get("appRunningOkKill") ?? "", /\{\{product_name\}\}/);
    assert.match(entries.get("noPermissionToCloseApp") ?? "", /\{\{product_name\}\}/);
    assert.ok(
      (entries.get("dontUninstall") ?? "").includes(c.expectDontUninstall),
      `${c.relPath} dontUninstall 文案缺少预期说明`,
    );
    assert.ok(
      (entries.get("unableToUninstall") ?? "").includes(c.expectUnableHint),
      `${c.relPath} unableToUninstall 应引导用户改选覆盖安装`,
    );
  }
});

test("NSIS hooks.nsh 仅在残留主程序时执行有界重试、保护寄存器，并支持静默在线升级后降权自拉起", async () => {
  const hook = await readFile(join(tauriDir, "nsis/hooks.nsh"), "utf8");
  assert.match(hook, /!macro NSIS_HOOK_POSTUNINSTALL/);
  assert.match(hook, /!macro NSIS_HOOK_POSTINSTALL/);
  assert.match(hook, /!macroend/);
  assert.match(hook, /Push \$R9/);
  assert.match(hook, /Pop \$R9/);
  assert.match(hook, /\$\{FileExists\}\s+"\$INSTDIR\\\$\{MAINBINARYNAME\}\.exe"/);
  assert.match(hook, /Delete\s+"\$INSTDIR\\\$\{MAINBINARYNAME\}\.exe"/);
  assert.match(hook, /IfSilent\s+0\s+_tm_skip_auto_relaunch/);
  assert.match(hook, /com\.tokenmatrix\.setup\\updates\\relaunch\.flag/);
  assert.match(hook, /Exec\s+'"\$WINDIR\\explorer\.exe"\s+"\$INSTDIR\\\$\{MAINBINARYNAME\}\.exe"'/);
});

test("windows-sign.mjs 构造 signtool 参数、重试瞬态失败、补签 LangDLL 且不泄露密码", async () => {
  const secret = "s3cr3t-pfx-pass!";
  assert.deepEqual(
    buildSignToolArgs({
      targetPath: "C:\\tmp\\app.exe",
      pfxPath: "C:\\tmp\\cert.pfx",
      pfxPwd: secret,
    }),
    [
      "sign",
      "/f",
      "C:\\tmp\\cert.pfx",
      "/p",
      secret,
      "/fd",
      "SHA256",
      "/tr",
      "http://timestamp.digicert.com",
      "/td",
      "SHA256",
      "C:\\tmp\\app.exe",
    ],
  );
  assert.ok(
    !buildSignToolArgs({ targetPath: "a.exe", pfxPath: "c.pfx", pfxPwd: "" }).includes("/p"),
    "无密码 PFX 不应传 /p",
  );
  assert.deepEqual(buildVerifyArgs("a.exe", { verbose: true }), ["verify", "/pa", "/v", "a.exe"]);
  assert.equal(redactSecret(`err /p ${secret} failed`, secret), "err /p *** failed");

  const dir = await mkdtemp(join(tmpdir(), "tm-win-sign-"));
  try {
    const pfxPath = join(dir, "cert.pfx");
    const nsisdlPath = join(dir, "NSISdl.dll");
    const langDllPath = join(dir, "LangDLL.dll");
    await writeFile(pfxPath, "dummy-pfx");
    await writeFile(nsisdlPath, "dummy-dll");
    await writeFile(langDllPath, "dummy-lang-dll");

    assert.equal(resolveSiblingLangDll(nsisdlPath), langDllPath);
    assert.equal(resolveSiblingLangDll(langDllPath), null);

    // 模拟首次 sign 瞬态失败、第二次成功，且同目录 LangDLL.dll 尚未签名需要自动补签
    const calls: Array<{ cmd: string; args: string[] }> = [];
    let nsisdlSignCount = 0;
    let langSigned = false;
    await signTargetWithCompanionPlugins(nsisdlPath, {
      signtoolPath: "signtool.exe",
      pfxPath,
      pfxPwd: secret,
      retryDelayMs: 0,
      sleep: async () => {},
      log: () => {},
      runTool: async (cmd, args) => {
        calls.push({ cmd, args });
        const target = args[args.length - 1];
        if (args[0] === "sign" && target === nsisdlPath) {
          nsisdlSignCount += 1;
          return nsisdlSignCount === 1
            ? { status: 1, stdout: "", stderr: "TSA transient timeout", errorMessage: "" }
            : { status: 0, stdout: "ok", stderr: "", errorMessage: "" };
        }
        if (args[0] === "verify" && target === langDllPath) {
          return langSigned
            ? { status: 0, stdout: "ok", stderr: "", errorMessage: "" }
            : { status: 1, stdout: "", stderr: "No signature found", errorMessage: "" };
        }
        if (args[0] === "sign" && target === langDllPath) {
          langSigned = true;
          return { status: 0, stdout: "ok", stderr: "", errorMessage: "" };
        }
        return { status: 0, stdout: "ok", stderr: "", errorMessage: "" };
      },
    });

    assert.equal(nsisdlSignCount, 2, "NSISdl.dll 应在瞬态失败后重试成功");
    assert.equal(langSigned, true, "未签名的同目录 LangDLL.dll 应被自动补签");
    assert.ok(
      calls.some((c) => c.args[0] === "verify" && c.args.includes("/v") && c.args.at(-1) === langDllPath),
      "补签后的 LangDLL.dll 应执行 verify /pa /v",
    );

    // 密码脱敏校验：即使底层工具输出包含密码，抛出的异常也不得包含明文密码
    await assert.rejects(
      () =>
        signAndVerifyFile(nsisdlPath, {
          signtoolPath: "signtool.exe",
          pfxPath,
          pfxPwd: secret,
          maxAttempts: 1,
          retryDelayMs: 0,
          sleep: async () => {},
          log: () => {},
          runTool: async () => ({
            status: 1,
            stdout: "",
            stderr: `fatal with /p ${secret}`,
            errorMessage: "",
          }),
        }),
      (err: Error) => {
        assert.ok(!err.message.includes(secret), "错误信息泄露了证书密码");
        assert.match(err.message, /\*\*\*/);
        return true;
      },
    );
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("offline-bundle.yml 通过 Tauri --config 接入 signCommand、验签 uninstall.exe 并在 always 步骤清理临时证书", async () => {
  const yml = await readFile(join(root, ".github/workflows/offline-bundle.yml"), "utf8");
  assert.match(yml, /scripts\/windows-sign\.mjs/);
  assert.match(yml, /--config "\$TAURI_WIN_SIGN_CONFIG"/);
  assert.match(yml, /uninstall\.exe/);
  assert.match(yml, /if:\s*always\(\)\s*&&\s*runner\.os == 'Windows'/);
});
