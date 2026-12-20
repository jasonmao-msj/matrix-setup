import fs from "node:fs";
import os from "node:os";
import path from "node:path";

// One-time zero-login credential handoff file written by `matrix-setup` after installing Orca.
// Claimed once on plugin startup into Orca's OS-keyring encrypted `orca.secrets`, then deleted
// immediately from disk so no plaintext credential lingers.

export interface InstallerHandoffPayload {
  accessToken: string;
  apiOrigin?: string;
  expiresAt?: string;
  keyFingerprint?: string;
}

export function defaultHandoffFilePath(): string {
  const override = process.env.TOKEN_MATRIX_WALLET_HANDOFF_PATH;
  if (override && override.trim()) {
    return override.trim();
  }
  return path.join(os.homedir(), ".token-matrix", "orca-wallet-handoff.json");
}

export interface PendingInstallerHandoff {
  payload: InstallerHandoffPayload;
  cleanup: () => void;
}

function safeUnlink(filePath: string): void {
  try {
    fs.unlinkSync(filePath);
  } catch {
    // ignore unlink race
  }
}

// Reads and validates a pending handoff file without deleting a valid credential until the
// caller confirms OS keychain storage (`orca.secrets.set`) succeeded. Malformed or expired
// handoff files are still deleted immediately.
export function readInstallerHandoff(filePath = defaultHandoffFilePath()): PendingInstallerHandoff | null {
  if (!fs.existsSync(filePath)) {
    return null;
  }
  let raw = "";
  try {
    raw = fs.readFileSync(filePath, "utf8");
  } catch {
    return null;
  }

  try {
    const parsed = JSON.parse(raw) as Partial<InstallerHandoffPayload>;
    const token = typeof parsed.accessToken === "string" ? parsed.accessToken.trim() : "";
    if (!token.startsWith("tmo_") || token.length < 24) {
      safeUnlink(filePath);
      return null;
    }
    if (typeof parsed.expiresAt === "string" && parsed.expiresAt) {
      const expMs = Date.parse(parsed.expiresAt);
      if (Number.isFinite(expMs) && expMs <= Date.now()) {
        safeUnlink(filePath);
        return null;
      }
    }
    const apiOrigin =
      typeof parsed.apiOrigin === "string" && parsed.apiOrigin.trim()
        ? parsed.apiOrigin.trim().replace(/\/+$/, "")
        : undefined;
    const keyFingerprint =
      typeof parsed.keyFingerprint === "string" && parsed.keyFingerprint.trim()
        ? parsed.keyFingerprint.trim()
        : undefined;
    return {
      payload: {
        accessToken: token,
        apiOrigin,
        expiresAt: parsed.expiresAt,
        ...(keyFingerprint ? { keyFingerprint } : {}),
      },
      cleanup: () => safeUnlink(filePath),
    };
  } catch {
    safeUnlink(filePath);
    return null;
  }
}
