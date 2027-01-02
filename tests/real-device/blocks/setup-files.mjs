import fs from "node:fs";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { resolveFixturePath, resolvePathTemplate } from "./paths.mjs";

const VALID_CORRUPT_KINDS = new Set([
  "truncated-json",
  "invalid-toml",
  "utf8-bom",
  "corrupt-sqlite",
]);

function validatePathParam(params) {
  if (typeof params?.path !== "string" || !params.path.trim()) {
    return ["path 必须为非空字符串"];
  }
  return [];
}

export const writeFileBlock = {
  name: "write_file",
  phases: ["setup"],
  validate(params = {}) {
    const errors = validatePathParam(params);
    const hasFixture = typeof params.fixture === "string" && params.fixture.trim().length > 0;
    const hasContent = typeof params.content === "string";
    const hasCopyNode = params.copyNodeExecutable === true;

    if (params.fixture !== undefined && typeof params.fixture !== "string") {
      errors.push("fixture 必须为字符串");
    }
    if (params.content !== undefined && typeof params.content !== "string") {
      errors.push("content 必须为字符串");
    }
    if (
      params.copyNodeExecutable !== undefined &&
      typeof params.copyNodeExecutable !== "boolean"
    ) {
      errors.push("copyNodeExecutable 必须为布尔值");
    }
    if (params.executable !== undefined && typeof params.executable !== "boolean") {
      errors.push("executable 必须为布尔值");
    }
    if (
      params.expandGatewayUrl !== undefined &&
      typeof params.expandGatewayUrl !== "boolean"
    ) {
      errors.push("expandGatewayUrl 必须为布尔值");
    }
    const sourceCount = Number(hasFixture) + Number(hasContent) + Number(hasCopyNode);
    if (sourceCount !== 1) {
      errors.push("fixture、content 与 copyNodeExecutable 必须且只能提供其一");
    }
    return errors;
  },
  async run(ctx, params) {
    const targetPath = resolvePathTemplate(params.path, ctx);
    fs.rmSync(targetPath, { recursive: true, force: true });
    fs.mkdirSync(path.dirname(targetPath), { recursive: true });

    if (params.copyNodeExecutable) {
      fs.copyFileSync(process.execPath, targetPath);
      if (!ctx.isWindows) {
        fs.chmodSync(targetPath, 0o755);
      }
      return {
        ok: true,
        detail: `已写入原生单文件可执行占位程序 (无伴随包元数据): ${targetPath}`,
      };
    }

    const expandGatewayUrl = params.expandGatewayUrl === true;
    const gatewayUrl = expandGatewayUrl
      ? String(ctx.childEnv?.TOKEN_MATRIX_GATEWAY_URL || "https://token-matrix.com")
          .trim()
          .replace(/\/+$/, "")
      : "";

    if (params.fixture) {
      const fixturePath = resolveFixturePath(params.fixture, ctx);
      if (expandGatewayUrl) {
        const text = fs.readFileSync(fixturePath, "utf8").replaceAll("$GATEWAY_URL", gatewayUrl);
        fs.writeFileSync(targetPath, text, "utf8");
      } else {
        const bytes = fs.readFileSync(fixturePath);
        fs.writeFileSync(targetPath, bytes);
      }
      if (params.executable && !ctx.isWindows) {
        fs.chmodSync(targetPath, 0o755);
      }
      return {
        ok: true,
        detail: `已将夹具 ${params.fixture} 写入 ${targetPath}${expandGatewayUrl ? ` (gateway=${gatewayUrl})` : ""}`,
      };
    }

    const content = expandGatewayUrl
      ? params.content.replaceAll("$GATEWAY_URL", gatewayUrl)
      : params.content;
    fs.writeFileSync(targetPath, content, "utf8");
    if (params.executable && !ctx.isWindows) {
      fs.chmodSync(targetPath, 0o755);
    }
    return {
      ok: true,
      detail: `已写入文件 ${targetPath} (${Buffer.byteLength(content, "utf8")}B)`,
    };
  },
};

export const corruptFileBlock = {
  name: "corrupt_file",
  phases: ["setup"],
  validate(params = {}) {
    const errors = validatePathParam(params);
    if (typeof params.kind !== "string" || !VALID_CORRUPT_KINDS.has(params.kind)) {
      errors.push(
        `kind 必须为 ${Array.from(VALID_CORRUPT_KINDS).join(" | ")} 之一`
      );
    }
    return errors;
  },
  async run(ctx, params) {
    const targetPath = resolvePathTemplate(params.path, ctx);
    fs.mkdirSync(path.dirname(targetPath), { recursive: true });

    switch (params.kind) {
      case "truncated-json": {
        const payload = '{"theme":"dark","env":{"ANTHROPIC_BASE_URL":"https://broken';
        fs.writeFileSync(targetPath, payload, "utf8");
        break;
      }
      case "invalid-toml": {
        const payload = 'model_provider = "broken\n[unterminated_section\n= ???\n';
        fs.writeFileSync(targetPath, payload, "utf8");
        break;
      }
      case "utf8-bom": {
        let baseText = '{"theme":"dark","bomTest":true}\n';
        try {
          const stat = fs.lstatSync(targetPath);
          if (stat.isFile()) {
            baseText = fs.readFileSync(targetPath, "utf8").replace(/^\uFEFF/, "");
          }
        } catch {
          // File does not exist yet; use default JSON payload
        }
        fs.writeFileSync(targetPath, `\uFEFF${baseText}`, "utf8");
        break;
      }
      case "corrupt-sqlite": {
        const payload = Buffer.concat([
          Buffer.from("NOT_A_VALID_SQLITE_DATABASE_FILE_CORRUPTED_HEADER", "ascii"),
          Buffer.from([0x00, 0xff]),
        ]);
        fs.writeFileSync(targetPath, payload);
        break;
      }
    }

    return {
      ok: true,
      detail: `已按 ${params.kind} 损坏文件: ${targetPath}`,
    };
  },
};

export const deleteFileBlock = {
  name: "delete_file",
  phases: ["setup"],
  validate(params = {}) {
    return validatePathParam(params);
  },
  async run(ctx, params) {
    const targetPath = resolvePathTemplate(params.path, ctx);
    let existed = true;
    try {
      fs.lstatSync(targetPath);
    } catch (err) {
      if (err && err.code === "ENOENT") {
        existed = false;
      } else {
        throw err;
      }
    }

    if (!existed) {
      return {
        ok: true,
        detail: `目标原就不存在 (originally absent): ${targetPath}`,
      };
    }

    fs.rmSync(targetPath, { recursive: true, force: true });
    return {
      ok: true,
      detail: `已删除: ${targetPath}`,
    };
  },
};

export const setReadonlyBlock = {
  name: "set_readonly",
  phases: ["setup"],
  validate(params = {}) {
    const errors = validatePathParam(params);
    if (typeof params.readonly !== "boolean") {
      errors.push("readonly 必须为布尔值");
    }
    return errors;
  },
  async run(ctx, params) {
    const targetPath = resolvePathTemplate(params.path, ctx);
    const stat = fs.lstatSync(targetPath);

    if (ctx.isWindows) {
      const flag = params.readonly ? "+R" : "-R";
      const res = spawnSync("attrib", [flag, targetPath], {
        encoding: "utf8",
        windowsHide: true,
      });
      try {
        fs.chmodSync(targetPath, params.readonly ? 0o444 : 0o666);
      } catch {
        // Fallback already attempted via attrib
      }
      if (res.error || res.status !== 0) {
        const msg = res.error?.message || res.stderr || res.stdout || `exit=${res.status}`;
        return {
          ok: false,
          detail: `Windows 设置只读属性失败 (${flag} ${targetPath}): ${msg.trim()}`,
        };
      }
      return {
        ok: true,
        detail: `已通过 attrib ${flag} 设置只读=${params.readonly}: ${targetPath}`,
      };
    }

    const mode = stat.isDirectory()
      ? params.readonly
        ? 0o555
        : 0o755
      : params.readonly
        ? 0o444
        : 0o644;
    fs.chmodSync(targetPath, mode);
    return {
      ok: true,
      detail: `已设置权限 0o${mode.toString(8)} (readonly=${params.readonly}): ${targetPath}`,
    };
  },
};

export const placeDirCollisionBlock = {
  name: "place_dir_collision",
  phases: ["setup"],
  validate(params = {}) {
    return validatePathParam(params);
  },
  async run(ctx, params) {
    const targetPath = resolvePathTemplate(params.path, ctx);
    fs.rmSync(targetPath, { recursive: true, force: true });
    fs.mkdirSync(targetPath, { recursive: true });
    fs.writeFileSync(
      path.join(targetPath, ".collision-marker"),
      "real-device-dir-collision\n",
      "utf8"
    );
    return {
      ok: true,
      detail: `已放置同名目录冲突占位: ${targetPath}`,
    };
  },
};

export const placeBrokenSymlinkBlock = {
  name: "place_broken_symlink",
  phases: ["setup"],
  validate(params = {}) {
    const errors = validatePathParam(params);
    if (typeof params.target !== "string" || !params.target.trim()) {
      errors.push("target 必须为非空字符串");
    }
    return errors;
  },
  async run(ctx, params) {
    const linkPath = resolvePathTemplate(params.path, ctx);
    const linkTarget = resolvePathTemplate(params.target, ctx);
    fs.mkdirSync(path.dirname(linkPath), { recursive: true });
    fs.rmSync(linkPath, { recursive: true, force: true });

    try {
      fs.symlinkSync(linkTarget, linkPath, ctx.isWindows ? "file" : undefined);
    } catch (err) {
      if (ctx.isWindows) {
        return {
          ok: false,
          detail: `Windows 创建符号链接失败（请开启开发者模式或以管理员权限运行）: ${err?.message || String(err)}`,
        };
      }
      throw err;
    }

    return {
      ok: true,
      detail: `已创建损坏符号链接 ${linkPath} -> ${linkTarget}`,
    };
  },
};

export const createSymlinkBlock = {
  name: "create_symlink",
  phases: ["setup"],
  validate(params = {}) {
    const errors = validatePathParam(params);
    if (typeof params.target !== "string" || !params.target.trim()) {
      errors.push("target 必须为非空字符串");
    }
    return errors;
  },
  async run(ctx, params) {
    const linkPath = resolvePathTemplate(params.path, ctx);
    const linkTarget = resolvePathTemplate(params.target, ctx);
    fs.mkdirSync(path.dirname(linkPath), { recursive: true });
    fs.rmSync(linkPath, { recursive: true, force: true });

    try {
      fs.symlinkSync(linkTarget, linkPath, ctx.isWindows ? "file" : undefined);
    } catch (err) {
      if (ctx.isWindows) {
        return {
          ok: false,
          detail: `Windows 创建符号链接失败（请开启开发者模式或以管理员权限运行）: ${err?.message || String(err)}`,
        };
      }
      throw err;
    }

    return {
      ok: true,
      detail: `已创建符号链接 ${linkPath} -> ${linkTarget}`,
    };
  },
};

export const setupFilesBlocks = [
  writeFileBlock,
  corruptFileBlock,
  deleteFileBlock,
  setReadonlyBlock,
  placeDirCollisionBlock,
  placeBrokenSymlinkBlock,
  createSymlinkBlock,
];
