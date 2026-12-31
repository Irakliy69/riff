Unicode true
!include "MUI2.nsh"
!include "x64.nsh"
!include "LogicLib.nsh"
!define APPKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Riff"
!define LEGACY_URL "Software\Classes\deezer"
!define WEBVIEW "Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"

Name "Riff"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\Riff"
RequestExecutionLevel user
SetCompressor /SOLID lzma
!define MUI_ICON "${ICONFILE}"
!define MUI_UNICON "${ICONFILE}"
VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "Riff"
VIAddVersionKey "FileDescription" "Riff Setup"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "Riff contributors"

!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\riff.exe"
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Russian"

LangString CloseApp ${LANG_ENGLISH} "Quit Riff from the tray, then click Retry."
LangString CloseApp ${LANG_RUSSIAN} "Выйдите из Riff через меню трея и нажмите «Повторить»."
LangString NeedRuntime ${LANG_ENGLISH} "The player needs Microsoft Edge WebView2 Runtime. Open the Microsoft download page?"
LangString NeedRuntime ${LANG_RUSSIAN} "Плееру требуется Microsoft Edge WebView2 Runtime. Открыть страницу загрузки Microsoft?"

!macro CheckRunning PROGRAM
  ${If} ${FileExists} "$INSTDIR\${PROGRAM}"
  retry_${PROGRAM}:
    ClearErrors
    FileOpen $0 "$INSTDIR\${PROGRAM}" a
    ${If} ${Errors}
      MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$(CloseApp)" /SD IDCANCEL IDRETRY retry_${PROGRAM}
      Abort
    ${Else}
      FileClose $0
    ${EndIf}
  ${EndIf}
!macroend

; Versions 0.1.x registered deezer:// directly. Riff Link no longer uses
; that handler. Only retire values owned by this exact installation.
!macro RetireLegacyHandler
  ReadRegStr $3 HKCU "${LEGACY_URL}\shell\open\command" ""
  ${If} $3 == '"$INSTDIR\riff.exe" "%1"'
    DeleteRegValue HKCU "${LEGACY_URL}\shell\open\command" ""
    DeleteRegKey /ifempty HKCU "${LEGACY_URL}\shell\open\command"
    DeleteRegKey /ifempty HKCU "${LEGACY_URL}\shell\open"
    DeleteRegKey /ifempty HKCU "${LEGACY_URL}\shell"
    ReadRegStr $3 HKCU "${LEGACY_URL}\DefaultIcon" ""
    ${If} $3 == '"$INSTDIR\riff.exe",0'
      DeleteRegValue HKCU "${LEGACY_URL}\DefaultIcon" ""
      DeleteRegKey /ifempty HKCU "${LEGACY_URL}\DefaultIcon"
    ${EndIf}
    ReadRegStr $3 HKCU "${LEGACY_URL}" ""
    ${If} $3 == "URL:Deezer Protocol"
      DeleteRegValue HKCU "${LEGACY_URL}" ""
      ReadRegStr $3 HKCU "${LEGACY_URL}" "URL Protocol"
      ${If} $3 == ""
        DeleteRegValue HKCU "${LEGACY_URL}" "URL Protocol"
      ${EndIf}
    ${EndIf}
    DeleteRegKey /ifempty HKCU "${LEGACY_URL}"
  ${EndIf}
!macroend

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "Riff requires Windows x64." /SD IDOK
    Abort
  ${EndIf}
  SetRegView 32
  ReadRegStr $0 HKLM "${WEBVIEW}" "pv"
  ${If} $0 == ""
  ${OrIf} $0 == "0.0.0.0"
    ReadRegStr $0 HKCU "${WEBVIEW}" "pv"
  ${EndIf}
  ${If} $0 == ""
  ${OrIf} $0 == "0.0.0.0"
    MessageBox MB_YESNO|MB_ICONINFORMATION "$(NeedRuntime)" /SD IDNO IDNO skipWebView
    ExecShell "open" "https://developer.microsoft.com/microsoft-edge/webview2/#download"
    skipWebView:
  ${EndIf}
FunctionEnd

Section "Riff"
  SetShellVarContext current
  SetRegView 64
  !insertmacro CheckRunning "riff.exe"
  !insertmacro CheckRunning "riff-player.exe"
  SetOutPath "$INSTDIR"
  File "${BINDIR}\riff.exe"
  File "${BINDIR}\riff-player.exe"
  File "${FONTLICENSE}"
  !ifdef WITH_LOADER
    File "${BINDIR}\WebView2Loader.dll"
  !endif
  !ifdef WITH_PTHREAD
    File "${BINDIR}\libwinpthread-1.dll"
  !endif
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  !insertmacro RetireLegacyHandler
  StrCpy $2 '"$INSTDIR\Uninstall.exe"'
  ReadRegStr $0 HKCU "${APPKEY}" "InstallLocation"
  ${If} "$0" == ""
    ReadRegStr $1 HKCU "${APPKEY}" "UninstallString"
    ${If} "$1" != ""
    ${AndIf} "$1" != "$2"
      StrCpy $0 "$1"
    ${EndIf}
  ${EndIf}
  ${IfNot} ${Silent}
  ${OrIf} "$INSTDIR" == "$LOCALAPPDATA\Programs\Riff"
  ${OrIf} "$0" == ""
  ${OrIf} "$0" == "$INSTDIR"
    CreateShortcut "$SMPROGRAMS\Riff.lnk" "$INSTDIR\riff.exe"
    WriteRegStr HKCU "${APPKEY}" "DisplayName" "Riff"
    WriteRegStr HKCU "${APPKEY}" "DisplayIcon" "$INSTDIR\riff.exe"
    WriteRegStr HKCU "${APPKEY}" "DisplayVersion" "${VERSION}"
    WriteRegStr HKCU "${APPKEY}" "InstallLocation" "$INSTDIR"
    WriteRegStr HKCU "${APPKEY}" "UninstallString" "$2"
    WriteRegStr HKCU "${APPKEY}" "QuietUninstallString" '$2 /S'
    WriteRegDWORD HKCU "${APPKEY}" "NoModify" 1
    WriteRegDWORD HKCU "${APPKEY}" "NoRepair" 1
  ${EndIf}
SectionEnd

Section "Uninstall"
  SetShellVarContext current
  SetRegView 64
  !insertmacro CheckRunning "riff.exe"
  !insertmacro CheckRunning "riff-player.exe"
  !insertmacro RetireLegacyHandler
  ReadRegStr $0 HKCU "${APPKEY}" "InstallLocation"
  ${If} "$0" == ""
    StrCpy $2 '"$INSTDIR\Uninstall.exe"'
    ReadRegStr $1 HKCU "${APPKEY}" "UninstallString"
    ${If} "$1" != ""
    ${AndIf} "$1" != "$2"
      StrCpy $0 "$1"
    ${EndIf}
  ${EndIf}
  ${If} "$0" == ""
  ${OrIf} "$0" == "$INSTDIR"
    Delete "$SMPROGRAMS\Riff.lnk"
    DeleteRegKey HKCU "${APPKEY}"
  ${EndIf}
  Delete "$INSTDIR\riff.exe"
  Delete "$INSTDIR\riff-player.exe"
  Delete "$INSTDIR\WebView2Loader.dll"
  Delete "$INSTDIR\libwinpthread-1.dll"
  Delete "$INSTDIR\OFL.txt"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
