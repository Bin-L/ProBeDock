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
