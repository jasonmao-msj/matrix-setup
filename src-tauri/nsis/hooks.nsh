; Token Matrix NSIS 升级/卸载防呆 Hook
;
; 卸载阶段在 CheckIfAppIsRunning 终止旧进程后，Windows / WebView2 / 安全软件可能仍会短暂占用
; 主程序文件映射句柄；Tauri 默认模板里的 Delete "$INSTDIR\${MAINBINARYNAME}.exe" 失败时不重试，
; 会导致父安装器在升级向导中命中 ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe" 而报“无法卸载”。
; 此处仅在主程序仍残留时做有界退避重试（最多 10 次 × 300ms ≈ 3s），正常场景 0ms 开销。
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    Push $R9
    StrCpy $R9 0
    ${DoWhile} $R9 < 10
      Sleep 300
      Delete "$INSTDIR\${MAINBINARYNAME}.exe"
      ${IfNot} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
        RMDir "$INSTDIR"
        ${ExitDo}
      ${EndIf}
      IntOp $R9 $R9 + 1
    ${Loop}
    Pop $R9
  ${EndIf}
!macroend

; 在线静默升级完成后自动安全拉起新版安装器：
; 仅在 /S 静默模式且检测到旧进程写入的 relaunch.flag 时触发，绝不影响普通安装向导或 CI E2E 静默释放；
; 通过 explorer.exe 启动新版主程序，即使本次升级因只读目录触发 UAC 提权也能自动降权回普通桌面用户会话，
; 避免以高完整性管理员令牌写入 WebView2 EBWebView 缓存导致后续普通双击启动白屏。
!macro NSIS_HOOK_POSTINSTALL
  IfSilent 0 _tm_skip_auto_relaunch
  ${If} ${FileExists} "$LOCALAPPDATA\com.tokenmatrix.setup\updates\relaunch.flag"
    Delete "$LOCALAPPDATA\com.tokenmatrix.setup\updates\relaunch.flag"
    ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
      Exec '"$WINDIR\explorer.exe" "$INSTDIR\${MAINBINARYNAME}.exe"'
    ${EndIf}
  ${EndIf}
  _tm_skip_auto_relaunch:
!macroend
