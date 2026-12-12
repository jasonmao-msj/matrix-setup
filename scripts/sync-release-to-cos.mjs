#!/usr/bin/env node
/**
 * 零依赖 AWS SigV4 上传脚本（兼容腾讯云 COS / AWS S3 / 阿里云 OSS / R2）。
 * 在 GitHub Actions 发布完成后，可将 `release-dist/` 中的各平台安装包与预压缩组件按内容幂等同步至 COS，
 * 实现从 GitHub Release -> 腾讯云上海 COS -> C 端官网/瘦安装器下载的完整自动化闭环。
 */
import { createHash, createHmac } from "node:crypto";
import { createReadStream } from "node:fs";
import fs from "node:fs/promises";
import path from "node:path";
import { Readable } from "node:stream";
import { fileURLToPath } from "node:url";

const EMPTY_SHA256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

function sha256Hex(str) {
  return createHash("sha256").update(str, "utf8").digest("hex");
}

function hmac(key, data) {
  return createHmac("sha256", key).update(data, "utf8").digest();
}

function signingKey(secretKey, dateStamp, region) {
  return hmac(hmac(hmac(hmac(`AWS4${secretKey}`, dateStamp), region), "s3"), "aws4_request");
}

function encodeRfc3986(str) {
  return encodeURIComponent(str).replace(
    /[!'()*]/g,
    (ch) => `%${ch.charCodeAt(0).toString(16).toUpperCase()}`,
  );
}

function encodePath(p) {
  return p.split("/").map(encodeRfc3986).join("/");
}

function resolveEndpoint(cfg, key) {
  const cleanKey = key.replace(/^\/+/, "");
  const parsed = new URL(
    (cfg.endpoint || `https://s3.${cfg.region}.amazonaws.com`).replace(/\/+$/, ""),
  );
  const basePath = parsed.pathname.replace(/\/+$/, "");
  if (cfg.forcePathStyle) {
    return {
      origin: parsed.origin,
      host: parsed.host,
      canonicalUri: encodePath(`${basePath}/${cfg.bucket}/${cleanKey}`),
    };
  }
  const host = `${cfg.bucket}.${parsed.host}`;
  return {
    origin: `${parsed.protocol}//${host}`,
    host,
    canonicalUri: encodePath(`${basePath}/${cleanKey}`),
  };
}

function signRequest(method, cfg, key, payloadSha256, extraHeaders = {}) {
  const iso = new Date().toISOString().replace(/[:-]|\.\d{3}/g, "");
  const amzDate = iso;
  const dateStamp = iso.slice(0, 8);
  const { origin, host, canonicalUri } = resolveEndpoint(cfg, key);
  const lower = {
    host,
    "x-amz-content-sha256": payloadSha256,
    "x-amz-date": amzDate,
  };
  for (const [k, v] of Object.entries(extraHeaders)) {
    lower[k.toLowerCase()] = String(v).trim();
  }
  const names = Object.keys(lower).sort();
  const canonicalHeaders = names.map((k) => `${k}:${lower[k]}\n`).join("");
  const signedHeaders = names.join(";");
  const canonicalReq = [method, canonicalUri, "", canonicalHeaders, signedHeaders, payloadSha256].join(
    "\n",
  );
  const scope = `${dateStamp}/${cfg.region}/s3/aws4_request`;
  const sts = ["AWS4-HMAC-SHA256", amzDate, scope, sha256Hex(canonicalReq)].join("\n");
  const sig = createHmac("sha256", signingKey(cfg.secretKey, dateStamp, cfg.region))
    .update(sts, "utf8")
    .digest("hex");
  const headers = { ...lower };
  delete headers.host;
  headers.authorization = `AWS4-HMAC-SHA256 Credential=${cfg.secretId}/${scope}, SignedHeaders=${signedHeaders}, Signature=${sig}`;
  return { url: `${origin}${canonicalUri}`, headers };
}

async function headExists(cfg, key, expectedSize) {
  const { url, headers } = signRequest("HEAD", cfg, key, EMPTY_SHA256);
  const res = await fetch(url, { method: "HEAD", headers, signal: AbortSignal.timeout(30_000) });
  if (res.status === 404) return false;
  if (!res.ok) throw new Error(`HEAD ${key} 失败: HTTP ${res.status}`);
  return Number(res.headers.get("content-length") ?? -1) === expectedSize;
}

async function putFile(cfg, key, filePath, size, sha256, contentType) {
  const { url, headers } = signRequest("PUT", cfg, key, sha256.toLowerCase(), {
    "content-length": String(size),
    "content-type": contentType,
  });
  const body = Readable.toWeb(createReadStream(filePath));
  const res = await fetch(url, {
    method: "PUT",
    headers,
    body,
    duplex: "half",
    signal: AbortSignal.timeout(20 * 60_000),
  });
  if (!res.ok) {
    const detail = (await res.text().catch(() => "")).slice(0, 240);
    throw new Error(`PUT ${key} 失败: HTTP ${res.status} ${detail}`);
  }
}

function mimeForFile(name) {
  const lower = name.toLowerCase();
  if (lower.endsWith(".gz")) return "application/gzip";
  if (lower.endsWith(".exe")) return "application/vnd.microsoft.portable-executable";
  if (lower.endsWith(".msi")) return "application/x-msi";
  if (lower.endsWith(".dmg")) return "application/x-apple-diskimage";
  if (lower.endsWith(".deb")) return "application/vnd.debian.binary-package";
  if (lower.endsWith(".json")) return "application/json";
  return "application/octet-stream";
}

async function main() {
  const args = process.argv.slice(2);
  const idx = args.indexOf("--release-dir");
  const releaseDir = idx !== -1 ? args[idx + 1] : "";
  if (!releaseDir) {
    throw new Error("用法: node scripts/sync-release-to-cos.mjs --release-dir <dir>");
  }

  const cfg = {
    bucket: (process.env.COS_BUCKET || "").trim(),
    region: (process.env.COS_REGION || "ap-shanghai").trim(),
    endpoint: (process.env.COS_ENDPOINT || "https://cos.ap-shanghai.myqcloud.com").trim(),
    prefix: (process.env.COS_PREFIX || "installers/").replace(/^\/+|\/+$/g, ""),
    clientId: (process.env.COS_CLIENT_ID || "matrix-setup").trim(),
    secretId: (process.env.COS_SECRET_ID || "").trim(),
    secretKey: (process.env.COS_SECRET_KEY || "").trim(),
    forcePathStyle: process.env.COS_FORCE_PATH_STYLE === "true",
  };

  if (!cfg.bucket || !cfg.secretId || !cfg.secretKey) {
    console.log("[cos-sync] 未配置 COS_BUCKET / COS_SECRET_ID / COS_SECRET_KEY，跳过直推 COS");
    return;
  }

  const manifest = JSON.parse(
    await fs.readFile(path.join(releaseDir, "release-manifest.json"), "utf8"),
  );
  const basePrefix = cfg.prefix ? `${cfg.prefix}/` : "";
  let uploaded = 0;
  let skipped = 0;

  for (const pkg of Object.values(manifest.packages || {})) {
    const filePath = path.join(releaseDir, pkg.fileName);
    const key = `${basePrefix}${cfg.clientId}/${manifest.version}/${pkg.fileName}`;
    if (await headExists(cfg, key, pkg.size)) {
      console.log(`[cos-sync] 已存在跳过: ${key}`);
      skipped += 1;
      continue;
    }
    console.log(`[cos-sync] 上传安装包: ${key} (${(pkg.size / 1048576).toFixed(1)} MiB)`);
    await putFile(cfg, key, filePath, pkg.size, pkg.sha256, mimeForFile(pkg.fileName));
    uploaded += 1;
  }

  const compManifestPath = path.join(releaseDir, "components-manifest.json");
  let compDoc = null;
  try {
    compDoc = JSON.parse(await fs.readFile(compManifestPath, "utf8"));
  } catch (err) {
    if (!err || err.code !== "ENOENT") throw err;
  }

  if (compDoc?.targets) {
    const seen = new Set();
    for (const [target, comps] of Object.entries(compDoc.targets)) {
      for (const [compId, item] of Object.entries(comps || {})) {
        if (!item?.assetName) continue;
        const key = `${basePrefix}components/${compId}/${item.version}/${target}/${item.assetName}`;
        if (seen.has(key)) continue;
        seen.add(key);
        const filePath = path.join(releaseDir, item.assetName);
        const info = await fs.stat(filePath);
        if (await headExists(cfg, key, info.size)) {
          console.log(`[cos-sync] 组件已存在跳过: ${key}`);
          skipped += 1;
          continue;
        }
        console.log(`[cos-sync] 上传预压缩组件: ${key} (${(info.size / 1048576).toFixed(1)} MiB)`);
        await putFile(
          cfg,
          key,
          filePath,
          info.size,
          item.compressedSha256 || item.sha256,
          mimeForFile(item.assetName),
        );
        uploaded += 1;
      }
    }
  }

  console.log(`[cos-sync] 同步完成: 上传 ${uploaded} 个，跳过已存在 ${skipped} 个`);
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  await main();
}
