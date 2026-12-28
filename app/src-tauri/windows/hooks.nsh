; LiteHands' own steps in the installer script Tauri writes (tauri.conf.json: bundle > windows > nsis > installerHooks).
;
; WHY. NSIS deletes THROUGH a folder link (a junction, mklink /D): "RMDir /r" on a folder with a link in it deletes the
; files BEHIND the link. Measured for electron-builder's NSIS 3.0.4.1 by the LiteImage release work and for the NSIS
; 3.11 that builds this installer (28 Dec 2026: 5 of 5 throwaway files behind two junctions were gone).
; Where Tauri's script can reach through a link, read in the script it writes:
;   1. the uninstaller's tick box "Delete the application data": RmDir /r on %APPDATA%\<identifier> and
;      %LOCALAPPDATA%\<identifier> (WebView2's browser data);
;   2. the folder "ffmpeg" in the program folder: its files are written at install and deleted at uninstall BY NAME,
;      so if that folder were itself a link, the nine files of that name behind it would be overwritten or deleted.
; Nothing else in the program folder is deleted recursively: a link a customer puts there is not entered.
; So before either step the links are taken out. Only the link goes, never what it points to. If a link cannot be
; taken out, the step that would reach through it does not happen, and a sentence says so.

!include LogicLib.nsh

; ---- begin: assets\links-out.nsh of LiteImage (commit b4a50c43), unchanged, so that every app has the same piece ----
; The uninstaller electron-builder makes deletes THROUGH a folder link (junction, mklink /D): the files behind it are gone,
; and it runs at every update. So the links are taken out of the program folder before it runs. Only the link goes, never
; what it points to. The same step stands in the app's own uninstaller.
;
;   !insertmacro linksOutFunctions ""                        once, outside a section ("un." in an uninstaller)
;   !insertmacro linksOut "" "$folder" "check" $result       changes nothing; $result is "" or the first link that would stay
;   !insertmacro linksOut "" "$folder" "remove" $result      takes them out;  $result is "" or the link that stayed
;
; $folder may be a link itself: it is the program folder, and only what lies in it is looked at.
; Files that a customer is to keep are moved BEFORE "remove": the rescue has to see the links.

!macro linksOutFunctions UN
  ; Push a folder, pop "yes" or "". Only a link to another place counts, not e.g. a OneDrive folder (name surrogate bit of the tag).
  Function ${UN}isFolderLink
    Exch $R0
    Push $R1
    Push $R2
    Push $R3
    System::Call 'kernel32::FindFirstFileW(w R0, @ .R1) p .R2'
    StrCpy $R0 ""
    ${if} $R2 != -1
      System::Call '*$R1(i .R3, &i32, i .R1)'
      System::Call 'kernel32::FindClose(p R2)'
      IntOp $R2 $R3 & 0x410
      IntOp $R1 $R1 & 0x20000000
      ${if} $R2 = 0x410
      ${andIf} $R1 <> 0
        StrCpy $R0 "yes"
      ${endIf}
    ${endIf}
    Pop $R3
    Pop $R2
    Pop $R1
    Exch $R0
  FunctionEnd

  ; Push "check" or "remove", push a folder, pop "" or the link that stays.
  Function ${UN}linksOut
    Exch $R0
    Exch
    Exch $R1
    Push $R2
    Push $R3
    Push $R4
    StrCpy $R4 ""
    StrCpy $R3 ""
    ${if} $R0 != ""   ; else it would look through the whole drive
      FindFirst $R2 $R3 "$R0\*.*"
    ${endIf}
    ${doWhile} $R3 != ""
      ${if} $R3 != "."
      ${andIf} $R3 != ".."
      ${andIf} ${FileExists} "$R0\$R3\*.*"
        StrCpy $R3 "$R0\$R3"
        Push $R3
        Call ${UN}isFolderLink
        Pop $R4
        ${if} $R4 == ""
          Push $R1
          Push $R3
          Call ${UN}linksOut
          Pop $R4
        ${elseIf} $R1 == "remove"
          System::Call 'kernel32::SetFileAttributesW(w R3, i 0x80)'
          System::Call 'kernel32::RemoveDirectoryW(w R3) i .R4'
          ${if} $R4 = 0
            StrCpy $R4 $R3
          ${else}
            StrCpy $R4 ""
          ${endIf}
        ${else}
          ; The link itself, opened for deleting and closed again.
          System::Call 'kernel32::CreateFileW(w R3, i 0x10000, i 7, p 0, i 3, i 0x02200000, p 0) p .R4'
          ${if} $R4 = -1
            StrCpy $R4 $R3
          ${else}
            System::Call 'kernel32::CloseHandle(p R4)'
            StrCpy $R4 ""
          ${endIf}
        ${endIf}
        ${if} $R4 != ""
          ${exitDo}
        ${endIf}
      ${endIf}
      FindNext $R2 $R3
    ${loop}
    ${if} $R0 != ""
      FindClose $R2
    ${endIf}
    StrCpy $R0 $R4
    Pop $R4
    Pop $R3
    Pop $R2
    Pop $R1
    Exch $R0
  FunctionEnd
!macroend

!macro linksOut UN FOLDER MODE RESULT
  Push "${MODE}"
  Push "${FOLDER}"
  Call ${UN}linksOut
  Pop ${RESULT}
!macroend
; ---- end of the copy ----

; The installer itself only needs isFolderLink (for "ffmpeg"); the function it does not call is no fault.
!pragma warning push
!pragma warning disable 6010
!insertmacro linksOutFunctions ""
!pragma warning pop
!insertmacro linksOutFunctions "un."

; If the folder "ffmpeg" in the program folder is a link: take the link out. ${RESULT} is "" or the link that stayed.
!macro ffmpegLinkOut UN RESULT
  Push "$INSTDIR\ffmpeg"
  Call ${UN}isFolderLink
  Pop ${RESULT}
  ${If} ${RESULT} == "yes"
    System::Call 'kernel32::SetFileAttributesW(w "$INSTDIR\ffmpeg", i 0x80)'
    System::Call 'kernel32::RemoveDirectoryW(w "$INSTDIR\ffmpeg") i .s'
    Pop ${RESULT}
    ${If} ${RESULT} = 0
      StrCpy ${RESULT} "$INSTDIR\ffmpeg"
    ${Else}
      StrCpy ${RESULT} ""
    ${EndIf}
  ${EndIf}
!macroend

; Runs first in the install section, before any file is written.
!macro NSIS_HOOK_PREINSTALL
  Push $R9
  !insertmacro ffmpegLinkOut "" $R9
  ${If} $R9 != ""
    MessageBox MB_ICONSTOP|MB_OK "LiteHands was not installed. The folder $R9 is a link to another place and could not be taken out; LiteHands' own files would have been written to that other place. Remove the link and start the setup again." /SD IDOK
    Pop $R9
    Abort
  ${EndIf}
  Pop $R9
!macroend

; Runs first in the uninstall section (also when a new version's setup runs the old uninstaller).
!macro NSIS_HOOK_PREUNINSTALL
  ; The paths below are the current user's. Tauri sets that for this install mode; another mode needs another look.
  !if "${INSTALLMODE}" != "currentUser"
    !error "hooks.nsh: the links step reads the current user's folders; look at it again before another install mode"
  !endif
  Push $R9
  !insertmacro ffmpegLinkOut "un." $R9
  ${If} $R9 != ""
    MessageBox MB_ICONSTOP|MB_OK "LiteHands was not removed. The folder $R9 is a link to another place and could not be taken out; files in that other place would have been deleted. Remove the link and try again." /SD IDOK
    Pop $R9
    Abort
  ${EndIf}
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    !insertmacro linksOut "un." "$APPDATA\${BUNDLEID}" "remove" $R9
    ${If} $R9 == ""
      !insertmacro linksOut "un." "$LOCALAPPDATA\${BUNDLEID}" "remove" $R9
    ${EndIf}
    ${If} $R9 != ""
      ; The step that would reach through the link does not happen.
      StrCpy $DeleteAppDataCheckboxState 0
      MessageBox MB_ICONEXCLAMATION|MB_OK "LiteHands' browser data was left where it is: $R9 is a link to another place and could not be taken out. Nothing behind the link was touched." /SD IDOK
    ${EndIf}
  ${EndIf}
  Pop $R9
!macroend
