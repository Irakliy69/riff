Unicode true
!include "MUI2.nsh"
!include "x64.nsh"
!include "LogicLib.nsh"
!define APPKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Riff"
!define URLKEY "Software\Classes\deezer"
!define WEBVIEW "Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"
!ifdef NSIS_WIN32_MAKENSIS
  !define SEP "\"
!else
  !define SEP "/"
!endif

Name "Riff"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\Riff"
RequestExecutionLevel user
SetCompressor /SOLID lzma
Icon "${ICONFILE}"
UninstallIcon "${ICONFILE}"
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

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "Riff requires Windows x64."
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
  File "${BINDIR}${SEP}riff.exe"
  File "${BINDIR}${SEP}riff-player.exe"
  File "${FONTLICENSE}"
  !ifdef WITH_LOADER
    File "${BINDIR}${SEP}WebView2Loader.dll"
  !endif
  !ifdef WITH_PTHREAD
    File "${BINDIR}${SEP}libwinpthread-1.dll"
  !endif
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  CreateShortcut "$SMPROGRAMS\Riff.lnk" "$INSTDIR\riff.exe"
  WriteRegStr HKCU "${APPKEY}" "DisplayName" "Riff"
  WriteRegStr HKCU "${APPKEY}" "DisplayIcon" "$INSTDIR\riff.exe"
  WriteRegStr HKCU "${APPKEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${APPKEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "${APPKEY}" "NoModify" 1
  WriteRegDWORD HKCU "${APPKEY}" "NoRepair" 1
  WriteRegStr HKCU "${URLKEY}" "" "URL:Deezer Protocol"
  WriteRegStr HKCU "${URLKEY}" "URL Protocol" ""
  WriteRegStr HKCU "${URLKEY}\DefaultIcon" "" "$INSTDIR\riff.exe,0"
  WriteRegStr HKCU "${URLKEY}\shell\open\command" "" '"$INSTDIR\riff.exe" "%1"'
SectionEnd

Section "Uninstall"
  SetShellVarContext current
  SetRegView 64
  !insertmacro CheckRunning "riff.exe"
  !insertmacro CheckRunning "riff-player.exe"
  Delete "$SMPROGRAMS\Riff.lnk"
  Delete "$INSTDIR\riff.exe"
  Delete "$INSTDIR\riff-player.exe"
  Delete "$INSTDIR\WebView2Loader.dll"
  Delete "$INSTDIR\libwinpthread-1.dll"
  Delete "$INSTDIR\OFL.txt"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "${APPKEY}"
  DeleteRegKey HKCU "${URLKEY}"
SectionEnd
