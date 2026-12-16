import type { ComponentRow, StepStatus } from "./setup";

export const STATUS_LABELS: Record<StepStatus, string> = {
  pending: "待安装",
  downloading: "下载中",
  installing: "安装中",
  healing: "修复中",
  verifying: "检查中",
  ready: "已就绪",
  skipped: "未开通",
  failed: "异常",
};

export function isReusedInstallingRow(row: Pick<ComponentRow, "status" | "detail">): boolean {
  if (row.status !== "installing") return false;
  const detail = row.detail || "";
  return detail.includes("直接复用") || detail.includes("复用本机");
}

export function formatRowStatusText(row: ComponentRow): string {
  if (row.status === "downloading" && row.progressPercent != null) {
    return `${row.progressPercent}%`;
  }
  if (row.status === "installing") {
    if (row.needsUpgrade) return "升级中";
    if (isReusedInstallingRow(row)) return "已复用";
    return "安装中";
  }
  if (row.status === "healing") {
    return row.needsUpgrade ? "升级处理中" : "修复中";
  }
  if (row.status === "pending") {
    if (row.needsUpgrade) {
      return row.detail.includes("等待更新") ? "待更新" : "需升级";
    }
    if (row.installed) return "已安装";
  }
  if (row.status === "skipped" && row.kind === "cli") {
    return "未开通";
  }
  return STATUS_LABELS[row.status];
}

export function formatRowSubDetail(row: ComponentRow): string | null {
  const detail = (row.detail || "").trim();
  if (!detail || row.status === "failed") return null;
  if (row.status === "healing") return detail;
  if (row.status === "installing" && detail.includes("退出旧版")) {
    return detail;
  }
  return null;
}

export function formatRowStatusTooltip(row: ComponentRow, isActive: boolean): string {
  if (isActive) {
    return row.detail || row.upgradeReason || "";
  }
  return row.upgradeReason || row.detail || "";
}

export function formatHealingTickerMessage(row: ComponentRow): string {
  const detail = row.detail || "";
  if (detail.includes("旧版进程") || detail.includes("进程冲突")) {
    return `正在关闭旧版 ${row.title} 进程以完成升级…`;
  }
  if (detail.includes("代理冲突")) {
    return `正在处理 ${row.title} 本地代理冲突…`;
  }
  if (detail.includes("下载受阻")) {
    return `${row.title} 下载受阻，正在自动恢复…`;
  }
  if (detail.includes("配置冲突") || detail.includes("配置异常")) {
    return `正在修复 ${row.title} 配置冲突…`;
  }
  if (detail.includes("PATH")) {
    return `正在修复 ${row.title} 环境路径遮蔽…`;
  }
  if (detail.includes("完整包")) {
    return `正在修复 ${row.title} 运行环境…`;
  }
  if (detail.includes("模型验收")) {
    return `正在排查 ${row.title} 连接异常…`;
  }
  if (row.needsUpgrade) {
    return `升级 ${row.title} 遇阻，正在自动处理…`;
  }
  return `自动修复 ${row.title} 异常…`;
}

export function buildRunningTickerMessages(rows: ComponentRow[]): string[] {
  const primary: string[] = [];
  const reusedOnly: string[] = [];

  for (const r of rows) {
    if (r.status === "downloading") {
      const pct = r.progressPercent != null ? ` ${r.progressPercent}%` : "";
      if (r.needsUpgrade) {
        primary.push(`正在拉取 ${r.title} 新版${pct}…`);
        primary.push(`正在下载 ${r.title} 升级包…`);
      } else {
        primary.push(`正在拉取 ${r.title}${pct}…`);
        primary.push(`努力下载 ${r.title} 中…`);
      }
    } else if (r.status === "installing") {
      if ((r.detail || "").includes("退出旧版")) {
        primary.push(`正在退出旧版 ${r.title}，准备升级…`);
      } else if (isReusedInstallingRow(r)) {
        reusedOnly.push(`已复用本机 ${r.title}，等待检查…`);
      } else if (r.needsUpgrade) {
        primary.push(`正在升级 ${r.title}…`);
        primary.push(`正在更新 ${r.title} 配置…`);
      } else {
        primary.push(`正在安装 ${r.title}…`);
        primary.push(`努力配置 ${r.title}…`);
      }
    } else if (r.status === "healing") {
      primary.push(formatHealingTickerMessage(r));
    } else if (r.status === "verifying") {
      primary.push(`正在检查 ${r.title} 连通性…`);
    }
  }

  const list = primary.length > 0 ? primary : reusedOnly;

  const readyRows = rows.filter((r) => r.status === "ready");
  if (readyRows.length > 0) {
    const latestReady = readyRows[readyRows.length - 1];
    list.push(`${latestReady.title} 已就绪！`);
  }

  if (list.length === 0) {
    list.push("正在准备安装环境…");
  }
  return list;
}
