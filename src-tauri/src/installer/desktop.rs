use crate::bundle::ComponentId;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

/// 查找本机已安装的桌面组件主程序入口。
pub fn detect_installed_desktop(id: ComponentId) -> Option<PathBuf> {
    let candidates: Vec<PathBuf> = match id {
        ComponentId::Ccswitch => platform_ccswitch_candidates(),
        ComponentId::Orca => platform_orca_candidates(),
        _ => Vec::new(),
    };
    candidates.into_iter().find(|p| p.is_file())
}

fn platform_ccswitch_candidates() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let mut out = Vec::new();
        if let Some(local) = dirs::data_local_dir() {
            out.push(local.join("Programs").join("CC Switch").join("CC Switch.exe"));
            out.push(local.join("Programs").join("cc-switch").join("cc-switch.exe"));
            out.push(local.join("CC Switch").join("cc-switch.exe"));
        }
        if let Ok(pf) = std::env::var("ProgramFiles") {
            out.push(PathBuf::from(&pf).join("CC Switch").join("CC Switch.exe"));
            out.push(PathBuf::from(pf).join("CC Switch").join("cc-switch.exe"));
        }
        out
    }
    #[cfg(target_os = "macos")]
    {
        let mut out = vec![PathBuf::from("/Applications/CC Switch.app/Contents/MacOS/cc-switch")];
        if let Some(home) = dirs::home_dir() {
            out.push(home.join("Applications/CC Switch.app/Contents/MacOS/cc-switch"));
        }
        out
    }
    #[cfg(target_os = "linux")]
    {
        let mut out = vec![PathBuf::from("/usr/bin/cc-switch")];
        if let Some(home) = dirs::home_dir() {
            out.push(home.join(".local/share/token-matrix/apps/ccswitch/AppRun"));
            out.push(home.join(".local/share/token-matrix/apps/CC-Switch.AppImage"));
        }
        out
    }
}

fn platform_orca_candidates() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let mut out = Vec::new();
        if let Some(local) = dirs::data_local_dir() {
            out.push(local.join("Programs").join("Orca").join("Orca.exe"));
            out.push(local.join("Programs").join("orca").join("Orca.exe"));
        }
        if let Ok(pf) = std::env::var("ProgramFiles") {
            out.push(PathBuf::from(pf).join("Orca").join("Orca.exe"));
        }
        out
    }
    #[cfg(target_os = "macos")]
    {
        let mut out = vec![PathBuf::from("/Applications/Orca.app/Contents/MacOS/Orca")];
        if let Some(home) = dirs::home_dir() {
            out.push(home.join("Applications/Orca.app/Contents/MacOS/Orca"));
        }
        out
    }
    #[cfg(target_os = "linux")]
    {
        let mut out = vec![PathBuf::from("/usr/bin/orca")];
        if let Some(home) = dirs::home_dir() {
            out.push(home.join(".local/share/token-matrix/apps/orca/AppRun"));
            out.push(home.join(".local/share/token-matrix/apps/Orca.AppImage"));
        }
        out
    }
}

/// 确定性静默安装桌面应用，成功后返回实际可执行入口路径。
pub async fn install_desktop_artifact(
    id: ComponentId,
    artifact_path: &Path,
    format: &str,
) -> Result<PathBuf, String> {
    match format {
        "msi" => install_windows_msi(id, artifact_path).await?,
        "nsis" | "exe" => install_windows_nsis(id, artifact_path).await?,
        "dmg" => install_macos_dmg(id, artifact_path).await?,
        "appimage" => return install_linux_appimage(id, artifact_path).await,
        other => return Err(format!("不支持的桌面制品格式: {other}")),
    }

    detect_installed_desktop(id).ok_or_else(|| {
        format!(
            "{} 静默安装命令已退出，但在标准应用目录未检测到可执行文件",
            id.title()
        )
    })
}

async fn install_windows_msi(id: ComponentId, msi_path: &Path) -> Result<(), String> {
    // 最多重试 4 次以自动消化 Windows Installer 1618（后台其它 MSI 占用互斥体）错误。
    for attempt in 1..=4 {
        let mut cmd = Command::new("msiexec.exe");
        cmd.arg("/i")
            .arg(msi_path)
            .args(["/qn", "/norestart"]);
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);

        let out = tokio::time::timeout(Duration::from_secs(120), cmd.output())
            .await
            .map_err(|_| format!("{} MSI 静默安装超时", id.title()))?
            .map_err(|e| format!("启动 msiexec 失败: {e}"))?;

        if out.status.success() || out.status.code() == Some(3010) {
            return Ok(());
        }
        if out.status.code() == Some(1618) && attempt < 4 {
            tokio::time::sleep(Duration::from_secs(4 * attempt)).await;
            continue;
        }
        return Err(format!(
            "{} MSI 安装失败，退出码 {:?}: {}",
            id.title(),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Err(format!("{} MSI 服务繁忙 (1618)，等待超时", id.title()))
}

async fn install_windows_nsis(id: ComponentId, exe_path: &Path) -> Result<(), String> {
    let mut cmd = Command::new(exe_path);
    cmd.arg("/S");
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);

    let out = tokio::time::timeout(Duration::from_secs(120), cmd.output())
        .await
        .map_err(|_| format!("{} 安装器执行超时", id.title()))?
        .map_err(|e| format!("启动 {} 安装器失败: {e}", id.title()))?;

    if !out.status.success() {
        return Err(format!(
            "{} 静默安装退出码异常: {:?}",
            id.title(),
            out.status.code()
        ));
    }
    Ok(())
}

async fn install_macos_dmg(id: ComponentId, dmg_path: &Path) -> Result<(), String> {
    let mount_dir = tempfile::tempdir().map_err(|e| format!("创建临时挂载点失败: {e}"))?;
    let attach = Command::new("/usr/bin/hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-mountpoint"])
        .arg(mount_dir.path())
        .arg(dmg_path)
        .output()
        .await
        .map_err(|e| format!("调用 hdiutil 失败: {e}"))?;
    if !attach.status.success() {
        return Err(format!(
            "挂载 {} DMG 失败: {}",
            id.title(),
            String::from_utf8_lossy(&attach.stderr).trim()
        ));
    }

    let result = async {
        let mut entries = std::fs::read_dir(mount_dir.path())
            .map_err(|e| format!("读取 DMG 内容失败: {e}"))?;
        let app_bundle = entries
            .find_map(|entry| {
                let p = entry.ok()?.path();
                (p.extension().and_then(|s| s.to_str()) == Some("app")).then_some(p)
            })
            .ok_or_else(|| format!("{} DMG 中未找到 .app 应用包", id.title()))?;

        let app_name = app_bundle.file_name().unwrap();
        let sys_apps = PathBuf::from("/Applications");
        let dest_dir = if std::fs::metadata(&sys_apps)
            .map(|m| !m.permissions().readonly())
            .unwrap_or(false)
            && Command::new("/usr/bin/test")
                .arg("-w")
                .arg(&sys_apps)
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false)
        {
            sys_apps
        } else {
            let user_apps = dirs::home_dir()
                .ok_or_else(|| "无法定位用户主目录".to_string())?
                .join("Applications");
            std::fs::create_dir_all(&user_apps)
                .map_err(|e| format!("创建 ~/Applications 失败: {e}"))?;
            user_apps
        };

        let dest_app = dest_dir.join(app_name);
        let _ = std::fs::remove_dir_all(&dest_app);
        let ditto = Command::new("/usr/bin/ditto")
            .arg(&app_bundle)
            .arg(&dest_app)
            .output()
            .await
            .map_err(|e| format!("复制 .app 失败: {e}"))?;
        if !ditto.status.success() {
            return Err(format!(
                "安装 {} 到 {} 失败: {}",
                id.title(),
                dest_app.display(),
                String::from_utf8_lossy(&ditto.stderr).trim()
            ));
        }

        let _ = Command::new("/usr/bin/xattr")
            .args(["-dr", "com.apple.quarantine"])
            .arg(&dest_app)
            .output()
            .await;
        Ok(())
    }
    .await;

    let _ = Command::new("/usr/bin/hdiutil")
        .args(["detach", "-force"])
        .arg(mount_dir.path())
        .output()
        .await;

    result
}

async fn install_linux_appimage(id: ComponentId, src_path: &Path) -> Result<PathBuf, String> {
    let home = dirs::home_dir().ok_or_else(|| "无法定位用户主目录".to_string())?;
    let apps_root = home.join(".local/share/token-matrix/apps");
    std::fs::create_dir_all(&apps_root)
        .map_err(|e| format!("创建应用目录 {} 失败: {e}", apps_root.display()))?;

    let dest_image = apps_root.join(format!("{}.AppImage", id.as_str()));
    std::fs::copy(src_path, &dest_image)
        .map_err(|e| format!("复制 AppImage 失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest_image, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("设置 AppImage 执行权限失败: {e}"))?;
    }

    // Ubuntu 22.04/24.04 默认不含 libfuse.so.2；若缺失则直接静态解包运行，无需 sudo apt。
    let has_fuse2 = [
        "/lib/x86_64-linux-gnu/libfuse.so.2",
        "/usr/lib/x86_64-linux-gnu/libfuse.so.2",
        "/lib/aarch64-linux-gnu/libfuse.so.2",
        "/usr/lib/aarch64-linux-gnu/libfuse.so.2",
        "/usr/lib/libfuse.so.2",
    ]
    .iter()
    .any(|p| Path::new(p).exists());

    if has_fuse2 {
        return Ok(dest_image);
    }

    let extract_parent = apps_root.join(format!("{}-unpacked", id.as_str()));
    let _ = std::fs::remove_dir_all(&extract_parent);
    std::fs::create_dir_all(&extract_parent)
        .map_err(|e| format!("创建解包目录失败: {e}"))?;
    let out = Command::new(&dest_image)
        .arg("--appimage-extract")
        .current_dir(&extract_parent)
        .output()
        .await
        .map_err(|e| format!("解包 AppImage 失败: {e}"))?;
    if !out.status.success() {
        return Err(format!("AppImage 免 FUSE 解包失败: {:?}", out.status.code()));
    }
    let apprun = extract_parent.join("squashfs-root").join("AppRun");
    if apprun.is_file() {
        Ok(apprun)
    } else {
        Ok(dest_image)
    }
}
