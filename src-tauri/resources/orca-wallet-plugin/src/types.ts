// Production money-only contracts for Token Matrix Orca Wallet Plugin.
// Strictly excludes token counts across API payloads, storage, and UI state.

export type AuthStatus = "signed_out" | "signed_in";
export type AuthFlowState = "idle" | "waiting";
export type BalanceLevel = "normal" | "low" | "critical";

export interface AccountIdentity {
  nickname: string;
  maskedEmail: string;
}

export interface ModelShare {
  id: string;
  name: string;
  family: string;
  spentYuan: number;
  sharePct: number;
  color: string;
}

export interface UpdateNotice {
  version: string;
  summary: string;
  downloadUrl?: string;
  bundleUrl?: string;
  bundleUrls?: string[];
  bundleSha256?: string;
  bundleSize?: number;
  signatureKeyId?: string;
  signature?: string;
  minOrca?: string;
  requiresReconsent?: boolean;
}

export interface RemoteConfig {
  version: string;
  labels: {
    statusPrefix: string;
    balanceTitle: string;
    rechargeCta: string;
    todayLabel: string;
    monthLabel: string;
    modelsTitle: string;
    modelsMoreLabel: string;
  };
  links: {
    walletUrl: string;
    usageUrl: string;
  };
  models: {
    enabled: boolean;
  };
  invite: {
    enabled: boolean;
    title: string;
    desc: string;
    perks: string[];
    copyLinkLabel: string;
    inviteUrl: string;
  };
  policy: {
    summaryPollSec: number;
    overviewCacheSec: number;
    lowBalanceYuan: number;
    criticalBalanceYuan: number;
  };
  update: UpdateNotice | null;
}

export interface WalletSummary {
  pluginVersion: string;
  apiOrigin: string;
  authStatus: AuthStatus;
  authFlow: AuthFlowState;
  authUrl: string | null;
  account: AccountIdentity;
  balanceYuan: number;
  todayYuan: number;
  monthYuan: number;
  dailyAvgYuan: number;
  estDays: number;
  level: BalanceLevel;
  models: ModelShare[];
  config: RemoteConfig;
  masked: boolean;
  refreshing: boolean;
  updatingPlugin: boolean;
  updateVisible: boolean;
  justUpdatedVersion?: string | null;
  updateBlockedReason?: string | null;
  lastError: string | null;
}

export interface StartAuthResult {
  ok: boolean;
  authorizeUrl?: string;
  error?: string;
}

export interface CompleteCodeResult {
  ok: boolean;
  error?: string;
}

export interface ApplyUpdateResult {
  ok: boolean;
  status?:
    | "applying"
    | "updated"
    | "reconsent_required"
    | "orca_upgrade_required"
    | "fallback"
    | "error";
  updated?: boolean;
  targetVersion?: string;
  fallbackUrl?: string;
  message?: string;
}

export interface ServerSummaryResponse {
  balanceE4: number;
  balanceYuan: number;
  todayE4: number;
  todayYuan: number;
  level: BalanceLevel;
  statusPrefix: string;
  pollSec: number;
  updatedAt: string;
}

export interface ServerOverviewModel {
  id: string;
  name: string;
  family: string;
  spentE4: number;
  spentYuan: number;
  sharePct: number;
}

export interface ServerOverviewResponse {
  account: AccountIdentity;
  timezone: string;
  balanceE4: number;
  balanceYuan: number;
  todayE4: number;
  todayYuan: number;
  monthE4: number;
  monthYuan: number;
  dailyAvgE4: number;
  dailyAvgYuan: number;
  estDays: number;
  level: BalanceLevel;
  models: ServerOverviewModel[];
  config: RemoteConfig;
  updatedAt: string;
}
