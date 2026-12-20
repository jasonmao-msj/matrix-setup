import { execFile, spawn } from "node:child_process";
import crypto from "node:crypto";
import dns from "node:dns";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import zlib from "node:zlib";

export const PINNED_UPDATE_ORIGIN = "https://www.token-matrix.com";

export const DEFAULT_TRUSTED_SIGNING_KEYS: Readonly<Record<string, string>> = Object.freeze({
  k1: "MCowBQYDK2VwAyEAkgl5uGxWKR3KW0BrOj9KIu2Vh0GL1HxrZIYkai1W2UY=",
});

export const STRICT_STABLE_SEMVER_RE = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;
export const MAX_BUNDLE_COMPRESSED_BYTES = 512 * 1024;
export const MAX_BUNDLE_UNCOMPRESSED_BYTES = 2 * 1024 * 1024;
export const MAX_BUNDLE_DECODED_TOTAL_BYTES = 1024 * 1024;
export const MAX_BUNDLE_SINGLE_FILE_BYTES = 512 * 1024;
export const MAX_BUNDLE_FILES = 32;
export const DOWNLOAD_TIMEOUT_MS = 30_000;
export const MAX_REDIRECT_HOPS = 3;
export const UPDATE_LOCK_STALE_MS = 120_000;
export const STALE_WORK_DIR_MS = 5 * 60 * 1000;
export const SWAP_RETRY_BACKOFF_MS = [80, 160, 300, 500, 800] as const;

const SHA256_HEX_RE = /^[0-9a-f]{64}$/;
const CANONICAL_BASE64_RE = /^[A-Za-z0-9+/]*={0,2}$/;
const BUNDLE_FILE_PATH_RE =
  /^(?:orca-plugin\.json|tsconfig\.json|(?:src|assets)\/[A-Za-z0-9._-]+(?:\/[A-Za-z0-9._-]+){0,2}\.(?:ts|d\.ts|js|mjs|html|css|json|png|svg|webp))$/;

const ALLOWED_CAPABILITY_KINDS: Record<string, true> = {
  "storage:own": true,
  "settings:own": true,
  "secrets:own": true,
  "notifications:show": true,
};

const FORBIDDEN_CONTRIBUTES_KEYS = [
  "hooks",
  "mcpServers",
  "customEditors",
  "newFiles",
  "vmRecipes",
] as const;

const FORBIDDEN_PATH_SEGMENTS = ["__proto__", "constructor", "prototype"] as const;

const WINDOWS_RESERVED_NAMES: Record<string, true> = {
  CON: true,
  PRN: true,
  AUX: true,
  NUL: true,
  COM1: true,
  COM2: true,
  COM3: true,
  COM4: true,
  COM5: true,
  COM6: true,
  COM7: true,
  COM8: true,
  COM9: true,
  LPT1: true,
  LPT2: true,
  LPT3: true,
  LPT4: true,
  LPT5: true,
  LPT6: true,
  LPT7: true,
  LPT8: true,
  LPT9: true,
};

const RETRYABLE_RENAME_CODES: Record<string, true> = {
  EPERM: true,
  EACCES: true,
  EBUSY: true,
};

const PNG_MAGIC = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a] as const;

export interface VerifiedBundleFile {
  path: string;
  size: number;
  sha256: string;
  bytes: Uint8Array;
}

export interface VerifiedBundle {
  version: string;
  minOrca: string;
  publishedAt: string;
  sha256: string;
  compressedSize: number;
  files: VerifiedBundleFile[];
}

export interface DownloadBundleParams {
  expectedVersion: string;
  expectedSha256: string;
  expectedSize?: number;
  signatureKeyId: string;
  signature: string;
  fallbackUrls?: readonly string[];
  apiOrigin: string;
}

export interface UpdaterTestOverrides {
  trustedSigningKeys?: Readonly<Record<string, string>>;
  updateOrigin?: string;
  allowLoopbackHttp?: boolean;
  dnsLookup?: (hostname: string) => Promise<Array<{ address: string; family: number }>>;
  pluginBaseDir?: string;
  now?: () => number;
  sleep?: (ms: number) => Promise<void>;
  renameSync?: (oldPath: string, newPath: string) => void;
  platform?: string;
}

interface UpdaterRuntime {
  trustedSigningKeys: Readonly<Record<string, string>>;
  updateOrigin: string;
  allowLoopbackHttp: boolean;
  dnsLookup: (hostname: string) => Promise<Array<{ address: string; family: number }>>;
  pluginBaseDir: () => string;
  now: () => number;
  sleep: (ms: number) => Promise<void>;
  renameSync: (oldPath: string, newPath: string) => void;
  platform: () => string;
}

const DEFAULT_UPDATER_RUNTIME: UpdaterRuntime = {
  trustedSigningKeys: DEFAULT_TRUSTED_SIGNING_KEYS,
  updateOrigin: PINNED_UPDATE_ORIGIN,
  allowLoopbackHttp: false,
  dnsLookup: (hostname) => dns.promises.lookup(hostname, { all: true }),
  pluginBaseDir: () => path.join(os.homedir(), ".token-matrix", "orca-wallet-plugin"),
  now: () => Date.now(),
  sleep: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
  renameSync: (oldPath, newPath) => fs.renameSync(oldPath, newPath),
  platform: () => os.platform(),
};

let updaterRuntime: UpdaterRuntime = { ...DEFAULT_UPDATER_RUNTIME };

export function setUpdaterOverridesForTest(overrides: UpdaterTestOverrides | null): void {
  if (!overrides) {
    updaterRuntime = { ...DEFAULT_UPDATER_RUNTIME };
    return;
  }
  updaterRuntime = {
    trustedSigningKeys: overrides.trustedSigningKeys ?? DEFAULT_UPDATER_RUNTIME.trustedSigningKeys,
    updateOrigin: overrides.updateOrigin ?? DEFAULT_UPDATER_RUNTIME.updateOrigin,
    allowLoopbackHttp: overrides.allowLoopbackHttp ?? DEFAULT_UPDATER_RUNTIME.allowLoopbackHttp,
    dnsLookup: overrides.dnsLookup ?? DEFAULT_UPDATER_RUNTIME.dnsLookup,
    pluginBaseDir: overrides.pluginBaseDir
      ? () => overrides.pluginBaseDir!
      : DEFAULT_UPDATER_RUNTIME.pluginBaseDir,
    now: overrides.now ?? DEFAULT_UPDATER_RUNTIME.now,
    sleep: overrides.sleep ?? DEFAULT_UPDATER_RUNTIME.sleep,
    renameSync: overrides.renameSync ?? DEFAULT_UPDATER_RUNTIME.renameSync,
    platform: overrides.platform ? () => overrides.platform! : DEFAULT_UPDATER_RUNTIME.platform,
  };
}

export function getEffectiveUpdateOrigin(): string {
  return updaterRuntime.updateOrigin;
}

export function getPluginBaseDir(): string {
  return updaterRuntime.pluginBaseDir();
}

export function getPluginCurrentDir(): string {
  return path.join(updaterRuntime.pluginBaseDir(), "current");
}

export function isValidStableSemver(raw: string): boolean {
  return typeof raw === "string" && STRICT_STABLE_SEMVER_RE.test(raw);
}

export function parseStableSemver(raw: string): [number, number, number] | null {
  const m = STRICT_STABLE_SEMVER_RE.exec(raw);
  if (!m) return null;
  return [Number(m[1]), Number(m[2]), Number(m[3])];
}

export function isStrictNewerSemver(remote: string, current: string): boolean {
  const r = parseStableSemver(remote);
  const c = parseStableSemver(current);
  if (!r || !c) return false;
  for (let i = 0; i < 3; i++) {
    if (r[i]! > c[i]!) return true;
    if (r[i]! < c[i]!) return false;
  }
  return false;
}

export function normalizeMinOrca(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  const cleaned = raw.trim().replace(/^>=\s*/, "");
  return isValidStableSemver(cleaned) ? cleaned : null;
}

export function parseOrcaCliVersion(stdout: string): string | null {
  if (typeof stdout !== "string" || !stdout.trim()) return null;
  const m = /\bv?((?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?)\b/.exec(
    stdout.trim(),
  );
  return m?.[1] ?? null;
}

// Exact Orca engine range semantics:
// - `minOrca` is a strict stable X.Y.Z release (optional leading `>=`).
// - `hostVersion` with prerelease on the same X.Y.Z tuple (e.g. 1.4.300-beta.1) is strictly below 1.4.300.
export function satisfiesOrcaEngineRange(hostVersion: string, minOrca: string): boolean {
  const minClean = normalizeMinOrca(minOrca);
  if (!minClean) return false;
  const minTuple = parseStableSemver(minClean);
  if (!minTuple) return false;

  const hostMatch =
    /^v?(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$/.exec(
      (hostVersion || "").trim(),
    );
  if (!hostMatch) return false;

  const hostTuple: [number, number, number] = [
    Number(hostMatch[1]),
    Number(hostMatch[2]),
    Number(hostMatch[3]),
  ];
  const hostPre = hostMatch[4];

  for (let i = 0; i < 3; i++) {
    if (hostTuple[i]! > minTuple[i]!) return true;
    if (hostTuple[i]! < minTuple[i]!) return false;
  }
  // Core tuples match: prerelease is strictly below the corresponding stable release.
  return !hostPre;
}

export function buildBundleSigningPayload(
  version: string,
  sha256Hex: string,
  size: number,
): string {
  return `token-matrix-orca-wallet-bundle-v1\nversion=${version}\nsha256=${sha256Hex}\nsize=${size}\n`;
}

function decodeStrictBase64(raw: string): Uint8Array | null {
  if (typeof raw !== "string" || raw.length % 4 !== 0 || !CANONICAL_BASE64_RE.test(raw)) {
    return null;
  }
  const decoded = Buffer.from(raw, "base64");
  if (decoded.toString("base64") !== raw) {
    return null;
  }
  return decoded;
}

export function sha256Hex(data: Uint8Array | string): string {
  return crypto.createHash("sha256").update(data).digest("hex");
}

export function verifyBundleSignature(params: {
  version: string;
  sha256: string;
  size: number;
  keyId: string;
  signature: string;
  trustedKeys?: Readonly<Record<string, string>>;
}): boolean {
  const { version, sha256, size, keyId, signature } = params;
  if (!isValidStableSemver(version)) return false;
  if (!SHA256_HEX_RE.test(sha256)) return false;
  if (!Number.isSafeInteger(size) || size <= 0 || size > MAX_BUNDLE_COMPRESSED_BYTES) return false;
  if (typeof keyId !== "string" || !keyId) return false;

  const keys = params.trustedKeys ?? updaterRuntime.trustedSigningKeys;
  if (!Object.prototype.hasOwnProperty.call(keys, keyId)) return false;
  const spkiB64 = keys[keyId];
  if (typeof spkiB64 !== "string" || !spkiB64) return false;

  const sigBytes = decodeStrictBase64(signature);
  if (!sigBytes || sigBytes.byteLength !== 64) return false;

  const spkiDer = decodeStrictBase64(spkiB64);
  if (!spkiDer) return false;

  try {
    const pubKey = crypto.createPublicKey({
      key: Buffer.from(spkiDer),
      format: "der",
      type: "spki",
    });
    const payload = Buffer.from(buildBundleSigningPayload(version, sha256, size), "utf8");
    return crypto.verify(null, payload, pubKey, Buffer.from(sigBytes));
  } catch {
    return false;
  }
}

function hasSubdomainSuffix(host: string, suffix: string): boolean {
  return host.length > suffix.length && host.endsWith(suffix);
}

function isLoopbackHostname(host: string): boolean {
  const h = host.toLowerCase();
  return h === "127.0.0.1" || h === "localhost" || h === "[::1]" || h === "::1";
}

export function isAllowedBundleUrl(
  rawUrl: string,
  options?: { allowLoopbackHttp?: boolean; updateOrigin?: string },
): boolean {
  let parsed: URL;
  try {
    parsed = new URL(rawUrl);
  } catch {
    return false;
  }
  if (parsed.username || parsed.password) return false;

  const allowLoopback = options?.allowLoopbackHttp ?? updaterRuntime.allowLoopbackHttp;
  const effectiveOrigin = options?.updateOrigin ?? updaterRuntime.updateOrigin;

  if (
    allowLoopback &&
    parsed.protocol === "http:" &&
    isLoopbackHostname(parsed.hostname) &&
    parsed.origin === effectiveOrigin
  ) {
    return true;
  }

  if (parsed.protocol !== "https:") return false;
  if (parsed.port && parsed.port !== "443") return false;

  const host = parsed.hostname.toLowerCase();
  if (!host || host.endsWith(".") || host.includes("..")) return false;
  const labels = host.split(".");
  if (labels.some((l) => l.length === 0)) return false;

  if (
    host === "www.token-matrix.com" ||
    host === "token-matrix.com" ||
    hasSubdomainSuffix(host, ".token-matrix.com")
  ) {
    return true;
  }
  if (
    hasSubdomainSuffix(host, ".myqcloud.com") ||
    hasSubdomainSuffix(host, ".aliyuncs.com") ||
    hasSubdomainSuffix(host, ".cloudfront.net") ||
    hasSubdomainSuffix(host, ".amazonaws.com") ||
    hasSubdomainSuffix(host, ".r2.cloudflarestorage.com")
  ) {
    return true;
  }
  if (host === "github.com") {
    return parsed.pathname.startsWith("/jasonmao-msj/token-matrix-orca-wallet/releases/");
  }
  if (
    host === "objects.githubusercontent.com" ||
    host === "release-assets.githubusercontent.com"
  ) {
    return true;
  }
  return false;
}

function parseIpv4(ip: string): [number, number, number, number] | null {
  const parts = ip.split(".");
  if (parts.length !== 4) return null;
  const nums: number[] = [];
  for (const p of parts) {
    if (!/^(0|[1-9]\d{0,2})$/.test(p)) return null;
    const n = Number(p);
    if (!Number.isInteger(n) || n < 0 || n > 255) return null;
    nums.push(n);
  }
  return [nums[0]!, nums[1]!, nums[2]!, nums[3]!];
}

function isPrivateIpv4Tuple(o: [number, number, number, number]): boolean {
  const [a, b, c] = o;
  if (a === 0) return true; // 0.0.0.0/8
  if (a === 10) return true; // 10.0.0.0/8 RFC1918
  if (a === 100 && b >= 64 && b <= 127) return true; // 100.64.0.0/10 CGNAT
  if (a === 127) return true; // 127.0.0.0/8 loopback
  if (a === 169 && b === 254) return true; // 169.254.0.0/16 link-local
  if (a === 172 && b >= 16 && b <= 31) return true; // 172.16.0.0/12 RFC1918
  if (a === 192 && b === 0 && (c === 0 || c === 2)) return true; // 192.0.0.0/24, 192.0.2.0/24
  if (a === 192 && b === 168) return true; // 192.168.0.0/16 RFC1918
  if (a === 198 && (b === 18 || b === 19)) return true; // 198.18.0.0/15
  if (a === 198 && b === 51 && c === 100) return true; // 198.51.100.0/24
  if (a === 203 && b === 0 && c === 113) return true; // 203.0.113.0/24
  if (a >= 224) return true; // multicast + reserved + broadcast
  return false;
}

function expandIpv6(raw: string): number[] | null {
  const zoneIdx = raw.indexOf("%");
  const addr = (zoneIdx >= 0 ? raw.slice(0, zoneIdx) : raw).toLowerCase();
  if (!addr.includes(":")) return null;

  // Handle embedded IPv4 suffix like ::ffff:127.0.0.1 or ::127.0.0.1
  let working = addr;
  const lastColon = working.lastIndexOf(":");
  const tail = working.slice(lastColon + 1);
  if (tail.includes(".")) {
    const v4 = parseIpv4(tail);
    if (!v4) return null;
    const hi = ((v4[0] << 8) | v4[1]).toString(16);
    const lo = ((v4[2] << 8) | v4[3]).toString(16);
    working = `${working.slice(0, lastColon + 1)}${hi}:${lo}`;
  }

  const halves = working.split("::");
  if (halves.length > 2) return null;

  const parseGroups = (part: string): number[] | null => {
    if (!part) return [];
    const segs = part.split(":");
    const out: number[] = [];
    for (const s of segs) {
      if (!/^[0-9a-f]{1,4}$/.test(s)) return null;
      out.push(Number.parseInt(s, 16));
    }
    return out;
  };

  if (halves.length === 1) {
    const groups = parseGroups(halves[0]!);
    return groups && groups.length === 8 ? groups : null;
  }

  const left = parseGroups(halves[0]!);
  const right = parseGroups(halves[1]!);
  if (!left || !right) return null;
  const missing = 8 - left.length - right.length;
  if (missing < 1) return null;
  return [...left, ...new Array<number>(missing).fill(0), ...right];
}

export function isPrivateOrReservedIp(rawIp: string): boolean {
  const trimmed = (rawIp || "").trim().replace(/^\[|\]$/g, "");
  if (!trimmed) return true;

  const v4 = parseIpv4(trimmed);
  if (v4) {
    return isPrivateIpv4Tuple(v4);
  }

  const v6 = expandIpv6(trimmed);
  if (!v6) return true; // fail closed on unparseable IP

  const isAllZeroPrefix = (count: number) => v6.slice(0, count).every((g) => g === 0);

  // :: (unspecified) and ::1 (loopback)
  if (isAllZeroPrefix(7) && (v6[7] === 0 || v6[7] === 1)) return true;

  // IPv4-mapped ::ffff:0:0/96
  if (isAllZeroPrefix(5) && v6[5] === 0xffff) {
    const mapped: [number, number, number, number] = [
      (v6[6]! >> 8) & 0xff,
      v6[6]! & 0xff,
      (v6[7]! >> 8) & 0xff,
      v6[7]! & 0xff,
    ];
    return isPrivateIpv4Tuple(mapped);
  }

  // IPv4-translated ::ffff:0:0:0/96
  if (isAllZeroPrefix(4) && v6[4] === 0xffff && v6[5] === 0) {
    const mapped: [number, number, number, number] = [
      (v6[6]! >> 8) & 0xff,
      v6[6]! & 0xff,
      (v6[7]! >> 8) & 0xff,
      v6[7]! & 0xff,
    ];
    return isPrivateIpv4Tuple(mapped);
  }

  // IPv4-compatible ::/96
  if (isAllZeroPrefix(6) && (v6[6] !== 0 || v6[7] !== 0)) {
    const mapped: [number, number, number, number] = [
      (v6[6]! >> 8) & 0xff,
      v6[6]! & 0xff,
      (v6[7]! >> 8) & 0xff,
      v6[7]! & 0xff,
    ];
    return isPrivateIpv4Tuple(mapped);
  }

  // NAT64 64:ff9b::/96
  if (v6[0] === 0x0064 && v6[1] === 0xff9b && v6[2] === 0 && v6[3] === 0 && v6[4] === 0 && v6[5] === 0) {
    const mapped: [number, number, number, number] = [
      (v6[6]! >> 8) & 0xff,
      v6[6]! & 0xff,
      (v6[7]! >> 8) & 0xff,
      v6[7]! & 0xff,
    ];
    return isPrivateIpv4Tuple(mapped);
  }

  const first = v6[0]!;
  if ((first & 0xfe00) === 0xfc00) return true; // fc00::/7 ULA
  if ((first & 0xffc0) === 0xfe80) return true; // fe80::/10 link-local
  if ((first & 0xffc0) === 0xfec0) return true; // fec0::/10 site-local
  if ((first & 0xff00) === 0xff00) return true; // ff00::/8 multicast
  if (first === 0x2001 && v6[1] === 0x0db8) return true; // 2001:db8::/32 documentation
  return false;
}

async function assertDnsPublicHost(parsed: URL): Promise<void> {
  const host = parsed.hostname.replace(/^\[|\]$/g, "");
  if (updaterRuntime.allowLoopbackHttp && isLoopbackHostname(host)) {
    return;
  }
  if (parseIpv4(host) || expandIpv6(host)) {
    if (isPrivateOrReservedIp(host)) {
      throw new Error(`ssrf_blocked_ip:${host}`);
    }
    return;
  }
  const records = await updaterRuntime.dnsLookup(host);
  if (!Array.isArray(records) || records.length === 0) {
    throw new Error(`dns_lookup_empty:${host}`);
  }
  for (const rec of records) {
    if (isPrivateOrReservedIp(rec.address)) {
      throw new Error(`ssrf_blocked_dns:${host}->${rec.address}`);
    }
  }
}

async function readStreamWithCap(res: Response, maxBytes: number): Promise<Uint8Array> {
  const contentLength = res.headers.get("content-length");
  if (contentLength !== null && contentLength.trim() !== "") {
    const declared = Number(contentLength);
    if (Number.isFinite(declared) && declared > maxBytes) {
      throw new Error(`bundle_wire_too_large:${declared}`);
    }
  }

  if (!res.body) {
    const arr = new Uint8Array(await res.arrayBuffer());
    if (arr.byteLength > maxBytes) {
      throw new Error(`bundle_wire_too_large:${arr.byteLength}`);
    }
    return arr;
  }

  const reader = res.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (value && value.byteLength > 0) {
        total += value.byteLength;
        if (total > maxBytes) {
          await reader.cancel().catch(() => {});
          throw new Error(`bundle_wire_too_large:${total}`);
        }
        chunks.push(value);
      }
    }
  } finally {
    reader.releaseLock();
  }
  return Buffer.concat(chunks, total);
}

async function fetchBundleBytesFromUrl(
  initialUrl: string,
  expectedVersion: string,
): Promise<Uint8Array> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), DOWNLOAD_TIMEOUT_MS);
  try {
    let currentUrl = initialUrl;
    for (let hop = 0; hop <= MAX_REDIRECT_HOPS; hop++) {
      if (!isAllowedBundleUrl(currentUrl)) {
        throw new Error(`bundle_url_not_allowed:${currentUrl}`);
      }
      const parsed = new URL(currentUrl);
      await assertDnsPublicHost(parsed);

      const res = await fetch(currentUrl, {
        method: "GET",
        redirect: "manual",
        headers: {
          accept: "application/octet-stream, */*",
          "user-agent": `TokenMatrix-OrcaWallet/${expectedVersion}`,
        },
        signal: controller.signal,
      });

      if (res.status >= 300 && res.status < 400) {
        const location = res.headers.get("location");
        if (res.body) {
          await res.body.cancel().catch(() => {});
        }
        if (!location) {
          throw new Error(`bundle_redirect_missing_location:${res.status}`);
        }
        if (hop === MAX_REDIRECT_HOPS) {
          throw new Error("bundle_too_many_redirects");
        }
        currentUrl = new URL(location, currentUrl).toString();
        continue;
      }

      if (res.status !== 200) {
        if (res.body) {
          await res.body.cancel().catch(() => {});
        }
        throw new Error(`bundle_http_status:${res.status}`);
      }

      return await readStreamWithCap(res, MAX_BUNDLE_COMPRESSED_BYTES);
    }
    throw new Error("bundle_too_many_redirects");
  } finally {
    clearTimeout(timer);
  }
}

export function gunzipWithLimit(
  compressed: Uint8Array,
  maxUncompressedBytes = MAX_BUNDLE_UNCOMPRESSED_BYTES,
): Promise<Uint8Array> {
  return new Promise((resolve, reject) => {
    const gunzip = zlib.createGunzip();
    const chunks: Uint8Array[] = [];
    let total = 0;
    let settled = false;

    const fail = (err: Error) => {
      if (settled) return;
      settled = true;
      try {
        gunzip.destroy();
      } catch {
        // ignore destroy error
      }
      reject(err);
    };

    gunzip.on("data", (chunk: Uint8Array) => {
      if (settled) return;
      total += chunk.byteLength;
      if (total > maxUncompressedBytes) {
        fail(new Error(`bundle_uncompressed_too_large:${total}`));
        return;
      }
      chunks.push(chunk);
    });

    gunzip.on("error", (err: Error) => {
      fail(err);
    });

    gunzip.on("end", () => {
      if (settled) return;
      settled = true;
      resolve(Buffer.concat(chunks, total));
    });

    // Feed compressed bytes in bounded slices so a gzip bomb triggers the cap mid-stream.
    const SLICE_SIZE = 16 * 1024;
    for (let offset = 0; offset < compressed.byteLength; offset += SLICE_SIZE) {
      if (settled) return;
      const slice = compressed.subarray(offset, Math.min(compressed.byteLength, offset + SLICE_SIZE));
      gunzip.write(slice);
    }
    if (!settled) {
      gunzip.end();
    }
  });
}

function isSafeBundleFilePath(rawPath: string): boolean {
  if (typeof rawPath !== "string" || !rawPath) return false;
  if (rawPath.includes("\\") || rawPath.startsWith("/") || rawPath.includes("..")) return false;
  if (!BUNDLE_FILE_PATH_RE.test(rawPath)) return false;

  const segments = rawPath.split("/");
  for (const seg of segments) {
    if (!seg || seg.startsWith(".")) return false;
    const rawBase = seg.split(".")[0]!;
    if (
      (FORBIDDEN_PATH_SEGMENTS as readonly string[]).includes(seg) ||
      (FORBIDDEN_PATH_SEGMENTS as readonly string[]).includes(rawBase)
    ) {
      return false;
    }
    if (Object.prototype.hasOwnProperty.call(WINDOWS_RESERVED_NAMES, rawBase.toUpperCase())) {
      return false;
    }
  }
  return true;
}

function hasNonEmptyValue(val: unknown): boolean {
  if (val === undefined || val === null) return false;
  if (Array.isArray(val)) return val.length > 0;
  if (typeof val === "object") return Object.keys(val as Record<string, unknown>).length > 0;
  return Boolean(val);
}

function hasPngMagic(bytes: Uint8Array): boolean {
  if (bytes.byteLength < PNG_MAGIC.length) return false;
  for (let i = 0; i < PNG_MAGIC.length; i++) {
    if (bytes[i] !== PNG_MAGIC[i]) return false;
  }
  return true;
}

export function validateBundleJson(
  uncompressedBytes: Uint8Array,
  expectedVersion: string,
  compressedMeta: { sha256: string; compressedSize: number },
): VerifiedBundle {
  if (!isValidStableSemver(expectedVersion)) {
    throw new Error(`bundle_invalid_expected_version:${expectedVersion}`);
  }
  if (uncompressedBytes.byteLength > MAX_BUNDLE_UNCOMPRESSED_BYTES) {
    throw new Error(`bundle_uncompressed_too_large:${uncompressedBytes.byteLength}`);
  }

  let parsed: unknown;
  try {
    parsed = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(uncompressedBytes));
  } catch {
    throw new Error("bundle_invalid_json");
  }

  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new Error("bundle_invalid_root");
  }
  const obj = parsed as Record<string, unknown>;
  if (obj.schemaVersion !== 1) {
    throw new Error(`bundle_unsupported_schema:${String(obj.schemaVersion)}`);
  }
  if (obj.pluginId !== "wallet") {
    throw new Error(`bundle_invalid_plugin_id:${String(obj.pluginId)}`);
  }
  if (obj.version !== expectedVersion) {
    throw new Error(`bundle_version_mismatch:${String(obj.version)}!=${expectedVersion}`);
  }
  const minOrca = normalizeMinOrca(obj.minOrca);
  if (!minOrca) {
    throw new Error(`bundle_invalid_min_orca:${String(obj.minOrca)}`);
  }
  if (!Array.isArray(obj.files) || obj.files.length === 0 || obj.files.length > MAX_BUNDLE_FILES) {
    throw new Error(`bundle_invalid_files_count:${Array.isArray(obj.files) ? obj.files.length : -1}`);
  }

  const seenLower = new Set<string>();
  const byPath = new Map<string, VerifiedBundleFile>();
  const files: VerifiedBundleFile[] = [];
  let totalDecodedBytes = 0;

  for (const rawEntry of obj.files) {
    if (!rawEntry || typeof rawEntry !== "object" || Array.isArray(rawEntry)) {
      throw new Error("bundle_invalid_file_entry");
    }
    const entry = rawEntry as Record<string, unknown>;
    const filePath = entry.path;
    if (typeof filePath !== "string" || !isSafeBundleFilePath(filePath)) {
      throw new Error(`bundle_disallowed_path:${String(filePath)}`);
    }
    const lower = filePath.toLowerCase();
    if (seenLower.has(lower)) {
      throw new Error(`bundle_duplicate_path:${filePath}`);
    }
    seenLower.add(lower);

    const declaredSize = entry.size;
    if (
      typeof declaredSize !== "number" ||
      !Number.isSafeInteger(declaredSize) ||
      declaredSize < 0 ||
      declaredSize > MAX_BUNDLE_SINGLE_FILE_BYTES
    ) {
      throw new Error(`bundle_invalid_file_size:${filePath}`);
    }

    const declaredHash = entry.sha256;
    if (typeof declaredHash !== "string" || !SHA256_HEX_RE.test(declaredHash)) {
      throw new Error(`bundle_invalid_file_sha256:${filePath}`);
    }

    const rawB64 = entry.base64;
    if (typeof rawB64 !== "string") {
      throw new Error(`bundle_invalid_base64:${filePath}`);
    }
    const decoded = decodeStrictBase64(rawB64);
    if (!decoded) {
      throw new Error(`bundle_non_canonical_base64:${filePath}`);
    }
    if (decoded.byteLength !== declaredSize) {
      throw new Error(`bundle_file_size_mismatch:${filePath}`);
    }
    totalDecodedBytes += decoded.byteLength;
    if (totalDecodedBytes > MAX_BUNDLE_DECODED_TOTAL_BYTES) {
      throw new Error(`bundle_decoded_total_too_large:${totalDecodedBytes}`);
    }
    if (sha256Hex(decoded) !== declaredHash) {
      throw new Error(`bundle_file_hash_mismatch:${filePath}`);
    }
    if (lower.endsWith(".png") && !hasPngMagic(decoded)) {
      throw new Error(`bundle_invalid_png_magic:${filePath}`);
    }

    const verifiedFile: VerifiedBundleFile = {
      path: filePath,
      size: declaredSize,
      sha256: declaredHash,
      bytes: decoded,
    };
    files.push(verifiedFile);
    byPath.set(filePath, verifiedFile);
  }

  // Required manifest & semantic validation
  const manifestFile = byPath.get("orca-plugin.json");
  if (!manifestFile) {
    throw new Error("bundle_missing_manifest");
  }
  if (
    manifestFile.bytes.byteLength >= 3 &&
    manifestFile.bytes[0] === 0xef &&
    manifestFile.bytes[1] === 0xbb &&
    manifestFile.bytes[2] === 0xbf
  ) {
    throw new Error("bundle_manifest_utf8_bom");
  }

  let manifest: Record<string, unknown>;
  try {
    const parsedManifest = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(manifestFile.bytes));
    if (!parsedManifest || typeof parsedManifest !== "object" || Array.isArray(parsedManifest)) {
      throw new Error("not_object");
    }
    manifest = parsedManifest as Record<string, unknown>;
  } catch {
    throw new Error("bundle_manifest_invalid_json");
  }

  if (manifest.manifestVersion !== 2) {
    throw new Error(`bundle_manifest_version:${String(manifest.manifestVersion)}`);
  }
  if (manifest.id !== "wallet") {
    throw new Error(`bundle_manifest_id:${String(manifest.id)}`);
  }
  if (manifest.version !== expectedVersion) {
    throw new Error(`bundle_manifest_version_mismatch:${String(manifest.version)}`);
  }
  if (manifest.execution !== "trusted-worker") {
    throw new Error(`bundle_manifest_execution:${String(manifest.execution)}`);
  }
  if (manifest.main !== "src/worker.ts") {
    throw new Error(`bundle_manifest_main:${String(manifest.main)}`);
  }

  const caps = manifest.capabilities;
  if (!Array.isArray(caps) || caps.length === 0) {
    throw new Error("bundle_manifest_empty_capabilities");
  }
  for (const cap of caps) {
    const kind =
      cap && typeof cap === "object" && !Array.isArray(cap) && "kind" in cap ? cap.kind : undefined;
    if (
      typeof kind !== "string" ||
      !Object.prototype.hasOwnProperty.call(ALLOWED_CAPABILITY_KINDS, kind)
    ) {
      throw new Error(`bundle_manifest_disallowed_capability:${JSON.stringify(cap)}`);
    }
  }

  const contributes =
    manifest.contributes && typeof manifest.contributes === "object" && !Array.isArray(manifest.contributes)
      ? (manifest.contributes as Record<string, unknown>)
      : {};
  for (const forbiddenKey of FORBIDDEN_CONTRIBUTES_KEYS) {
    if (hasNonEmptyValue(contributes[forbiddenKey])) {
      throw new Error(`bundle_manifest_forbidden_contributes:${forbiddenKey}`);
    }
  }
  if (Array.isArray(contributes.commands)) {
    for (const cmd of contributes.commands) {
      if (cmd && typeof cmd === "object" && "replaces" in cmd && hasNonEmptyValue(cmd.replaces)) {
        throw new Error("bundle_manifest_command_replaces_forbidden");
      }
    }
  }

  // Verify all required manifest-referenced files are present in bundle
  const workerFile = byPath.get("src/worker.ts");
  if (!workerFile) {
    throw new Error("bundle_missing_worker_main");
  }
  if (Array.isArray(contributes.panels)) {
    for (const panel of contributes.panels) {
      if (panel && typeof panel === "object" && "entry" in panel && typeof panel.entry === "string") {
        if (!byPath.has(panel.entry)) {
          throw new Error(`bundle_missing_panel_entry:${panel.entry}`);
        }
      }
    }
  }
  if (typeof manifest.icon === "string" && manifest.icon.trim() && !byPath.has(manifest.icon.trim())) {
    throw new Error(`bundle_missing_icon:${manifest.icon}`);
  }

  // 3-way version lockstep inside src/worker.ts
  const workerText = new TextDecoder("utf-8", { fatal: true }).decode(workerFile.bytes);
  const expectedConst = `const PLUGIN_VERSION = "${expectedVersion}";`;
  if (!workerText.includes(expectedConst)) {
    throw new Error("bundle_worker_version_lockstep_failed");
  }

  return {
    version: expectedVersion,
    minOrca,
    publishedAt: typeof obj.publishedAt === "string" ? obj.publishedAt : "",
    sha256: compressedMeta.sha256,
    compressedSize: compressedMeta.compressedSize,
    files,
  };
}

function normalizeOriginOnly(raw: string): string | null {
  try {
    const parsed = new URL(raw.trim());
    return `${parsed.protocol}//${parsed.host}`;
  } catch {
    return null;
  }
}

export async function downloadVerifiedBundle(
  params: DownloadBundleParams,
): Promise<VerifiedBundle> {
  const { expectedVersion, expectedSha256, expectedSize, signatureKeyId, signature, apiOrigin } = params;

  if (!isValidStableSemver(expectedVersion)) {
    throw new Error(`invalid_target_version:${expectedVersion}`);
  }
  const normalizedSha256 = (expectedSha256 || "").trim().toLowerCase();
  if (!SHA256_HEX_RE.test(normalizedSha256)) {
    throw new Error("invalid_expected_sha256");
  }
  if (
    expectedSize !== undefined &&
    (!Number.isSafeInteger(expectedSize) || expectedSize <= 0 || expectedSize > MAX_BUNDLE_COMPRESSED_BYTES)
  ) {
    throw new Error("invalid_expected_size");
  }

  // Hard-pinned self-update origin lock: never trust orca.settings / handoff.json for code updates.
  const effectiveOrigin = normalizeOriginOnly(apiOrigin);
  if (!effectiveOrigin || effectiveOrigin !== updaterRuntime.updateOrigin) {
    throw new Error("update_origin_mismatch");
  }

  // Deterministic primary URL + deduplicated allowlisted fallbacks.
  const primaryUrl = `${updaterRuntime.updateOrigin}/api/downloads/orca-wallet/bundle/${expectedVersion}`;
  const candidateUrls: string[] = [primaryUrl];
  const seenUrls = new Set<string>([primaryUrl]);

  if (Array.isArray(params.fallbackUrls)) {
    for (const rawFallback of params.fallbackUrls) {
      if (typeof rawFallback !== "string") continue;
      const trimmed = rawFallback.trim();
      if (!trimmed || seenUrls.has(trimmed)) continue;
      if (!isAllowedBundleUrl(trimmed)) continue;
      seenUrls.add(trimmed);
      candidateUrls.push(trimmed);
    }
  }

  let lastErr: Error | null = null;
  for (const url of candidateUrls) {
    try {
      const compressed = await fetchBundleBytesFromUrl(url, expectedVersion);
      if (expectedSize !== undefined && compressed.byteLength !== expectedSize) {
        throw new Error(`bundle_size_mismatch:${compressed.byteLength}!=${expectedSize}`);
      }
      const actualSha256 = sha256Hex(compressed);
      if (actualSha256 !== normalizedSha256) {
        throw new Error(`bundle_sha256_mismatch:${actualSha256}`);
      }
      const sigOk = verifyBundleSignature({
        version: expectedVersion,
        sha256: actualSha256,
        size: compressed.byteLength,
        keyId: signatureKeyId,
        signature,
      });
      if (!sigOk) {
        throw new Error("bundle_signature_invalid");
      }

      const uncompressed = await gunzipWithLimit(compressed, MAX_BUNDLE_UNCOMPRESSED_BYTES);
      return validateBundleJson(uncompressed, expectedVersion, {
        sha256: actualSha256,
        compressedSize: compressed.byteLength,
      });
    } catch (err) {
      lastErr = err instanceof Error ? err : new Error(String(err));
    }
  }

  throw lastErr ?? new Error("bundle_download_failed");
}

function normalizePathForCompare(p: string): string {
  const normalized = path.normalize(p);
  return updaterRuntime.platform() === "win32" ? normalized.toLowerCase() : normalized;
}

export function pathsPointToSameLocation(a: string, b: string): boolean {
  if (!a || !b) return false;
  try {
    const ra = fs.existsSync(a) ? fs.realpathSync(a) : path.resolve(a);
    const rb = fs.existsSync(b) ? fs.realpathSync(b) : path.resolve(b);
    return normalizePathForCompare(ra) === normalizePathForCompare(rb);
  } catch {
    return normalizePathForCompare(path.resolve(a)) === normalizePathForCompare(path.resolve(b));
  }
}

function assertNotSymlinkOrJunction(targetPath: string): void {
  if (!fs.existsSync(targetPath)) return;
  const st = fs.lstatSync(targetPath);
  if (st.isSymbolicLink()) {
    throw new Error(`unsafe_symlink:${targetPath}`);
  }
  const parent = path.dirname(targetPath);
  const expectedCanonical = path.join(fs.realpathSync(parent), path.basename(targetPath));
  const actualCanonical = fs.realpathSync(targetPath);
  if (normalizePathForCompare(actualCanonical) !== normalizePathForCompare(expectedCanonical)) {
    throw new Error(`unsafe_reparse_point:${targetPath}`);
  }
}

function enforceDirMode(dirPath: string): void {
  if (updaterRuntime.platform() !== "win32") {
    try {
      fs.chmodSync(dirPath, 0o700);
    } catch {
      // ignore chmod failure on special filesystems
    }
  }
}

function enforceFileMode(filePath: string): void {
  if (updaterRuntime.platform() !== "win32") {
    try {
      fs.chmodSync(filePath, 0o600);
    } catch {
      // ignore chmod failure on special filesystems
    }
  }
}

function getErrorCode(err: unknown): string {
  if (err && typeof err === "object" && "code" in err && typeof err.code === "string") {
    return err.code;
  }
  return "";
}

function isPidDead(pid: number): boolean {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return false;
  } catch (err) {
    return getErrorCode(err) === "ESRCH";
  }
}

function acquireUpdateLock(lockPath: string): () => void {
  const nowMs = updaterRuntime.now();
  const payload = JSON.stringify({
    pid: process.pid,
    owner: "worker",
    startedAtMs: nowMs,
  });

  const tryCreate = (): boolean => {
    try {
      const fd = fs.openSync(lockPath, "wx", 0o600);
      try {
        fs.writeSync(fd, payload);
      } finally {
        fs.closeSync(fd);
      }
      enforceFileMode(lockPath);
      return true;
    } catch (err) {
      if (getErrorCode(err) === "EEXIST") return false;
      throw err;
    }
  };

  if (!tryCreate()) {
    // Check if existing lock is stale (> 120s) or owned by a dead process
    let stale = false;
    try {
      const raw = fs.readFileSync(lockPath, "utf8");
      const existing = JSON.parse(raw) as { pid?: number; startedAtMs?: number };
      const age =
        typeof existing.startedAtMs === "number" && Number.isFinite(existing.startedAtMs)
          ? nowMs - existing.startedAtMs
          : Number.POSITIVE_INFINITY;
      if (age > UPDATE_LOCK_STALE_MS) {
        stale = true;
      } else if (typeof existing.pid === "number" && existing.pid !== process.pid && isPidDead(existing.pid)) {
        stale = true;
      }
    } catch {
      try {
        const st = fs.statSync(lockPath);
        if (nowMs - st.mtimeMs > UPDATE_LOCK_STALE_MS) {
          stale = true;
        }
      } catch {
        stale = true;
      }
    }

    if (!stale) {
      throw new Error("update_lock_busy");
    }
    try {
      fs.unlinkSync(lockPath);
    } catch {
      // ignore race
    }
    if (!tryCreate()) {
      throw new Error("update_lock_busy");
    }
  }

  return () => {
    try {
      fs.unlinkSync(lockPath);
    } catch {
      // ignore unlock error
    }
  };
}

function sweepStaleWorkDirs(baseDir: string): void {
  const nowMs = updaterRuntime.now();
  let entries: string[];
  try {
    entries = fs.readdirSync(baseDir);
  } catch {
    return;
  }
  for (const name of entries) {
    if (!name.startsWith(".staging-") && !name.startsWith(".backup-")) continue;
    const full = path.join(baseDir, name);
    try {
      const st = fs.lstatSync(full);
      if (nowMs - st.mtimeMs > STALE_WORK_DIR_MS) {
        fs.rmSync(full, { recursive: true, force: true });
      }
    } catch {
      // best-effort cleanup
    }
  }
}

async function renameWithWindowsRetry(oldPath: string, newPath: string): Promise<void> {
  let lastErr: unknown = null;
  for (let attempt = 0; attempt <= SWAP_RETRY_BACKOFF_MS.length; attempt++) {
    try {
      updaterRuntime.renameSync(oldPath, newPath);
      return;
    } catch (err) {
      lastErr = err;
      const code = getErrorCode(err);
      if (
        !Object.prototype.hasOwnProperty.call(RETRYABLE_RENAME_CODES, code) ||
        attempt === SWAP_RETRY_BACKOFF_MS.length
      ) {
        throw err;
      }
      await updaterRuntime.sleep(SWAP_RETRY_BACKOFF_MS[attempt]!);
    }
  }
  throw lastErr;
}

export async function stageAndSwapPluginDir(
  bundle: VerifiedBundle,
  baseDirOverride?: string,
): Promise<{ currentDir: string }> {
  const baseDir = baseDirOverride ?? updaterRuntime.pluginBaseDir();
  const parentDir = path.dirname(baseDir);
  const currentDir = path.join(baseDir, "current");

  // Check ancestors before creating or touching anything
  assertNotSymlinkOrJunction(parentDir);
  assertNotSymlinkOrJunction(baseDir);
  assertNotSymlinkOrJunction(currentDir);

  if (!fs.existsSync(parentDir)) {
    fs.mkdirSync(parentDir, { recursive: true, mode: 0o700 });
  }
  enforceDirMode(parentDir);
  assertNotSymlinkOrJunction(parentDir);

  if (!fs.existsSync(baseDir)) {
    fs.mkdirSync(baseDir, { recursive: true, mode: 0o700 });
  }
  enforceDirMode(baseDir);
  assertNotSymlinkOrJunction(baseDir);

  const lockPath = path.join(baseDir, ".update.lock");
  const releaseLock = acquireUpdateLock(lockPath);

  const rand8 = crypto.randomBytes(4).toString("hex");
  const stagingDir = path.join(baseDir, `.staging-${bundle.version}-${process.pid}-${rand8}`);
  const backupDir = path.join(baseDir, `.backup-${process.pid}-${rand8}`);

  try {
    sweepStaleWorkDirs(baseDir);

    fs.mkdirSync(stagingDir, { recursive: true, mode: 0o700 });
    enforceDirMode(stagingDir);

    for (const file of bundle.files) {
      const destPath = path.join(stagingDir, ...file.path.split("/"));
      const destDir = path.dirname(destPath);
      if (!fs.existsSync(destDir)) {
        fs.mkdirSync(destDir, { recursive: true, mode: 0o700 });
        enforceDirMode(destDir);
      }
      fs.writeFileSync(destPath, file.bytes, { mode: 0o600 });
      enforceFileMode(destPath);
    }

    // Re-check currentDir right before swap
    assertNotSymlinkOrJunction(currentDir);
    const hadCurrent = fs.existsSync(currentDir);

    if (hadCurrent) {
      await renameWithWindowsRetry(currentDir, backupDir);
    }

    try {
      await renameWithWindowsRetry(stagingDir, currentDir);
    } catch (swapErr) {
      if (hadCurrent) {
        try {
          await renameWithWindowsRetry(backupDir, currentDir);
        } catch {
          // rollback best-effort; original error still thrown
        }
      }
      try {
        fs.rmSync(stagingDir, { recursive: true, force: true });
      } catch {
        // best-effort cleanup
      }
      throw swapErr;
    }

    // Success: best-effort remove backup directory
    if (hadCurrent) {
      try {
        fs.rmSync(backupDir, { recursive: true, force: true });
      } catch {
        // best-effort cleanup (Windows may still hold file handles briefly; next run sweeps it)
      }
    }

    return { currentDir };
  } catch (err) {
    try {
      if (fs.existsSync(stagingDir)) {
        fs.rmSync(stagingDir, { recursive: true, force: true });
      }
    } catch {
      // best-effort cleanup
    }
    throw err;
  } finally {
    releaseLock();
  }
}

export function isGuiOrcaBinary(candidatePath: string): boolean {
  if (!candidatePath) return true;
  const normalized = candidatePath.replace(/\\/g, "/");
  if (normalized.includes("/Contents/MacOS/")) {
    return true;
  }
  const dir = path.dirname(candidatePath);
  if (
    fs.existsSync(path.join(dir, "resources", "app.asar")) ||
    fs.existsSync(path.join(dir, "resources", "app"))
  ) {
    return true;
  }
  return false;
}

export interface ResolvedOrcaCli {
  command: string;
  prefixArgs: string[];
}

function collectRuntimeRelativeCandidates(
  startDirs: readonly string[],
  plat: string,
): string[] {
  const out: string[] = [];
  for (const startDir of startDirs) {
    if (!startDir) continue;
    let cur = path.resolve(startDir);
    for (let depth = 0; depth < 8; depth++) {
      if (plat === "darwin") {
        if (cur.endsWith(".app")) {
          out.push(path.join(cur, "Contents", "Resources", "bin", "orca"));
        }
        out.push(
          path.join(cur, "Resources", "bin", "orca"),
          path.join(cur, "resources", "bin", "orca"),
          path.join(cur, "bin", "orca"),
        );
      } else if (plat === "win32") {
        out.push(
          path.join(cur, "resources", "bin", "orca.exe"),
          path.join(cur, "resources", "bin", "orca.cmd"),
          path.join(cur, "bin", "orca.exe"),
          path.join(cur, "bin", "orca.cmd"),
        );
      } else {
        out.push(
          path.join(cur, "resources", "bin", "orca"),
          path.join(cur, "bin", "orca"),
        );
      }
      const next = path.dirname(cur);
      if (next === cur) break;
      cur = next;
    }
  }
  return out;
}

export function resolveLocalOrcaCli(options?: {
  cwd?: string;
  execPath?: string;
  platform?: string;
  env?: Record<string, string | undefined>;
  homedir?: string;
}): ResolvedOrcaCli | null {
  const plat = options?.platform ?? updaterRuntime.platform();
  const env = options?.env ?? process.env;
  const home = options?.homedir ?? os.homedir();
  const cwd = options?.cwd ?? process.cwd();
  const execDir = path.dirname(options?.execPath ?? process.execPath);

  const candidates: string[] = [
    ...collectRuntimeRelativeCandidates([cwd, execDir], plat),
  ];

  if (plat === "darwin") {
    candidates.push(
      "/Applications/Orca.app/Contents/Resources/bin/orca",
      path.join(home, "Applications", "Orca.app", "Contents", "Resources", "bin", "orca"),
      "/opt/homebrew/bin/orca",
      "/usr/local/bin/orca",
      path.join(home, ".local", "bin", "orca"),
    );
  } else if (plat === "win32") {
    const lad = env.LOCALAPPDATA || path.join(home, "AppData", "Local");
    const pf = env.ProgramFiles || "C:\\Program Files";
    candidates.push(
      path.join(lad, "Programs", "Orca", "resources", "bin", "orca.exe"),
      path.join(lad, "Programs", "Orca", "resources", "bin", "orca.cmd"),
      path.join(lad, "Orca", "resources", "bin", "orca.exe"),
      path.join(pf, "Orca", "resources", "bin", "orca.exe"),
      path.join(pf, "Orca", "resources", "bin", "orca.cmd"),
      path.join(home, ".local", "bin", "orca.exe"),
    );
  } else {
    candidates.push(
      path.join(home, ".local", "bin", "orca"),
      "/usr/local/bin/orca",
      "/usr/bin/orca",
    );
  }

  const pathEnv = env.PATH || env.Path || "";
  if (pathEnv) {
    const delim = plat === "win32" ? ";" : ":";
    for (const rawDir of pathEnv.split(delim)) {
      const dir = rawDir.trim();
      if (!dir) continue;
      if (plat === "win32") {
        candidates.push(path.join(dir, "orca.exe"), path.join(dir, "orca.cmd"));
      } else {
        candidates.push(path.join(dir, "orca"));
      }
    }
  }

  const seen = new Set<string>();
  for (const cand of candidates) {
    const key = plat === "win32" ? cand.toLowerCase() : cand;
    if (seen.has(key)) continue;
    seen.add(key);

    try {
      if (!fs.existsSync(cand)) continue;
      if (!fs.statSync(cand).isFile()) continue;
      if (isGuiOrcaBinary(cand)) continue;

      if (plat === "win32" && cand.toLowerCase().endsWith(".cmd")) {
        return {
          command: env.ComSpec || "cmd.exe",
          prefixArgs: ["/d", "/s", "/c", cand],
        };
      }
      return { command: cand, prefixArgs: [] };
    } catch {
      continue;
    }
  }
  return null;
}

export function runOrcaCliJson(
  args: readonly string[],
  options?: { timeoutMs?: number },
): Promise<{ ok: boolean; stdout: string }> {
  const cli = resolveLocalOrcaCli();
  if (!cli) return Promise.resolve({ ok: false, stdout: "" });
  return new Promise((resolve) => {
    execFile(
      cli.command,
      [...cli.prefixArgs, ...args],
      { timeout: options?.timeoutMs ?? 25_000, windowsHide: true },
      (err, stdout) => {
        resolve({ ok: !err, stdout: stdout || "" });
      },
    );
  });
}

// Detached reload of `local.wallet` so Orca cleanly terminates and reloads this worker
// AFTER the IPC response has flushed. NEVER passes `--approve`.
export function spawnDetachedOrcaUpdate(pluginKey: string): boolean {
  if (pluginKey !== "local.wallet") return false;
  const cli = resolveLocalOrcaCli();
  if (!cli) return false;
  try {
    const child = spawn(
      cli.command,
      [...cli.prefixArgs, "plugin", "update", "local.wallet", "--json"],
      {
        detached: true,
        stdio: "ignore",
        windowsHide: true,
      },
    );
    child.unref();
    return true;
  } catch {
    return false;
  }
}
