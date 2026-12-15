; wash NSIS installer
;
; Build (from the repository root):
;   makensis -DAPP_VERSION=0.1.0 -DAPP_ARCH=arm64 \
;            -DSTAGE_DIR=dist/wash-windows-arm64-cli \
;            -DOUTFILE=dist/wash-windows-arm64-setup.exe packaging/installer.nsi
;
; Installs per-user into %LOCALAPPDATA%\Programs\wash (no administrator rights
; required), registers an uninstaller under Add/Remove Programs, and removes
; everything on uninstall.

Unicode true
!include "MUI2.nsh"

!ifndef APP_VERSION
  !define APP_VERSION "0.1.0"
!endif
!ifndef APP_ARCH
  !define APP_ARCH "x64"
!endif
!ifndef STAGE_DIR
  !define STAGE_DIR "stage"
!endif
!ifndef OUTFILE
  !define OUTFILE "wash-setup.exe"
!endif

Name "wash ${APP_ARCH}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\wash"
InstallDirRegKey HKCU "Software\wash" "InstallDir"
RequestExecutionLevel user
ShowInstDetails show
ShowUninstDetails show

!define MUI_ABORTWARNING
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Section "wash ${APP_ARCH} (required)" SecInstall
  SectionIn RO
  ; Change the compiler's working directory to the staged payload and use a
  ; relative wildcard: this avoids mixed separator / wildcard handling
  ; differences between Windows and POSIX makensis.
  !cd "${STAGE_DIR}"
  SetOutPath "$INSTDIR"
  File /r *
  WriteUninstaller "$INSTDIR\uninstall.exe"

  WriteRegStr HKCU "Software\wash" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\wash" "Version" "${APP_VERSION}"
  WriteRegStr HKCU "Software\wash" "Arch" "${APP_ARCH}"

  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\wash" "DisplayName" "wash (${APP_ARCH})"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\wash" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\wash" "Publisher" "helloyou2012"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\wash" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\wash" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\wash" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\wash" "NoRepair" 1
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\uninstall.exe"
  RMDir /r "$INSTDIR"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\wash"
  DeleteRegKey HKCU "Software\wash"
SectionEnd
