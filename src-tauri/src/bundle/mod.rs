pub mod downloader;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComponentId {
    Ccswitch,
    Orca,
    Codex,
    Claude,
    Agy,
    Grok,
}

/// 面向多平台可扩展架构的组件静态元数据描述符：
/// 将所有组件的标识、标题、分类、模型家族、工具标签、CC Switch 映射与兜底模型收敛于单一真相源表，
/// 未来接入第 5、6 个 CLI 平台时只需在此处追加一条描述符并实现对应的原生配置落盘与探针适配。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComponentDescriptor {
    pub id: ComponentId,
    pub wire_id: &'static str,
    pub title: &'static str,
    pub is_cli: bool,
    pub binary_stem: Option<&'static str>,
    pub model_family: Option<&'static str>,
    pub accepted_tools: &'static [&'static str],
    pub ccswitch_app_type: Option<&'static str>,
    pub ccswitch_pointer_key: Option<&'static str>,
    pub ccswitch_config_dir_key: Option<&'static str>,
    pub default_fallback_model: Option<&'static str>,
}

pub const COMPONENT_DESCRIPTORS: [ComponentDescriptor; 6] = [
    ComponentDescriptor {
        id: ComponentId::Ccswitch,
        wire_id: "ccswitch",
        title: "CC Switch",
        is_cli: false,
        binary_stem: None,
        model_family: None,
        accepted_tools: &[],
        ccswitch_app_type: None,
        ccswitch_pointer_key: None,
        ccswitch_config_dir_key: None,
        default_fallback_model: None,
    },
    ComponentDescriptor {
        id: ComponentId::Orca,
        wire_id: "orca",
        title: "Orca",
        is_cli: false,
        binary_stem: None,
        model_family: None,
        accepted_tools: &[],
        ccswitch_app_type: None,
        ccswitch_pointer_key: None,
        ccswitch_config_dir_key: None,
        default_fallback_model: None,
    },
    ComponentDescriptor {
        id: ComponentId::Codex,
        wire_id: "codex",
        title: "Codex CLI",
        is_cli: true,
        binary_stem: Some("codex"),
        model_family: Some("gpt"),
        accepted_tools: &["codex", "codex cli", "codex-cli"],
        ccswitch_app_type: Some("codex"),
        ccswitch_pointer_key: Some("currentProviderCodex"),
        ccswitch_config_dir_key: Some("codexConfigDir"),
        default_fallback_model: Some("gpt-5.2-codex"),
    },
    ComponentDescriptor {
        id: ComponentId::Claude,
        wire_id: "claude",
        title: "Claude Code",
        is_cli: true,
        binary_stem: Some("claude"),
        model_family: Some("claude"),
        accepted_tools: &["claude code", "claude-code"],
        ccswitch_app_type: Some("claude"),
        ccswitch_pointer_key: Some("currentProviderClaude"),
        ccswitch_config_dir_key: Some("claudeConfigDir"),
        default_fallback_model: Some("claude-sonnet-4-5"),
    },
    ComponentDescriptor {
        id: ComponentId::Agy,
        wire_id: "agy",
        title: "Antigravity CLI",
        is_cli: true,
        binary_stem: Some("agy"),
        model_family: Some("gemini"),
        accepted_tools: &["antigravity cli", "antigravity-cli", "agy"],
        ccswitch_app_type: Some("agy"),
        ccswitch_pointer_key: Some("currentProviderAgy"),
        ccswitch_config_dir_key: Some("agyConfigDir"),
        default_fallback_model: Some("gemini-2.5-pro"),
    },
    ComponentDescriptor {
        id: ComponentId::Grok,
        wire_id: "grok",
        title: "Grok Build",
        is_cli: true,
        binary_stem: Some("grok"),
        model_family: Some("grok"),
        accepted_tools: &["grok build", "grok-build", "grok", "grok cli", "grok-cli"],
        ccswitch_app_type: Some("grokbuild"),
        ccswitch_pointer_key: Some("currentProviderGrokbuild"),
        ccswitch_config_dir_key: Some("grokConfigDir"),
        default_fallback_model: Some("grok-4.7"),
    },
];

impl ComponentId {
    pub const ALL: [Self; 6] = [
        Self::Ccswitch,
        Self::Orca,
        Self::Codex,
        Self::Claude,
        Self::Agy,
        Self::Grok,
    ];

    pub const CLIS: [Self; 4] = [Self::Codex, Self::Claude, Self::Agy, Self::Grok];

    pub const DESKTOPS: [Self; 2] = [Self::Ccswitch, Self::Orca];

    pub const fn descriptor(self) -> &'static ComponentDescriptor {
        match self {
            Self::Ccswitch => &COMPONENT_DESCRIPTORS[0],
            Self::Orca => &COMPONENT_DESCRIPTORS[1],
            Self::Codex => &COMPONENT_DESCRIPTORS[2],
            Self::Claude => &COMPONENT_DESCRIPTORS[3],
            Self::Agy => &COMPONENT_DESCRIPTORS[4],
            Self::Grok => &COMPONENT_DESCRIPTORS[5],
        }
    }

    pub fn from_wire_id(raw: &str) -> Option<Self> {
        let norm = raw.trim().to_ascii_lowercase();
        match norm.as_str() {
            "ccswitch" | "cc-switch" => Some(Self::Ccswitch),
            "orca" => Some(Self::Orca),
            "codex" | "codex-cli" => Some(Self::Codex),
            "claude" | "claude-code" => Some(Self::Claude),
            "agy" | "antigravity" | "antigravity-cli" => Some(Self::Agy),
            "grok" | "grokbuild" | "grok-build" | "grok-cli" => Some(Self::Grok),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        self.descriptor().wire_id
    }

    pub const fn title(self) -> &'static str {
        self.descriptor().title
    }

    pub const fn is_cli(self) -> bool {
        self.descriptor().is_cli
    }

    pub const fn model_family(self) -> Option<&'static str> {
        self.descriptor().model_family
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BundleMode {
    #[default]
    Offline,
    Thin,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundledCompanion {
    pub id: String,
    pub filename: String,
    #[serde(default)]
    pub relative_path: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub compression: String,
    #[serde(default)]
    pub compressed_sha256: String,
    #[serde(default)]
    pub compressed_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundledArtifact {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub version: String,
    pub minimum_version: String,
    pub format: String,
    #[serde(default)]
    pub relative_path: String,
    #[serde(default)]
    pub filename: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub compression: String,
    #[serde(default)]
    pub compressed_sha256: String,
    #[serde(default)]
    pub compressed_size: u64,
    #[serde(default)]
    pub upstream_url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub companions: Vec<BundledCompanion>,
}

impl BundledArtifact {
    pub fn effective_filename(&self) -> String {
        if !self.filename.is_empty() {
            return self.filename.clone();
        }
        self.relative_path
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.id)
            .to_owned()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleManifest {
    pub schema_version: u32,
    pub target: String,
    #[serde(default)]
    pub mode: BundleMode,
    #[serde(default)]
    pub stub: bool,
    #[serde(default)]
    pub download_base_url: Option<String>,
    pub components: BTreeMap<ComponentId, BundledArtifact>,
}

#[derive(Debug, Clone)]
pub struct OfflineBundle {
    pub root: PathBuf,
    pub manifest: BundleManifest,
}

pub fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{}", rest.replace('/', r"\")));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest.replace('/', r"\"));
    }
    path.to_path_buf()
}

impl OfflineBundle {
    pub fn load(bundle_root: PathBuf) -> Result<Self, String> {
        let clean_root = if cfg!(windows) {
            strip_windows_verbatim_prefix(&bundle_root)
        } else {
            bundle_root
        };
        let manifest_path = clean_root.join("bundle-manifest.json");
        let raw = fs::read_to_string(&manifest_path).map_err(|e| {
            format!(
                "未找到内置包清单 ({})，请先运行 npm run bundle:stub 或 bundle:prepare: {e}",
                manifest_path.display()
            )
        })?;
        let manifest: BundleManifest =
            serde_json::from_str(&raw).map_err(|e| format!("包清单解析失败: {e}"))?;
        Ok(Self {
            root: clean_root,
            manifest,
        })
    }

    pub fn is_thin(&self) -> bool {
        self.manifest.mode == BundleMode::Thin
    }

    fn resolve_relative_path(&self, rel: &str) -> PathBuf {
        rel.split(['/', '\\'])
            .filter(|seg| !seg.is_empty())
            .fold(self.root.clone(), |acc, seg| acc.join(seg))
    }

    pub fn artifact_path(&self, id: ComponentId) -> Result<PathBuf, String> {
        let item = self
            .manifest
            .components
            .get(&id)
            .ok_or_else(|| format!("包清单缺少组件 {}", id.as_str()))?;
        if item.relative_path.is_empty() {
            return Err(format!(
                "当前为按需精简安装包，组件 {} 需先下载至本地缓存",
                id.title()
            ));
        }
        Ok(self.resolve_relative_path(&item.relative_path))
    }

    /// 核验本地离线制品（含其伴随运行库）的 SHA-256 完整性，成功后返回主文件绝对路径。
    pub fn verify_artifact(&self, id: ComponentId) -> Result<PathBuf, String> {
        let item = self
            .manifest
            .components
            .get(&id)
            .ok_or_else(|| format!("离线包缺少组件 {}", id.as_str()))?;
        let path = self.resolve_relative_path(&item.relative_path);
        let actual = sha256_file(&path)
            .map_err(|e| format!("读取离线制品 {} 失败: {e}", path.display()))?;
        if !actual.eq_ignore_ascii_case(&item.sha256) {
            return Err(format!(
                "离线制品 {} SHA-256 不匹配（期望 {}，实际 {}）",
                id.title(),
                item.sha256,
                actual
            ));
        }
        for companion in &item.companions {
            if companion.relative_path.is_empty() {
                continue;
            }
            let comp_path = self.resolve_relative_path(&companion.relative_path);
            let comp_actual = sha256_file(&comp_path)
                .map_err(|e| format!("读取离线伴随文件 {} 失败: {e}", comp_path.display()))?;
            if !comp_actual.eq_ignore_ascii_case(&companion.sha256) {
                return Err(format!(
                    "离线伴随文件 {} SHA-256 不匹配（期望 {}，实际 {}）",
                    companion.filename, companion.sha256, comp_actual
                ));
            }
        }
        Ok(path)
    }

    /// 确保目标组件的已验签制品（含伴随运行库）在本地可用：
    /// 1. 若安装包内已内嵌匹配 SHA-256 的离线制品，直接复用（零网络）；
    /// 2. 否则在瘦安装器模式下优先命中本机校验缓存，再按「国内 COS 加速源 -> 兜底 CDN -> 上游直链」
    ///    执行多线程 Range 并发/断点续传下载与 SHA-256 + 流式解压核验。
    pub async fn ensure_artifact<F>(
        &self,
        id: ComponentId,
        on_progress: F,
    ) -> Result<PathBuf, String>
    where
        F: Fn(downloader::DownloadProgress) + Send + Sync + 'static,
    {
        let item = self
            .manifest
            .components
            .get(&id)
            .ok_or_else(|| format!("包清单缺少组件 {}", id.as_str()))?;

        // 优先使用内嵌离线制品（全量离线包与 stub 模式走这里，零网络请求）
        if !item.relative_path.is_empty() {
            let embedded = self.resolve_relative_path(&item.relative_path);
            let companions_present = item.companions.iter().all(|c| {
                c.relative_path.is_empty() || self.resolve_relative_path(&c.relative_path).is_file()
            });
            if embedded.is_file() && companions_present {
                return self.verify_artifact(id);
            }
            if !self.is_thin() {
                return self.verify_artifact(id);
            }
        }

        downloader::ensure_component(
            &self.manifest,
            id,
            item,
            None,
            std::sync::Arc::new(on_progress),
        )
        .await
    }

    /// 按显式指定的制品元数据（例如动态跟踪远端最新版的 Orca）拉取并双重校验制品。
    pub async fn ensure_artifact_with_meta<F>(
        &self,
        id: ComponentId,
        artifact: &BundledArtifact,
        on_progress: F,
    ) -> Result<PathBuf, String>
    where
        F: Fn(downloader::DownloadProgress) + Send + Sync + 'static,
    {
        if !artifact.relative_path.is_empty() {
            let embedded = self.resolve_relative_path(&artifact.relative_path);
            if embedded.is_file() {
                if let Ok(actual) = sha256_file(&embedded) {
                    if actual.eq_ignore_ascii_case(&artifact.sha256) {
                        return Ok(embedded);
                    }
                }
            }
        }
        downloader::ensure_component(
            &self.manifest,
            id,
            artifact,
            None,
            std::sync::Arc::new(on_progress),
        )
        .await
    }

    /// 获取内置免安装的原生 Codex CLI 急救二进制路径（即使受管目录尚未就绪亦可原地运行）。
    pub fn builtin_codex_doctor_binary(&self) -> Result<PathBuf, String> {
        self.verify_artifact(ComponentId::Codex)
    }
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn host_target() -> String {
    let os = match std::env::consts::OS {
        "windows" => "windows",
        "macos" => "macos",
        "linux" => "linux",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "arm64",
        other => other,
    };
    let arch = if arch == "x86_64" { "x64" } else { arch };
    format!("{os}-{arch}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_windows_verbatim_prefix_and_normalizes_slashes() {
        let p = Path::new(r"\\?\D:\a\_temp\installed\resources\bundle\payload/ccswitch/cc-switch.msi");
        assert_eq!(
            strip_windows_verbatim_prefix(p).to_string_lossy(),
            r"D:\a\_temp\installed\resources\bundle\payload\ccswitch\cc-switch.msi"
        );
        let unc = Path::new(r"\\?\UNC\srv\share\bundle/cc-switch.msi");
        assert_eq!(
            strip_windows_verbatim_prefix(unc).to_string_lossy(),
            r"\\srv\share\bundle\cc-switch.msi"
        );
    }
}
