import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const rootDir = fileURLToPath(new URL("../", import.meta.url));
const catalogPath = join(rootDir, "scripts/bundle-catalog.json");

const CLAUDE_GCS_BASE =
  "https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases";
const AGY_GCS_BASE = "https://storage.googleapis.com/antigravity-public/antigravity-cli";

function parseArgs(argv) {
  const opts = {
    check: false,
    bumpMinimum: false,
    onlyComponent: "",
  };
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--check") opts.check = true;
    else if (argv[i] === "--bump-minimum") opts.bumpMinimum = true;
    else if (argv[i] === "--component" && argv[i + 1]) opts.onlyComponent = argv[++i];
  }
  return opts;
}

function githubHeaders() {
  const headers = {
    Accept: "application/vnd.github+json",
    "User-Agent": "matrix-setup-catalog-updater",
  };
  if (process.env.GITHUB_TOKEN) {
    headers.Authorization = `Bearer ${process.env.GITHUB_TOKEN}`;
  }
  return headers;
}

async function fetchJson(url, headers = {}) {
  const res = await fetch(url, { headers });
  if (!res.ok) {
    throw new Error(`GET ${url} 失败: HTTP ${res.status}`);
  }
  return res.json();
}

async function fetchText(url) {
  const res = await fetch(url);
  if (!res.ok) {
    throw new Error(`GET ${url} 失败: HTTP ${res.status}`);
  }
  return (await res.text()).trim();
}

async function streamHashes(url, expectedSha512 = "") {
  const res = await fetch(url);
  if (!res.ok || !res.body) {
    throw new Error(`下载计算摘要失败 ${url}: HTTP ${res.status}`);
  }
  const sha256 = createHash("sha256");
  const sha512 = expectedSha512 ? createHash("sha512") : null;
  for await (const chunk of res.body) {
    sha256.update(chunk);
    if (sha512) sha512.update(chunk);
  }
  if (sha512) {
    const actual512 = sha512.digest("hex");
    if (actual512 !== expectedSha512.toLowerCase()) {
      throw new Error(`${url} SHA-512 校验不匹配: 预期 ${expectedSha512}, 实际 ${actual512}`);
    }
  }
  return sha256.digest("hex");
}

async function assetSha256(asset) {
  if (typeof asset.digest === "string" && asset.digest.startsWith("sha256:")) {
    const hex = asset.digest.slice("sha256:".length).toLowerCase();
    if (/^[0-9a-f]{64}$/.test(hex)) return hex;
  }
  return streamHashes(asset.browser_download_url);
}

function pickGithubAsset(release, name) {
  const found = (release.assets || []).find((a) => a.name === name);
  if (!found) {
    throw new Error(`GitHub Release ${release.tag_name} 中未找到资产: ${name}`);
  }
  return found;
}

async function resolveCcSwitch(checkOnly) {
  const rel = await fetchJson(
    "https://api.github.com/repos/farion1231/cc-switch/releases/latest",
    githubHeaders()
  );
  const version = String(rel.tag_name || "").replace(/^v/, "");
  assert.ok(version, "无法解析 cc-switch 最新版本号");
  if (checkOnly) return { version };

  const names = {
    "windows-x64": `CC-Switch-v${version}-Windows.msi`,
    "windows-arm64": `CC-Switch-v${version}-Windows-arm64.msi`,
    "macos-arm64": `CC-Switch-v${version}-macOS.dmg`,
    "macos-x64": `CC-Switch-v${version}-macOS.dmg`,
    "linux-x64": `CC-Switch-v${version}-Linux-x86_64.AppImage`,
    "linux-arm64": `CC-Switch-v${version}-Linux-arm64.AppImage`,
  };
  const targets = {};
  for (const [target, assetName] of Object.entries(names)) {
    const asset = pickGithubAsset(rel, assetName);
    targets[target] = {
      version,
      url: asset.browser_download_url,
      sha256: await assetSha256(asset),
    };
  }
  return { version, targets };
}

async function resolveOrca(checkOnly) {
  const rel = await fetchJson(
    "https://api.github.com/repos/stablyai/orca/releases/latest",
    githubHeaders()
  );
  const version = String(rel.tag_name || "").replace(/^v/, "");
  assert.ok(version, "无法解析 orca 最新版本号");
  if (checkOnly) return { version };

  const names = {
    "windows-x64": "orca-windows-setup.exe",
    "windows-arm64": "orca-windows-setup-arm64.exe",
    "macos-arm64": "orca-macos-arm64.dmg",
    "macos-x64": "orca-macos-x64.dmg",
    "linux-x64": "orca-linux.AppImage",
    "linux-arm64": "orca-linux-arm64.AppImage",
  };
  const targets = {};
  for (const [target, assetName] of Object.entries(names)) {
    const asset = pickGithubAsset(rel, assetName);
    targets[target] = {
      version,
      url: asset.browser_download_url,
      sha256: await assetSha256(asset),
    };
  }
  return { version, targets };
}

async function resolveCodex(checkOnly) {
  const rel = await fetchJson(
    "https://api.github.com/repos/openai/codex/releases/latest",
    githubHeaders()
  );
  const version = String(rel.tag_name || "").replace(/^rust-v/, "").replace(/^v/, "");
  assert.ok(version, "无法解析 codex 最新版本号");
  if (checkOnly) return { version };

  const names = {
    "windows-x64": "codex-x86_64-pc-windows-msvc.exe.zip",
    "windows-arm64": "codex-aarch64-pc-windows-msvc.exe.zip",
    "macos-arm64": "codex-aarch64-apple-darwin.tar.gz",
    "macos-x64": "codex-x86_64-apple-darwin.tar.gz",
    "linux-x64": "codex-x86_64-unknown-linux-musl.tar.gz",
    "linux-arm64": "codex-aarch64-unknown-linux-musl.tar.gz",
  };
  const codeModeHostArchives = {
    "macos-arm64": [
      "codex-code-mode-host-aarch64-apple-darwin.tar.gz",
      "codex-code-mode-host-aarch64-apple-darwin",
    ],
    "macos-x64": [
      "codex-code-mode-host-x86_64-apple-darwin.tar.gz",
      "codex-code-mode-host-x86_64-apple-darwin",
    ],
    "linux-x64": [
      "codex-code-mode-host-x86_64-unknown-linux-musl.tar.gz",
      "codex-code-mode-host-x86_64-unknown-linux-musl",
    ],
    "linux-arm64": [
      "codex-code-mode-host-aarch64-unknown-linux-musl.tar.gz",
      "codex-code-mode-host-aarch64-unknown-linux-musl",
    ],
  };
  const targets = {};
  for (const [target, assetName] of Object.entries(names)) {
    const asset = pickGithubAsset(rel, assetName);
    const entry = {
      version,
      url: asset.browser_download_url,
      sha256: await assetSha256(asset),
    };
    const hostPair = codeModeHostArchives[target];
    if (hostPair) {
      const [hostAssetName, hostMember] = hostPair;
      const hostAsset = pickGithubAsset(rel, hostAssetName);
      entry.extraArchives = [
        {
          id: "codex-code-mode-host",
          archiveMember: hostMember,
          filename: "codex-code-mode-host",
          url: hostAsset.browser_download_url,
          sha256: await assetSha256(hostAsset),
        },
      ];
    }
    targets[target] = entry;
  }
  return { version, targets };
}

async function resolveClaude(checkOnly) {
  const version = await fetchText(`${CLAUDE_GCS_BASE}/latest`);
  assert.ok(version, "无法解析 claude 最新版本号");
  if (checkOnly) return { version };

  const manifest = await fetchJson(`${CLAUDE_GCS_BASE}/${version}/manifest.json`);
  const map = {
    "windows-x64": ["win32-x64", "claude.exe"],
    "windows-arm64": ["win32-arm64", "claude.exe"],
    "macos-arm64": ["darwin-arm64", "claude"],
    "macos-x64": ["darwin-x64", "claude"],
    "linux-x64": ["linux-x64", "claude"],
    "linux-arm64": ["linux-arm64", "claude"],
  };
  const targets = {};
  for (const [target, [platKey, binName]] of Object.entries(map)) {
    const entry = manifest?.platforms?.[platKey];
    assert.ok(entry?.checksum, `Claude manifest 缺少 ${platKey}.checksum`);
    targets[target] = {
      version,
      url: `${CLAUDE_GCS_BASE}/${version}/${platKey}/${binName}`,
      sha256: String(entry.checksum).toLowerCase(),
    };
  }
  return { version, targets };
}

async function resolveAgy(checkOnly, currentComp) {
  const version = await fetchText(`${AGY_GCS_BASE}/latest`);
  assert.ok(version, "无法解析 agy 最新版本号");
  if (checkOnly) return { version };

  // 若本地已是同版本且 url/sha256 完整，直接复用免重复拉取 1.2GB 制品
  const allSame = Object.values(currentComp.targets).every((t) => t.version === version);
  if (allSame) {
    return { version, targets: null };
  }

  const manifest = await fetchJson(`${AGY_GCS_BASE}/${version}/manifest.json`);
  const map = {
    "windows-x64": "windows-x64",
    "windows-arm64": "windows-arm",
    "macos-arm64": "darwin-arm",
    "macos-x64": "darwin-x64",
    "linux-x64": "linux-x64",
    "linux-arm64": "linux-arm",
  };
  const entries = Object.entries(map);
  const computed = await Promise.all(
    entries.map(async ([target, platKey]) => {
      const p = manifest?.platforms?.[platKey];
      assert.ok(p?.url && p?.sha512, `Antigravity manifest 缺少 ${platKey}`);
      console.log(`[catalog] 正在流式核验 agy (${target}) v${version} SHA-512 并计算 SHA-256...`);
      const sha256 = await streamHashes(p.url, p.sha512);
      return [target, { version, url: p.url, sha256 }];
    })
  );
  return { version, targets: Object.fromEntries(computed) };
}

const opts = parseArgs(process.argv.slice(2));
const catalog = JSON.parse(await readFile(catalogPath, "utf8"));

const resolvers = {
  ccswitch: () => resolveCcSwitch(opts.check),
  orca: () => resolveOrca(opts.check),
  codex: () => resolveCodex(opts.check),
  claude: () => resolveClaude(opts.check),
  agy: () => resolveAgy(opts.check, catalog.components.agy),
};

const compIds = opts.onlyComponent ? [opts.onlyComponent] : Object.keys(resolvers);
let updatesCount = 0;

for (const id of compIds) {
  const resolver = resolvers[id];
  assert.ok(resolver, `未知组件 ID: ${id}`);
  const comp = catalog.components[id];
  const currentVersion = comp.targets["windows-x64"].version;
  const resolved = await resolver();
  const changed = resolved.version !== currentVersion;

  console.log(
    `[catalog] ${id.padEnd(9)} 当前=${currentVersion.padEnd(10)} 上游最新=${resolved.version.padEnd(10)} ${
      changed ? "-> 有可用更新" : "(已是最新)"
    }`
  );

  if (changed) updatesCount++;
  if (!opts.check && resolved.targets) {
    for (const [target, next] of Object.entries(resolved.targets)) {
      comp.targets[target] = {
        ...comp.targets[target],
        version: next.version,
        url: next.url,
        sha256: next.sha256,
        ...(next.extraArchives ? { extraArchives: next.extraArchives } : {}),
      };
    }
    if (opts.bumpMinimum) {
      comp.minimumVersion = resolved.version;
    }
  }
}

if (!opts.check && updatesCount > 0) {
  catalog.updatedAt = new Date().toISOString().slice(0, 10);
  await writeFile(catalogPath, `${JSON.stringify(catalog, null, 2)}\n`, "utf8");
  console.log(`[catalog] 已更新 scripts/bundle-catalog.json（共升级 ${updatesCount} 个组件）`);
} else if (opts.check) {
  console.log(`[catalog] 检查完成：共检测到 ${updatesCount} 个上游新版本`);
}
