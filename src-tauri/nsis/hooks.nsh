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
