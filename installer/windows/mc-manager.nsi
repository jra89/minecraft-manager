; MC Manager — Windows installer (NSIS 3, Unicode, 64-bit stub)
;
; Built by ../../build.sh, which passes:
;   /DAPP_VERSION=<x.y.z>        version from Cargo.toml
;   /DSRC_DIR=<dir>              folder with mc-manager.exe, icon.ico, icon.png
;   /DOUT_FILE=<path>            where to write the setup .exe
;
; Installs per-user (no admin prompt) into
;   %LOCALAPPDATA%\Programs\MC Manager
; which matches where the app keeps its data (%LOCALAPPDATA%\MCManager).
; The uninstaller leaves that data alone unless the user asks to delete it.
;
; An existing installation is updated in place: an older version after asking,
; the same or a newer one is left alone. The app updates itself by running this
; setup with /UPDATE, which asks nothing, waits for the app to close and starts
; it again.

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
!include "Sections.nsh"
!include "WordFunc.nsh"

; "1" when an older version is replaced.
Var Updating
; "1" when the app itself started this setup (/UPDATE).
Var FromApp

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

; An update keeps the choices made when installing.
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipWhenUpdating
!insertmacro MUI_PAGE_WELCOME
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipWhenUpdating
!insertmacro MUI_PAGE_COMPONENTS
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipWhenUpdating
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipWhenFromApp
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

; The app that started this setup is closing: give it up to 30 seconds.
Function WaitForApp
  DetailPrint "Waiting for ${APP_NAME} to close..."
  ${For} $R0 1 60
    ClearErrors
    Delete "$INSTDIR\${APP_EXE}"
    ${IfNot} ${Errors}
      ${Break}
    ${EndIf}
    Sleep 500
  ${Next}
FunctionEnd

Function SkipWhenUpdating
  ${If} $Updating == 1
    Abort
  ${EndIf}
FunctionEnd

Function SkipWhenFromApp
  ${If} $FromApp == 1
    Abort
  ${EndIf}
FunctionEnd

; ---------------------------------------------------------------- sections

Section "!${APP_NAME}" SecApp
  SectionIn RO
  SetOutPath "$INSTDIR"
  ; Upgrading over a running copy would fail half-way; check first.
  ${If} ${FileExists} "$INSTDIR\${APP_EXE}"
    ${If} $FromApp == 1
      Call WaitForApp
    ${EndIf}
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

; ---------------------------------------------------------------- start and end

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "${APP_NAME} requires 64-bit Windows." /SD IDOK
    Abort
  ${EndIf}

  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/UPDATE" $R1
  ${IfNot} ${Errors}
    StrCpy $FromApp 1
    SetAutoClose true
  ${EndIf}

  ; An entry without the program is a damaged installation: install normally.
  ReadRegStr $R0 HKCU "${UNINST_KEY}" "DisplayVersion"
  ReadRegStr $R1 HKCU "${UNINST_KEY}" "InstallLocation"
  ${If} $R0 == ""
  ${OrIf} $R1 == ""
  ${OrIfNot} ${FileExists} "$R1\${APP_EXE}"
    Return
  ${EndIf}

  ; $R2: 0 = same version, 1 = installed is older, 2 = installed is newer
  ${VersionCompare} "${APP_VERSION}" "$R0" $R2
  ${If} $R2 == 0
    MessageBox MB_OK|MB_ICONINFORMATION \
      "${APP_NAME} ${APP_VERSION} is already installed. There is nothing to update." /SD IDOK
    Quit
  ${ElseIf} $R2 == 2
    MessageBox MB_OK|MB_ICONINFORMATION \
      "A newer version of ${APP_NAME} ($R0) is already installed. There is nothing to update." /SD IDOK
    Quit
  ${EndIf}
  ${If} $FromApp != 1
    MessageBox MB_YESNO|MB_ICONQUESTION \
      "${APP_NAME} $R0 is installed.$\r$\n$\r$\nUpdate it to version ${APP_VERSION}? Your installations, worlds and settings are kept." \
      /SD IDYES IDYES update
    Quit
    update:
  ${EndIf}
  StrCpy $Updating 1
  StrCpy $INSTDIR $R1
  ; The desktop shortcut stays as it is, or stays away.
  !insertmacro UnselectSection ${SecDesktop}
FunctionEnd

Function .onInstSuccess
  ${If} $FromApp == 1
    Exec '"$INSTDIR\${APP_EXE}"'
  ${EndIf}
FunctionEnd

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
