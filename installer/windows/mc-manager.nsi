; MC Manager — Windows installer (NSIS 3, Unicode, 64-bit stub)
;
; Built by ../../build-win.sh, which passes:
;   /DAPP_VERSION=0.1.0          version from Cargo.toml
;   /DSRC_DIR=<dir>              folder with mc-manager.exe, icon.ico, icon.png
;   /DOUT_FILE=<path>            where to write the setup .exe
;
; Installs per-user (no admin prompt) into
;   %LOCALAPPDATA%\Programs\MC Manager
; which matches where the app keeps its data (%LOCALAPPDATA%\MCManager).
; The uninstaller leaves that data alone unless the user asks to delete it.

Unicode true
Target amd64-unicode
ManifestDPIAware true
SetCompressor /SOLID lzma

!ifndef APP_VERSION
  !define APP_VERSION "0.0.0"
!endif
!ifndef SRC_DIR
  !error "SRC_DIR not defined (pass /DSRC_DIR=...)"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "MCManager-Setup-${APP_VERSION}.exe"
!endif

!define APP_NAME      "MC Manager"
!define APP_EXE       "mc-manager.exe"
!define APP_PUBLISHER "MC Manager"
!define APP_DATA_DIR  "$LOCALAPPDATA\MCManager"
!define UNINST_KEY    "Software\Microsoft\Windows\CurrentVersion\Uninstall\MCManager"
!define APP_REG_KEY   "Software\MCManager"

!include "MUI2.nsh"
!include "x64.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

Name "${APP_NAME}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\${APP_NAME}"
InstallDirRegKey HKCU "${APP_REG_KEY}" "InstallDir"
RequestExecutionLevel user
BrandingText "${APP_NAME} ${APP_VERSION}"

; File properties of the setup exe (Explorer > Properties > Details).
; VIProductVersion needs four numeric parts.
VIProductVersion "${APP_VERSION}.0"
VIAddVersionKey "ProductName"     "${APP_NAME}"
VIAddVersionKey "ProductVersion"  "${APP_VERSION}"
VIAddVersionKey "FileVersion"     "${APP_VERSION}"
VIAddVersionKey "FileDescription" "${APP_NAME} Setup"
VIAddVersionKey "CompanyName"     "${APP_PUBLISHER}"
VIAddVersionKey "LegalCopyright"  "${APP_PUBLISHER}"

; ---------------------------------------------------------------- UI
!define MUI_ICON   "${SRC_DIR}\icon.ico"
!define MUI_UNICON "${SRC_DIR}\icon.ico"
!define MUI_ABORTWARNING
!define MUI_COMPONENTSPAGE_SMALLDESC

!define MUI_WELCOMEPAGE_TITLE "Welcome to ${APP_NAME} ${APP_VERSION} Setup"
!define MUI_WELCOMEPAGE_TEXT "This will install ${APP_NAME}, a Minecraft installation, mod and server manager.$\r$\n$\r$\nNo administrator rights are needed: it is installed for your user only.$\r$\n$\r$\nClick Next to continue."
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Start ${APP_NAME} now"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

; ---------------------------------------------------------------- helpers

; Delete a file, offering Retry while it is locked (app still running).
!macro DeleteWithRetry FILE
  !define _DWR_ID ${__LINE__}
  retry_${_DWR_ID}:
  ClearErrors
  Delete "${FILE}"
  ${If} ${Errors}
  ${AndIf} ${FileExists} "${FILE}"
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION \
      "${APP_NAME} seems to be running.$\r$\nClose it and click Retry." \
      /SD IDCANCEL IDRETRY retry_${_DWR_ID}
    Abort "${APP_NAME} is still running."
  ${EndIf}
  !undef _DWR_ID
!macroend

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "${APP_NAME} requires 64-bit Windows." /SD IDOK
    Abort
  ${EndIf}
FunctionEnd

; ---------------------------------------------------------------- sections

Section "!${APP_NAME}" SecApp
  SectionIn RO
  SetOutPath "$INSTDIR"
  ; Upgrading over a running copy would fail half-way; check first.
  ${If} ${FileExists} "$INSTDIR\${APP_EXE}"
    !insertmacro DeleteWithRetry "$INSTDIR\${APP_EXE}"
  ${EndIf}

  File "${SRC_DIR}\${APP_EXE}"
  File "${SRC_DIR}\icon.ico"
  File "${SRC_DIR}\icon.png"
  File /nonfatal "${SRC_DIR}\README.md"

  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; Start menu
  CreateShortcut "$SMPROGRAMS\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0

  ; Add/Remove Programs entry (per-user)
  WriteRegStr HKCU "${APP_REG_KEY}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName"     "${APP_NAME}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion"  "${APP_VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher"       "${APP_PUBLISHER}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon"     "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" "$\"$INSTDIR\uninstall.exe$\""
  WriteRegStr HKCU "${UNINST_KEY}" "QuietUninstallString" "$\"$INSTDIR\uninstall.exe$\" /S"
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINST_KEY}" "EstimatedSize" "$0"
SectionEnd

Section "Desktop shortcut" SecDesktop
  CreateShortcut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecApp}     "The ${APP_NAME} application (required)."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "Put a ${APP_NAME} shortcut on the desktop."
!insertmacro MUI_FUNCTION_DESCRIPTION_END

; ---------------------------------------------------------------- uninstall

Section "Uninstall"
  !insertmacro DeleteWithRetry "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\icon.ico"
  Delete "$INSTDIR\icon.png"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\${APP_NAME}.lnk"
  Delete "$DESKTOP\${APP_NAME}.lnk"

  DeleteRegKey HKCU "${UNINST_KEY}"
  DeleteRegKey HKCU "${APP_REG_KEY}"

  ; User data (installations, worlds, backups, settings) is kept unless the
  ; user explicitly asks to remove it. Silent uninstalls always keep it.
  ${If} ${FileExists} "${APP_DATA_DIR}\*.*"
    MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 \
      "Also delete all ${APP_NAME} data?$\r$\n$\r$\nThis removes your installations, worlds, servers, backups and settings in:$\r$\n${APP_DATA_DIR}$\r$\n$\r$\nChoose No to keep them (recommended)." \
      /SD IDNO IDNO keep_data
    RMDir /r "${APP_DATA_DIR}"
    keep_data:
  ${EndIf}
SectionEnd
