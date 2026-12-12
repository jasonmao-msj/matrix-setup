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
}

impl ComponentId {
    pub const ALL: [Self; 5] = [
        Self::Ccswitch,
        Self::Orca,
        Self::Codex,
        Self::Claude,
        Self::Agy,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ccswitch => "ccswitch",
            Self::Orca => "orca",
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Agy => "agy",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Ccswitch => "CC Switch",
            Self::Orca => "Orca",
            Self::Codex => "Codex CLI",
            Self::Claude => "Claude Code",
            Self::Agy => "Antigravity CLI",
        }
    }

    pub fn is_cli(self) -> bool {
        matches!(self, Self::Codex | Self::Claude | Self::Agy)
    }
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
    pub relative_path: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleManifest {
    pub schema_version: u32,
    pub target: String,
    #[serde(default)]
    pub stub: bool,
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
                "未找到内置离线包清单 ({})，请先运行 npm run bundle:stub 或 bundle:prepare: {e}",
                manifest_path.display()
            )
        })?;
        let manifest: BundleManifest =
            serde_json::from_str(&raw).map_err(|e| format!("离线包清单解析失败: {e}"))?;
        Ok(Self {
            root: clean_root,
            manifest,
        })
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
            .ok_or_else(|| format!("离线包缺少组件 {}", id.as_str()))?;
        Ok(self.resolve_relative_path(&item.relative_path))
    }

    /// 核验本地离线制品的 SHA-256 完整性，成功后返回绝对路径。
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
        Ok(path)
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
