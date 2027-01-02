import { platformMatches } from "./paths.mjs";
import { snapshotBlocks } from "./snapshot.mjs";
import { setupFilesBlocks } from "./setup-files.mjs";
import { setupEnvBlocks } from "./setup-env.mjs";
import { setupRuntimeBlocks } from "./setup-runtime.mjs";
import { mockServerBlocks } from "./mock-server.mjs";
import { mediaPaginationBlock } from "./media-pagination.mjs";
import { mediaV2Block } from "./media-v2.mjs";
import { verifyAutoBlocks } from "./verify-auto.mjs";

const VALID_PHASES = new Set(["setup", "verifyAuto", "cleanup"]);
const VALID_PLATFORMS = new Set(["windows", "macos", "linux"]);

const ALL_BLOCK_DEFS = [
  ...snapshotBlocks,
  ...setupFilesBlocks,
  ...setupEnvBlocks,
  ...setupRuntimeBlocks,
  ...mockServerBlocks,
  ...verifyAutoBlocks,
  mediaPaginationBlock,
  mediaV2Block,
];

export const BLOCKS = new Map();

for (const block of ALL_BLOCK_DEFS) {
  if (!block || typeof block.name !== "string" || !block.name.trim()) {
    throw new Error("积木注册失败：存在缺少有效 name 的积木定义");
  }
  if (BLOCKS.has(block.name)) {
    throw new Error(`积木注册失败：重复的积木名称 "${block.name}"`);
  }
  if (!Array.isArray(block.phases) || block.phases.length === 0) {
    throw new Error(`积木 "${block.name}" 缺少有效的 phases 数组`);
  }
  if (typeof block.validate !== "function" || typeof block.run !== "function") {
    throw new Error(`积木 "${block.name}" 必须实现 validate(params) 与 run(ctx, params)`);
  }
  BLOCKS.set(block.name, block);
}

export function listBlocks() {
  return Array.from(BLOCKS.values());
}

export function getBlock(name) {
  return BLOCKS.get(name) ?? null;
}

function extractCallParams(call) {
  const params = {};
  for (const [key, value] of Object.entries(call)) {
    if (key === "block" || key === "platforms") continue;
    params[key] = value;
  }
  return params;
}

export function validateBlockCall(phase, call) {
  const errors = [];
  if (!VALID_PHASES.has(phase)) {
    errors.push(`非法阶段 "${phase}"，必须为 setup | verifyAuto | cleanup`);
  }
  if (!call || typeof call !== "object" || Array.isArray(call)) {
    errors.push("积木调用项必须为对象");
    return errors;
  }
  if (typeof call.block !== "string" || !call.block.trim()) {
    errors.push("积木调用项缺少有效的 block 名称");
    return errors;
  }

  const block = BLOCKS.get(call.block);
  if (!block) {
    errors.push(`未注册的积木: "${call.block}"`);
    return errors;
  }

  if (VALID_PHASES.has(phase) && !block.phases.includes(phase)) {
    errors.push(
      `积木 "${block.name}" 不支持在阶段 "${phase}" 中执行（允许阶段: ${block.phases.join(", ")}）`
    );
  }

  if (call.platforms !== undefined) {
    if (!Array.isArray(call.platforms) || call.platforms.length === 0) {
      errors.push(`积木调用 "${block.name}" 的 platforms 必须为非空数组`);
    } else {
      for (const p of call.platforms) {
        if (!VALID_PLATFORMS.has(p)) {
          errors.push(`积木调用 "${block.name}" 包含无效平台 "${String(p)}"`);
        }
      }
    }
  }

  const params = extractCallParams(call);
  const paramErrors = block.validate(params);
  if (Array.isArray(paramErrors) && paramErrors.length > 0) {
    for (const msg of paramErrors) {
      errors.push(`[${block.name}] ${msg}`);
    }
  }

  return errors;
}

export async function runBlock(phase, call, ctx) {
  try {
    if (!call || typeof call !== "object" || Array.isArray(call)) {
      return { ok: false, detail: "积木调用项必须为对象" };
    }

    const block = BLOCKS.get(call.block);
    if (!block) {
      return { ok: false, detail: `未注册的积木: "${String(call.block)}"` };
    }

    if (!block.phases.includes(phase)) {
      return {
        ok: false,
        detail: `积木 "${block.name}" 不支持在阶段 "${phase}" 中执行`,
      };
    }

    const currentPlatform = ctx?.platform ?? process.platform;
    if (!platformMatches(block.platforms, currentPlatform)) {
      return {
        ok: true,
        skipped: true,
        detail: `跳过积木 ${block.name}: 仅适用于平台 [${block.platforms.join(", ")}]，当前平台为 ${currentPlatform}`,
      };
    }

    if (!platformMatches(call.platforms, currentPlatform)) {
      return {
        ok: true,
        skipped: true,
        detail: `跳过积木 ${block.name}: 用例限定平台 [${call.platforms.join(", ")}]，当前平台为 ${currentPlatform}`,
      };
    }

    const params = extractCallParams(call);
    const paramErrors = block.validate(params);
    if (Array.isArray(paramErrors) && paramErrors.length > 0) {
      return {
        ok: false,
        detail: `积木 "${block.name}" 参数校验失败: ${paramErrors.join("；")}`,
      };
    }

    const result = await block.run(ctx, params);
    if (!result || typeof result.ok !== "boolean") {
      return {
        ok: false,
        detail: `积木 "${block.name}" 返回格式无效`,
      };
    }
    return {
      ok: result.ok,
      detail: String(result.detail ?? ""),
      ...(result.skipped ? { skipped: true } : {}),
    };
  } catch (err) {
    return {
      ok: false,
      detail: `执行积木 "${String(call?.block)}" 异常: ${err?.message || String(err)}`,
    };
  }
}
