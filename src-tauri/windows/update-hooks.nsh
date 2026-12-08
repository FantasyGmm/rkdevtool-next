; Tauri CLI 2.12.4 calls the NSIS 3.13 language selector even with /P.
; Keep the saved language and the standard manual dialog, but when /P and
; /UPDATE are both present, let NSIS use its default if nothing was saved.
!macroundef MUI_LANGDLL_DISPLAY
!macro MUI_LANGDLL_DISPLAY
  !insertmacro MUI_LANGDLL_VARIABLES
  !insertmacro MUI_DEFAULT MUI_LANGDLL_WINDOWTITLE "Installer Language"
  !insertmacro MUI_DEFAULT MUI_LANGDLL_INFO "Please select a language."
  ReadRegStr $mui.LangDLL.RegistryLanguage "${MUI_LANGDLL_REGISTRY_ROOT}" "${MUI_LANGDLL_REGISTRY_KEY}" "${MUI_LANGDLL_REGISTRY_VALUENAME}"
  ${If} $mui.LangDLL.RegistryLanguage != ""
    StrCpy $LANGUAGE $mui.LangDLL.RegistryLanguage
  ${ElseIfNot} ${Silent}
    ${If} $PassiveMode != 1
    ${OrIf} $UpdateMode != 1
      LangDLL::LangDialog "${MUI_LANGDLL_WINDOWTITLE}" "${MUI_LANGDLL_INFO}" AC ${MUI_LANGDLL_LANGUAGES_CP} ""
      Pop $LANGUAGE
      ${If} $LANGUAGE == "cancel"
        Abort
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

; Define these in the same order as the two languages in tauri.conf.json;
; this hook is included before the template loads their language files.
LangString rkWaitForExit 2052 "正在等待运行中的程序退出…"
LangString rkUpdateBusy 2052 "更新已停止：程序仍在运行。请关闭所有实例，再重新更新。"
LangString rkCheckFailed 2052 "安装程序无法确认程序已退出。请关闭所有实例后重试。"
LangString rkWaitForExit 1033 "Waiting for the running application to close…"
LangString rkUpdateBusy 1033 "Update stopped: the application is still running. Close all copies and run the update again."
LangString rkCheckFailed 1033 "Setup could not verify that the application is closed. Close all copies and try again."

; Tauri calls this immediately before it writes or removes application files.
; Stock passive setup force-closes holders of the EXE, racing GUI shutdown.
!macroundef CheckIfAppIsRunning
!macro CheckIfAppIsRunning executablePath productName
  !define RkProcessCheckId ${__LINE__}

  ${IfNot} ${FileExists} "${executablePath}"
    Goto rk_check_done_${RkProcessCheckId}
  ${EndIf}
  !insertmacro RestartManager_StartSession $R0
  ${If} $R0 == ""
    Goto rk_check_error_${RkProcessCheckId}
  ${EndIf}
  !insertmacro RestartManager_RegisterFile $R0 "${executablePath}"
  ${If} $0 != "0"
    Goto rk_check_error_${RkProcessCheckId}
  ${EndIf}

  StrCpy $R4 "" ; first busy timestamp for the automatic update
  StrCpy $R5 0   ; manual setup has not yet requested a shutdown
  rk_check_${RkProcessCheckId}:
    StrCpy $R6 ""
    StrCpy $R7 ""
    System::Call 'RSTRTMGR::RmGetList(i R0, *i .R6, *i 0, p 0, *i .R7) i .r0'
    ${If} $0 == "0"
    ${AndIf} $R6 == "0"
    ${AndIf} $R7 == "0"
      !insertmacro RestartManager_EndSession $R0
      Goto rk_check_done_${RkProcessCheckId}
    ${ElseIf} $0 != "${ERROR_MORE_DATA}"
      Goto rk_check_error_${RkProcessCheckId}
    ${EndIf}

    ${If} $UpdateMode = 1
      System::Call 'kernel32::GetTickCount() i .R8'
      ${If} $R4 == ""
        StrCpy $R4 $R8
        DetailPrint "$(rkWaitForExit)"
      ${EndIf}
      ; Unsigned elapsed milliseconds also work across GetTickCount rollover.
      IntOp $R8 $R8 - $R4
      IntCmpU $R8 20000 rk_busy_${RkProcessCheckId} 0 rk_busy_${RkProcessCheckId}
      Sleep 200
      Goto rk_check_${RkProcessCheckId}
    ${EndIf}

    ; Keep stock interactive/silent behavior for ordinary install/uninstall.
    ${If} $R5 = 1
      nsis_tauri_utils::StrReplace "$(failedToKillApp)" "{{product_name}}" "${productName}"
      Pop $R1
      Goto rk_stop_${RkProcessCheckId}
    ${EndIf}
    ${IfNot} ${Silent}
    ${AndIf} $PassiveMode != 1
      nsis_tauri_utils::StrReplace "$(appRunningOkKill)" "{{product_name}}" "${productName}"
      Pop $R1
      MessageBox MB_OKCANCEL|MB_ICONEXCLAMATION "$R1" IDOK rk_close_${RkProcessCheckId}
      !insertmacro RestartManager_EndSession $R0
      Abort
    ${EndIf}
  rk_close_${RkProcessCheckId}:
    StrCpy $R5 1
    !insertmacro RestartManager_Shutdown $R0
    Goto rk_check_${RkProcessCheckId}

  rk_busy_${RkProcessCheckId}:
    StrCpy $R1 "$(rkUpdateBusy)"
    Goto rk_stop_${RkProcessCheckId}
  rk_check_error_${RkProcessCheckId}:
    StrCpy $R1 "$(rkCheckFailed)"
  rk_stop_${RkProcessCheckId}:
    ${If} $R0 != ""
      !insertmacro RestartManager_EndSession $R0
    ${EndIf}
    DetailPrint "$R1"
    MessageBox MB_OK|MB_ICONSTOP "$R1" /SD IDOK
    SetErrorLevel 2
    Abort "$R1"
  rk_check_done_${RkProcessCheckId}:
  !undef RkProcessCheckId
!macroend
