; The Windows installer for open-emulator. Built by `cargo xtask dist`, which passes:
;
;   /DVERSION=x.y.z      the app's version
;   /DSTAGE=<folder>     the staged app: open-emulator.exe, open-vmm.exe, android\, and the licence files
;   /DOUTFILE=<path>     where to write the installer
;   /DICON=<path>        optional: the app icon (.ico)
;
; Per-user, like the Electron installer it replaces: no administrator rights, installed under
; %LOCALAPPDATA%\Programs\open-emulator, the folder changeable. App data (settings, the account,
; the downloaded Android) is never touched by installing or uninstalling.
;
; It also takes over from the Electron version. That version's updater runs the newest release's
; installer with `--updated /S --force-run` and no folder; this installer finds the folder in the
; Electron version's own record of it, removes the Electron files there, that version's entry in
; Apps & features and its record, then puts itself in their place. Shortcuts keep their paths, so
; the ones the user has keep working.

Unicode true
SetCompressor /SOLID lzma
RequestExecutionLevel user

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

!ifndef VERSION
  !error "pass /DVERSION=x.y.z"
!endif
!ifndef STAGE
  !error "pass /DSTAGE=<folder holding the staged app>"
!endif
!ifndef OUTFILE
  !define OUTFILE "open-emulator-Setup-${VERSION}.exe"
!endif

!define APP "open-emulator"
!define EXE "open-emulator.exe"
!define VMM "open-vmm.exe"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP}"
!define SETTINGS_KEY "Software\${APP}"
; Where the Electron version recorded its folder: under its app GUID, which electron-builder
; derives from the appId, com.openemulator.desktop. v0.2.0 is the only Electron release.
!define ELECTRON_KEY "Software\1e45ca69-6354-5adb-b55f-edb5c830d549"

Name "${APP}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\${APP}"
InstallDirRegKey HKCU "${SETTINGS_KEY}" "InstallLocation"
BrandingText "${APP} ${VERSION}"

VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "${APP}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "FileDescription" "${APP} installer"
VIAddVersionKey "CompanyName" "open-emulator contributors"
VIAddVersionKey "LegalCopyright" "open-emulator contributors"

!ifdef ICON
  !define MUI_ICON "${ICON}"
  !define MUI_UNICON "${ICON}"
!endif
!define MUI_ABORTWARNING

!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\${EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Start ${APP}"
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

; Sets $R2 to 1 when $R1 occurs in $R0 (case-insensitive, as StrCmp is), else 0.
Function StrContains
  Push $R3
  Push $R4
  Push $R5
  StrLen $R3 $R1
  StrCpy $R4 0
  StrCpy $R2 0
  loop:
    StrCpy $R5 $R0 $R3 $R4
    StrCmp $R5 "" done
    StrCmp $R5 $R1 found
    IntOp $R4 $R4 + 1
    Goto loop
  found:
    StrCpy $R2 1
  done:
  Pop $R5
  Pop $R4
  Pop $R3
FunctionEnd

; Asks a running copy to close (the same request as its close button, so it lets the emulator's
; window go before it exits) and waits until it has, for a minute at most: it sees a stop of Android
; through first. Leaves in $0 whether its program is free to be replaced. As long as it runs, Windows
; does not let anybody write to it.
!macro CloseRunningApp
  nsExec::Exec '"$SYSDIR\taskkill.exe" /IM ${EXE}'
  Pop $0
  StrCpy $0 0
  ${For} $1 0 120
    ${IfNot} ${FileExists} "$INSTDIR\${EXE}"
      StrCpy $0 1
      ${Break}
    ${EndIf}
    ClearErrors
    FileOpen $2 "$INSTDIR\${EXE}" a
    ${IfNot} ${Errors}
      FileClose $2
      StrCpy $0 1
      ${Break}
    ${EndIf}
    Sleep 500
    ; With Android running it asks what to do with it. Asked to close again it goes, and leaves Android be: an
    ; update needs no stop, and the uninstaller stops Android itself.
    ${If} $1 == 4
      nsExec::Exec '"$SYSDIR\taskkill.exe" /IM ${EXE}'
      Pop $2
    ${EndIf}
  ${Next}
  ClearErrors
!macroend

; Android goes on running while the app is updated, on its virtual PC, whose file cannot be replaced
; as long as it runs. It can be renamed, though, and a later install deletes it.
Function MakeRoomForVmm
  Delete "$INSTDIR\open-vmm.*.old"
  Delete "$INSTDIR\${VMM}"
  ${For} $0 0 99
    ${IfNot} ${FileExists} "$INSTDIR\${VMM}"
      ${Break}
    ${EndIf}
    Rename "$INSTDIR\${VMM}" "$INSTDIR\open-vmm.$0.old"
  ${Next}
  ClearErrors
FunctionEnd

; With no folder given (/D=), the installer goes where this app already is (InstallDirRegKey found
; that) or else where the Electron version is, so an update from it lands in the same folder.
Function .onInit
  ReadRegStr $0 HKCU "${SETTINGS_KEY}" "InstallLocation"
  ${If} $0 == ""
  ${AndIf} $INSTDIR == "$LOCALAPPDATA\Programs\${APP}"
    ReadRegStr $0 HKCU "${ELECTRON_KEY}" "InstallLocation"
    ${If} $0 != ""
    ${AndIf} ${FileExists} "$0\resources\app.asar"
      StrCpy $INSTDIR $0
    ${EndIf}
  ${EndIf}
FunctionEnd

; Removes the Electron version from the folder this one goes into, file by file: never the folder
; as a whole, which the user may have chosen to be somewhere that holds other things. Then its
; entry in Apps & features and its record of the folder. A copy in another folder is left alone,
; entry and all: it is still installed, and can still be uninstalled.
Function RemoveElectron
  ${IfNot} ${FileExists} "$INSTDIR\resources\app.asar"
    Return
  ${EndIf}
  RMDir /r "$INSTDIR\resources"
  RMDir /r "$INSTDIR\locales"
  Delete "$INSTDIR\*.pak"
  Delete "$INSTDIR\*.dll"
  Delete "$INSTDIR\*.bin"
  Delete "$INSTDIR\*.dat"
  Delete "$INSTDIR\vk_swiftshader_icd.json"
  Delete "$INSTDIR\LICENSE.electron.txt"
  Delete "$INSTDIR\LICENSES.chromium.html"
  Delete "$INSTDIR\Uninstall ${APP}.exe"
  Delete "$INSTDIR\${EXE}"

  ; Its entry in Apps & features, recognised by its uninstaller being the one in this folder.
  StrCpy $3 0
  next_key:
    EnumRegKey $1 HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall" $3
    StrCmp $1 "" keys_done
    ReadRegStr $R0 HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\$1" "UninstallString"
    StrCpy $R1 "$INSTDIR\Uninstall ${APP}.exe"
    Call StrContains
    ${If} $R2 == 1
    ${AndIf} $1 != "${APP}"
      DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\$1"
      Goto next_key
    ${EndIf}
    IntOp $3 $3 + 1
    Goto next_key
  keys_done:

  ReadRegStr $0 HKCU "${ELECTRON_KEY}" "InstallLocation"
  ${If} $0 == $INSTDIR
    DeleteRegKey HKCU "${ELECTRON_KEY}"
  ${EndIf}
FunctionEnd

Section "${APP}"
  !insertmacro CloseRunningApp
  Delete "$INSTDIR\open-emulator.old"
  ${If} $0 == 0
    ; It does not close. A program that runs can still be renamed, and the next install deletes it.
    Rename "$INSTDIR\${EXE}" "$INSTDIR\open-emulator.old"
    ClearErrors
  ${EndIf}
  ; Whether this is an update, for the shortcut below.
  ReadRegStr $R9 HKCU "${UNINSTALL_KEY}" "DisplayVersion"
  ClearErrors
  SetOutPath "$INSTDIR"
  Call RemoveElectron
  Call MakeRoomForVmm
  File /r "${STAGE}\*.*"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  WriteRegStr HKCU "${SETTINGS_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${APP}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "open-emulator contributors"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${EXE}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "EstimatedSize" $0

  CreateShortCut "$SMPROGRAMS\${APP}.lnk" "$INSTDIR\${EXE}"
  ; Not again on an update: someone who deleted it does not want it.
  ${If} $R9 == ""
  ${OrIf} ${FileExists} "$DESKTOP\${APP}.lnk"
    CreateShortCut "$DESKTOP\${APP}.lnk" "$INSTDIR\${EXE}"
  ${EndIf}

  ; An update, from the Electron updater or this app's own, asks for the app to come back.
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "--force-run" $R1
  ${IfNot} ${Errors}
    Exec '"$INSTDIR\${EXE}"'
  ${EndIf}
SectionEnd

Section "Uninstall"
  !insertmacro CloseRunningApp
  ${If} $0 == 0
    MessageBox MB_OK|MB_ICONEXCLAMATION "${APP} is still open and does not close. Close it, then uninstall it again." /SD IDOK
    SetErrorLevel 2
    Abort
  ${EndIf}
  ; Android may still run, without a window: the app is what stops it, and lets it save itself.
  ExecWait '"$INSTDIR\${EXE}" --stop-android'
  ClearErrors
  Delete "$INSTDIR\${EXE}"
  Delete "$INSTDIR\open-emulator.old"
  Delete "$INSTDIR\${VMM}"
  Delete "$INSTDIR\open-vmm.*.old"
  ; It did not stop: without the app, nobody could stop it any more.
  ${If} ${FileExists} "$INSTDIR\open-vmm.*"
    nsExec::Exec '"$SYSDIR\taskkill.exe" /F /IM ${VMM}'
    Pop $0
    Sleep 1000
    Delete "$INSTDIR\${VMM}"
    Delete "$INSTDIR\open-vmm.*.old"
  ${EndIf}
  Delete "$INSTDIR\uninstall.exe"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\LICENSING.md"
  Delete "$INSTDIR\THIRD-PARTY-NOTICES.md"
  Delete "$INSTDIR\THIRD-PARTY-LICENSES.txt"
  RMDir /r "$INSTDIR\android\profiles"
  RMDir /r "$INSTDIR\android\devices"
  RMDir /r "$INSTDIR\android\config"
  Delete "$INSTDIR\android\*.md"
  Delete "$INSTDIR\android\VERSION.txt"
  Delete "$INSTDIR\android\apps\.gitkeep"
  ; App files that the user put there stay.
  RMDir "$INSTDIR\android\apps"
  RMDir "$INSTDIR\android"
  ; Only if it is now empty: the folder may hold things that are not ours.
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\${APP}.lnk"
  Delete "$DESKTOP\${APP}.lnk"
  Delete "$LOCALAPPDATA\open-emulator-updater\open-emulator-Setup-*.exe*"
  RMDir "$LOCALAPPDATA\open-emulator-updater"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  DeleteRegKey HKCU "${SETTINGS_KEY}"
  ; Settings, the account and the downloaded Android are the user's, and stay.
SectionEnd
