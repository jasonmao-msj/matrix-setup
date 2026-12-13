#!/usr/bin/env node
/**
 * 零依赖 AWS SigV4 上传脚本（兼容腾讯云 COS / AWS S3 / 阿里云 OSS / R2）。
 * 支持大文件分片并发上传（S3 Multipart Upload，默认 5 MiB 分片 × 4 并发）与失败自动重试，
 * 避免跨洋单流上传触发腾讯云 COS `UserNetworkTooSlow`，实现 GitHub Release -> COS 稳定闭环。
 */
import { createHash, createHmac } from "node:crypto";
import { realpathSync } from "node:fs";
import fs from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const EMPTY_SHA256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const DEFAULT_PART_SIZE = 5 * 1024 * 1024; // 5 MiB（COS/S3 分片最小标准尺寸）
const DEFAULT_MULTIPART_THRESHOLD = 8 * 1024 * 1024; // > 8 MiB 走分片并发上传
const DEFAULT_PART_CONCURRENCY = 4;
const MAX_RETRIES = 4;
const PROXY_ENV_KEYS = [
  "HTTP_PROXY",
  "HTTPS_PROXY",
  "ALL_PROXY",
  "http_proxy",
  "https_proxy",
  "all_proxy",
];

/**
 * 直连腾讯云内地 COS（*.myqcloud.com）时默认剥离本地代理环境变量，
 * 避免本机或自托管 Runner 误将大体积上传流量绕道海外代理节点触发 5s TLS 断流或 UserNetworkTooSlow。
 * 如需显式走代理，可设置 COS_ALLOW_PROXY=true。
 */
export function applyDirectCosProxyEnv(endpoint, env = process.env) {
  if (env.COS_ALLOW_PROXY === "true") {
    return { bypassed: false, removedKeys: [] };
  }
  let host = "";
  try {
    host = new URL(endpoint).hostname.toLowerCase();
  } catch {
    return { bypassed: false, removedKeys: [] };
  }
  if (!host.endsWith(".myqcloud.com") && host !== "myqcloud.com") {
    return { bypassed: false, removedKeys: [] };
  }
  const removedKeys = [];
  for (const key of PROXY_ENV_KEYS) {
    if (env[key]) {
      delete env[key];
      removedKeys.push(key);
    }
  }
  for (const noProxyKey of ["NO_PROXY", "no_proxy"]) {
    const existing = (env[noProxyKey] || "")
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    if (!existing.includes(".myqcloud.com")) {
      existing.push(".myqcloud.com");
    }
    env[noProxyKey] = existing.join(",");
  }
  return { bypassed: true, removedKeys };
}

function sha256Hex(data) {
  return createHash("sha256").update(data).digest("hex");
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

function buildCanonicalQuery(queryParams = {}) {
  const entries = Object.entries(queryParams).map(([k, v]) => [
    encodeRfc3986(k),
    encodeRfc3986(v == null ? "" : String(v)),
  ]);
  entries.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : a[1] < b[1] ? -1 : a[1] > b[1] ? 1 : 0));
  return entries.map(([k, v]) => `${k}=${v}`).join("&");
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

export function signRequest(method, cfg, key, payloadSha256, extraHeaders = {}, queryParams = {}) {
  const iso = new Date().toISOString().replace(/[:-]|\.\d{3}/g, "");
  const amzDate = iso;
  const dateStamp = iso.slice(0, 8);
  const { origin, host, canonicalUri } = resolveEndpoint(cfg, key);
  const canonicalQuery = buildCanonicalQuery(queryParams);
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
  const canonicalReq = [
    method,
    canonicalUri,
    canonicalQuery,
    canonicalHeaders,
    signedHeaders,
    payloadSha256,
  ].join("\n");
  const scope = `${dateStamp}/${cfg.region}/s3/aws4_request`;
  const sts = ["AWS4-HMAC-SHA256", amzDate, scope, sha256Hex(canonicalReq)].join("\n");
  const sig = createHmac("sha256", signingKey(cfg.secretKey, dateStamp, cfg.region))
    .update(sts, "utf8")
    .digest("hex");
  const headers = { ...lower };
  delete headers.host;
  headers.authorization = `AWS4-HMAC-SHA256 Credential=${cfg.secretId}/${scope}, SignedHeaders=${signedHeaders}, Signature=${sig}`;
  const url = `${origin}${canonicalUri}${canonicalQuery ? `?${canonicalQuery}` : ""}`;
  return { url, headers };
}

function isRetryableStatus(status, body) {
  if (status >= 500 || status === 408 || status === 429) return true;
  if (status === 400 && /UserNetworkTooSlow|RequestTimeout/i.test(body || "")) return true;
  return false;
}

async function withRetry(label, fn, retries = MAX_RETRIES, baseDelayMs = 1500) {
  let lastErr;
  for (let attempt = 1; attempt <= retries; attempt += 1) {
    try {
      return await fn(attempt);
    } catch (err) {
      lastErr = err;
      const retryable = err?.retryable !== false;
      if (!retryable || attempt === retries) break;
      const waitMs = Math.min(baseDelayMs * 2 ** (attempt - 1), 20_000);
      console.warn(`[cos-sync] ${label} 第 ${attempt}/${retries} 次失败 (${err.message})，${waitMs}ms 后重试`);
      const { promise, resolve } = Promise.withResolvers();
      setTimeout(resolve, waitMs);
      await promise;
    }
  }
  throw lastErr;
}

export async function headExists(cfg, key, expectedSize) {
  return withRetry(`HEAD ${key}`, async () => {
    const { url, headers } = signRequest("HEAD", cfg, key, EMPTY_SHA256);
    const res = await fetch(url, { method: "HEAD", headers, signal: AbortSignal.timeout(30_000) });
    if (res.status === 404) return false;
    if (!res.ok) {
      const err = new Error(`HEAD ${key} 失败: HTTP ${res.status}`);
      err.retryable = isRetryableStatus(res.status, "");
      throw err;
    }
    return Number(res.headers.get("content-length") ?? -1) === expectedSize;
  });
}

async function putSingleBuffer(cfg, key, buf, sha256, contentType) {
  return withRetry(`PUT ${key}`, async () => {
    const { url, headers } = signRequest("PUT", cfg, key, sha256.toLowerCase(), {
      "content-length": String(buf.length),
      "content-type": contentType,
    });
    const res = await fetch(url, {
      method: "PUT",
      headers,
      body: buf,
      signal: AbortSignal.timeout(5 * 60_000),
    });
    if (!res.ok) {
      const detail = (await res.text().catch(() => "")).slice(0, 240);
      const err = new Error(`PUT ${key} 失败: HTTP ${res.status} ${detail}`);
      err.retryable = isRetryableStatus(res.status, detail);
      throw err;
    }
  });
}

async function initiateMultipart(cfg, key, contentType) {
  return withRetry(`INIT-MPU ${key}`, async () => {
    const { url, headers } = signRequest(
      "POST",
      cfg,
      key,
      EMPTY_SHA256,
      { "content-type": contentType },
      { uploads: "" },
    );
    const res = await fetch(url, { method: "POST", headers, signal: AbortSignal.timeout(30_000) });
    const text = await res.text().catch(() => "");
    if (!res.ok) {
      const err = new Error(`InitiateMultipartUpload ${key} 失败: HTTP ${res.status} ${text.slice(0, 240)}`);
      err.retryable = isRetryableStatus(res.status, text);
      throw err;
    }
    const match = text.match(/<UploadId>([^<]+)<\/UploadId>/);
    if (!match) {
      const err = new Error(`InitiateMultipartUpload ${key} 响应缺少 UploadId`);
      err.retryable = false;
      throw err;
    }
    return match[1].trim();
  });
}

async function uploadPart(cfg, key, uploadId, partNumber, buf) {
  const partSha = sha256Hex(buf);
  return withRetry(`PART ${key}#${partNumber}`, async () => {
    const { url, headers } = signRequest(
      "PUT",
      cfg,
      key,
      partSha,
      { "content-length": String(buf.length) },
      { partNumber: String(partNumber), uploadId },
    );
    const res = await fetch(url, {
      method: "PUT",
      headers,
      body: buf,
      signal: AbortSignal.timeout(3 * 60_000),
    });
    if (!res.ok) {
      const detail = (await res.text().catch(() => "")).slice(0, 240);
      const err = new Error(`UploadPart ${key}#${partNumber} 失败: HTTP ${res.status} ${detail}`);
      err.retryable = isRetryableStatus(res.status, detail);
      throw err;
    }
    const etag = res.headers.get("etag");
    if (!etag) {
      const err = new Error(`UploadPart ${key}#${partNumber} 响应缺少 ETag`);
      err.retryable = true;
      throw err;
    }
    return etag.trim();
  });
}

async function completeMultipart(cfg, key, uploadId, parts) {
  const sorted = [...parts].sort((a, b) => a.partNumber - b.partNumber);
  const xml =
    `<CompleteMultipartUpload>` +
    sorted.map((p) => `<Part><PartNumber>${p.partNumber}</PartNumber><ETag>${p.etag}</ETag></Part>`).join("") +
    `</CompleteMultipartUpload>`;
  const xmlBuf = Buffer.from(xml, "utf8");
  const xmlSha = sha256Hex(xmlBuf);

  return withRetry(`COMPLETE-MPU ${key}`, async () => {
    const { url, headers } = signRequest(
      "POST",
      cfg,
      key,
      xmlSha,
      { "content-length": String(xmlBuf.length), "content-type": "application/xml" },
      { uploadId },
    );
    const res = await fetch(url, {
      method: "POST",
      headers,
      body: xmlBuf,
      signal: AbortSignal.timeout(60_000),
    });
    const text = await res.text().catch(() => "");
    if (!res.ok || /<Error>/i.test(text)) {
      const err = new Error(`CompleteMultipartUpload ${key} 失败: HTTP ${res.status} ${text.slice(0, 240)}`);
      err.retryable = isRetryableStatus(res.status, text);
      throw err;
    }
  });
}

async function abortMultipart(cfg, key, uploadId) {
  try {
    const { url, headers } = signRequest("DELETE", cfg, key, EMPTY_SHA256, {}, { uploadId });
    await fetch(url, { method: "DELETE", headers, signal: AbortSignal.timeout(20_000) });
  } catch {
    // 生命周期规则会在 7 天后自动清理未完成分片，忽略中止异常
  }
}

export async function putFile(cfg, key, filePath, size, sha256, contentType, options = {}) {
  const threshold = options.multipartThreshold ?? DEFAULT_MULTIPART_THRESHOLD;
  const partSize = options.partSize ?? DEFAULT_PART_SIZE;
  const concurrency = options.partConcurrency ?? DEFAULT_PART_CONCURRENCY;

  if (size <= threshold) {
    const buf = await fs.readFile(filePath);
    const actualSha = sha256 || sha256Hex(buf);
    await putSingleBuffer(cfg, key, buf, actualSha, contentType);
    return;
  }

  const uploadId = await initiateMultipart(cfg, key, contentType);
  const totalParts = Math.ceil(size / partSize);
  const completedParts = [];
  const fh = await fs.open(filePath, "r");

  try {
    let nextPart = 1;
    const worker = async () => {
      while (true) {
        const partNumber = nextPart;
        nextPart += 1;
        if (partNumber > totalParts) return;

        const offset = (partNumber - 1) * partSize;
        const length = Math.min(partSize, size - offset);
        const buf = Buffer.allocUnsafe(length);
        let filled = 0;
        while (filled < length) {
          const { bytesRead } = await fh.read(buf, filled, length - filled, offset + filled);
          if (bytesRead === 0) break;
          filled += bytesRead;
        }
        const slice = filled === length ? buf : buf.subarray(0, filled);
        const etag = await uploadPart(cfg, key, uploadId, partNumber, slice);
        completedParts.push({ partNumber, etag });
      }
    };

    const workers = Array.from({ length: Math.min(concurrency, totalParts) }, () => worker());
    await Promise.all(workers);
    await completeMultipart(cfg, key, uploadId, completedParts);
  } catch (err) {
    await abortMultipart(cfg, key, uploadId);
    throw err;
  } finally {
    await fh.close();
  }
}

export function installerObjectKey(basePrefix, clientId, version, pkg) {
  const ext = path.extname(pkg?.fileName || "").toLowerCase();
  const canonicalName =
    pkg?.os && pkg?.arch && ext
      ? `${clientId}-${version}-${pkg.os}-${pkg.arch}${ext}`
      : pkg?.fileName || "";
  return `${basePrefix}${clientId}/${version}/${canonicalName}`;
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

  const proxyPolicy = applyDirectCosProxyEnv(cfg.endpoint);
  if (proxyPolicy.bypassed && proxyPolicy.removedKeys.length > 0) {
    console.log(
      `[cos-sync] 检测到腾讯云 COS 端点，已忽略本地代理环境变量 (${proxyPolicy.removedKeys.join(", ")}) 改走直连`,
    );
  }

  const manifest = JSON.parse(
    await fs.readFile(path.join(releaseDir, "release-manifest.json"), "utf8"),
  );
  const basePrefix = cfg.prefix ? `${cfg.prefix}/` : "";
  let uploaded = 0;
  let skipped = 0;

  for (const pkg of Object.values(manifest.packages || {})) {
    const filePath = path.join(releaseDir, pkg.fileName);
    const key = installerObjectKey(basePrefix, cfg.clientId, manifest.version, pkg);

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

function isMainEntry() {
  if (!process.argv[1]) return false;
  try {
    return realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
  }
}

if (isMainEntry()) {
  await main();
}
