; 手动安装新版时默认选中“直接覆盖安装”。Tauri 的安装模板默认选中先卸载，而我们的软件可以直接覆盖。
; ReinstallPageCheck 在模板后面才声明，所以函数放在结束页的钩子里定义。
!define MUI_CUSTOMFUNCTION_GUIINIT PreferOverwriteInstall
!macro NSIS_HOOK_PREFINISHPAGE
  Function PreferOverwriteInstall
    ReadRegStr $R0 SHCTX "${UNINSTKEY}" "DisplayVersion"
    ${If} $R0 != ""
      nsis_tauri_utils::SemverCompare "${VERSION}" $R0
      Pop $R0
      ${If} $R0 = 1
        StrCpy $ReinstallPageCheck 2
      ${EndIf}
    ${EndIf}
  FunctionEnd
!macroend

; 覆盖安装时 trace-capture.exe 可能正被后台服务或 AI 工具的 MCP 进程使用，无法直接覆盖。
; Windows 允许给运行中的程序改名，先把它挪到 trace-capture.old 目录：正在用的不受影响，重新启动后就是新版。
!macro NSIS_HOOK_PREINSTALL
  RMDir /r "$INSTDIR\trace-capture.old"
  ${If} ${FileExists} "$INSTDIR\trace-capture.exe"
    Delete "$INSTDIR\trace-capture.exe"
    ${If} ${FileExists} "$INSTDIR\trace-capture.exe"
      CreateDirectory "$INSTDIR\trace-capture.old"
      GetTempFileName $R0 "$INSTDIR\trace-capture.old"
      Delete $R0
      Rename "$INSTDIR\trace-capture.exe" $R0
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  RMDir /r "$INSTDIR\trace-capture.old"
  RMDir "$INSTDIR"
!macroend
