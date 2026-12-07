; Swoop: customized from cargo-packager 0.11.8's default template
; (crates/packager/src/package/nsis/installer.nsi). Changes are marked with "Swoop:".
; Rendered by `cargo packager` through scripts/package-windows.ps1.

; Set the compression algorithm.
!if "{{compression}}" == ""
  SetCompressor /SOLID lzma
!else
  SetCompressor /SOLID "{{compression}}"
!endif

Unicode true
; Swoop: render crisply on scaled displays instead of being bitmap-stretched by Windows.
ManifestDPIAware true

!include MUI2.nsh
!include FileFunc.nsh
!include x64.nsh
!include WordFunc.nsh
!include "FileAssociation.nsh"
!include "StrFunc.nsh"
!include "StrFunc.nsh"
${StrCase}
${StrLoc}

!define MANUFACTURER "{{manufacturer}}"
!define PRODUCTNAME "{{product_name}}"
!define VERSION "{{version}}"
!define VERSIONWITHBUILD "{{version_with_build}}"
!define SHORTDESCRIPTION "{{short_description}}"
!define INSTALLMODE "{{install_mode}}"
!define LICENSE "{{license}}"
!define INSTALLERICON "{{installer_icon}}"
!define SIDEBARIMAGE "{{sidebar_image}}"
!define HEADERIMAGE "{{header_image}}"
!define MAINBINARYNAME "{{main_binary_name}}"
!define MAINBINARYSRCPATH "{{main_binary_path}}"
!define IDENTIFIER "{{identifier}}"
!define COPYRIGHT "{{copyright}}"
!define OUTFILE "{{out_file}}"
!define ARCH "{{arch}}"
!define PLUGINSPATH "{{additional_plugins_path}}"
!define ALLOWDOWNGRADES "{{allow_downgrades}}"
!define DISPLAYLANGUAGESELECTOR "{{display_language_selector}}"
!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCTNAME}"
!define MANUPRODUCTKEY "Software\${MANUFACTURER}\${PRODUCTNAME}"
!define UNINSTALLERSIGNCOMMAND "{{uninstaller_sign_cmd}}"
!define ESTIMATEDSIZE "{{estimated_size}}"

Name "${PRODUCTNAME}"
; Swoop: replaces the default "Nullsoft Install System" footer.
BrandingText "${PRODUCTNAME} ${VERSION}"
OutFile "${OUTFILE}"

VIProductVersion "${VERSIONWITHBUILD}"
VIAddVersionKey "ProductName" "${PRODUCTNAME}"
VIAddVersionKey "FileDescription" "${SHORTDESCRIPTION}"
VIAddVersionKey "LegalCopyright" "${COPYRIGHT}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"

; Plugins path, currently exists for linux only
!if "${PLUGINSPATH}" != ""
    !addplugindir "${PLUGINSPATH}"
!endif

!if "${UNINSTALLERSIGNCOMMAND}" != ""
  !uninstfinalize '${UNINSTALLERSIGNCOMMAND}'
!endif

; Swoop: 应用内更新用 zip 替换安装目录里的文件，zip 根目录要带与安装时完全相同的卸载程序。
; scripts/package-windows.ps1 用 SWOOP_UNINSTALLER_OUT 给出暂存路径；!uninstfinalize 按声明顺序
; 执行，复制排在签名之后。未设置该变量时 makensis 会原样保留 $%...% 字面量，所以先显式报错。
!searchparse /noerrors "$%SWOOP_UNINSTALLER_OUT%" "$%SWOOP_UNINSTALLER_OUT" SWOOP_UNINSTALLER_OUT_UNSET
!ifdef SWOOP_UNINSTALLER_OUT_UNSET
  !error "SWOOP_UNINSTALLER_OUT is not set; build the installer with scripts/package-windows.ps1"
!endif
!uninstfinalize 'cmd /c copy /b /y "%1" "$%SWOOP_UNINSTALLER_OUT%" >nul' = 0

; Handle install mode, `perUser`, `perMachine` or `both`
!if "${INSTALLMODE}" == "perMachine"
  RequestExecutionLevel highest
!endif

!if "${INSTALLMODE}" == "currentUser"
  RequestExecutionLevel user
!endif

!if "${INSTALLMODE}" == "both"
  !define MULTIUSER_MUI
  !define MULTIUSER_INSTALLMODE_INSTDIR "${PRODUCTNAME}"
  !define MULTIUSER_INSTALLMODE_COMMANDLINE
  !if "${ARCH}" == "x64"
    !define MULTIUSER_USE_PROGRAMFILES64
  !else if "${ARCH}" == "arm64"
    !define MULTIUSER_USE_PROGRAMFILES64
  !endif
  !define MULTIUSER_INSTALLMODE_DEFAULT_REGISTRY_KEY "${UNINSTKEY}"
  !define MULTIUSER_INSTALLMODE_DEFAULT_REGISTRY_VALUENAME "CurrentUser"
  !define MULTIUSER_INSTALLMODEPAGE_SHOWUSERNAME
  !define MULTIUSER_INSTALLMODE_FUNCTION RestorePreviousInstallLocation
  !define MULTIUSER_EXECUTIONLEVEL Highest
  ; Swoop: 默认保持 per-user——历史版本（≤0.7.x，只有 per-user 安装包）升级时落在原目录，
  ; 重装页才能检出旧安装；per-machine 仍可在安装模式页手动选择。
  !define MULTIUSER_INSTALLMODE_DEFAULT_CURRENTUSER
  !include MultiUser.nsh
!endif

; installer icon
!if "${INSTALLERICON}" != ""
  !define MUI_ICON "${INSTALLERICON}"
!endif

; installer sidebar image
!if "${SIDEBARIMAGE}" != ""
  !define MUI_WELCOMEFINISHPAGE_BITMAP "${SIDEBARIMAGE}"
!endif

; installer header image
!if "${HEADERIMAGE}" != ""
  !define MUI_HEADERIMAGE
  !define MUI_HEADERIMAGE_BITMAP  "${HEADERIMAGE}"
  !define MUI_HEADERIMAGE_RIGHT
!endif

; Swoop: the configured images are the 100% variants; GUIInit swaps in the variant that
; matches the controls' real pixel size (see SwoopGUIInit below).
!define MUI_CUSTOMFUNCTION_GUIINIT SwoopGUIInit
!define MUI_CUSTOMFUNCTION_UNGUIINIT un.SwoopGUIInit
!define MUI_ABORTWARNING

; Define registry key to store installer language
!define MUI_LANGDLL_REGISTRY_ROOT "HKCU"
!define MUI_LANGDLL_REGISTRY_KEY "${MANUPRODUCTKEY}"
!define MUI_LANGDLL_REGISTRY_VALUENAME "Installer Language"

; Installer pages, must be ordered as they appear
; 1. Welcome Page
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
!define MUI_WELCOMEPAGE_TITLE "$(swoopWelcomeTitle)"
!define MUI_WELCOMEPAGE_TEXT "$(swoopWelcomeText)"
!insertmacro MUI_PAGE_WELCOME

; 2. License Page (if defined)
!if "${LICENSE}" != ""
  !define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
  !insertmacro MUI_PAGE_LICENSE "${LICENSE}"
!endif

; 3. Install mode (if it is set to `both`)
!if "${INSTALLMODE}" == "both"
  !define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
  !insertmacro MULTIUSER_PAGE_INSTALLMODE
!endif


; 4. Custom page to ask user if he wants to reinstall/uninstall
;    only if a previous installtion was detected
Var ReinstallPageCheck
Page custom PageReinstall PageLeaveReinstall
Function PageReinstall
  ; Uninstall previous WiX installation if exists.
  ;
  ; A WiX installer stores the isntallation info in registry
  ; using a UUID and so we have to loop through all keys under
  ; `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall`
  ; and check if `DisplayName` and `Publisher` keys match ${PRODUCTNAME} and ${MANUFACTURER}
  ;
  ; This has a potentional issue that there maybe another installation that matches
  ; our ${PRODUCTNAME} and ${MANUFACTURER} but wasn't installed by our WiX installer,
  ; however, this should be fine since the user will have to confirm the uninstallation
  ; and they can chose to abort it if doesn't make sense.
  StrCpy $0 0
  wix_loop:
    EnumRegKey $1 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall" $0
    StrCmp $1 "" wix_done ; Exit loop if there is no more keys to loop on
    IntOp $0 $0 + 1
    ReadRegStr $R0 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\$1" "DisplayName"
    ReadRegStr $R1 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\$1" "Publisher"
    StrCmp "$R0$R1" "${PRODUCTNAME}${MANUFACTURER}" 0 wix_loop
    ReadRegStr $R0 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\$1" "UninstallString"
    ${StrCase} $R1 $R0 "L"
    ${StrLoc} $R0 $R1 "msiexec" ">"
    StrCmp $R0 0 0 wix_done
    StrCpy $R7 "wix"
    StrCpy $R6 "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\$1"
    Goto compare_version
  wix_done:

  ; Check if there is an existing installation, if not, abort the reinstall page
  ReadRegStr $R0 SHCTX "${UNINSTKEY}" ""
  ReadRegStr $R1 SHCTX "${UNINSTKEY}" "UninstallString"
  ${IfThen} "$R0$R1" == "" ${|} Abort ${|}

  ; Compare this installar version with the existing installation
  ; and modify the messages presented to the user accordingly
  compare_version:
  StrCpy $R4 "$(older)"
  ${If} $R7 == "wix"
    ReadRegStr $R0 HKLM "$R6" "DisplayVersion"
  ${Else}
    ReadRegStr $R0 SHCTX "${UNINSTKEY}" "DisplayVersion"
  ${EndIf}
  ${IfThen} $R0 == "" ${|} StrCpy $R4 "$(unknown)" ${|}

  nsis_tauri_utils::SemverCompare "${VERSION}" $R0
  Pop $R0
  ; Reinstalling the same version
  ${If} $R0 == 0
    StrCpy $R1 "$(alreadyInstalledLong)"
    StrCpy $R2 "$(addOrReinstall)"
    StrCpy $R3 "$(uninstallApp)"
    !insertmacro MUI_HEADER_TEXT "$(alreadyInstalled)" "$(chooseMaintenanceOption)"
    StrCpy $R5 "2"
  ; Upgrading
  ${ElseIf} $R0 == 1
    StrCpy $R1 "$(olderOrUnknownVersionInstalled)"
    StrCpy $R2 "$(uninstallBeforeInstalling)"
    StrCpy $R3 "$(dontUninstall)"
    !insertmacro MUI_HEADER_TEXT "$(alreadyInstalled)" "$(choowHowToInstall)"
    StrCpy $R5 "1"
  ; Downgrading
  ${ElseIf} $R0 == -1
    StrCpy $R1 "$(newerVersionInstalled)"
    StrCpy $R2 "$(uninstallBeforeInstalling)"
    !if "${ALLOWDOWNGRADES}" == "true"
      StrCpy $R3 "$(dontUninstall)"
    !else
      StrCpy $R3 "$(dontUninstallDowngrade)"
    !endif
    !insertmacro MUI_HEADER_TEXT "$(alreadyInstalled)" "$(choowHowToInstall)"
    StrCpy $R5 "1"
  ${Else}
    Abort
  ${EndIf}

  Call SkipIfPassive

  nsDialogs::Create 1018
  Pop $R4
  ${IfThen} $(^RTL) == 1 ${|} nsDialogs::SetRTL $(^RTL) ${|}

  ${NSD_CreateLabel} 0 0 100% 24u $R1
  Pop $R1

  ${NSD_CreateRadioButton} 30u 50u -30u 8u $R2
  Pop $R2
  ${NSD_OnClick} $R2 PageReinstallUpdateSelection

  ${NSD_CreateRadioButton} 30u 70u -30u 8u $R3
  Pop $R3
  ; disable this radio button if downgrading and downgrades are disabled
  !if "${ALLOWDOWNGRADES}" == "false"
    ${IfThen} $R0 == -1 ${|} EnableWindow $R3 0 ${|}
  !endif
  ${NSD_OnClick} $R3 PageReinstallUpdateSelection

  ; Check the first radio button if this the first time
  ; we enter this page or if the second button wasn't
  ; selected the last time we were on this page
  ${If} $ReinstallPageCheck != 2
    SendMessage $R2 ${BM_SETCHECK} ${BST_CHECKED} 0
  ${Else}
    SendMessage $R3 ${BM_SETCHECK} ${BST_CHECKED} 0
  ${EndIf}

  ${NSD_SetFocus} $R2
  nsDialogs::Show
FunctionEnd
Function PageReinstallUpdateSelection
  ${NSD_GetState} $R2 $R1
  ${If} $R1 == ${BST_CHECKED}
    StrCpy $ReinstallPageCheck 1
  ${Else}
    StrCpy $ReinstallPageCheck 2
  ${EndIf}
FunctionEnd
Function PageLeaveReinstall
  ${NSD_GetState} $R2 $R1

  ; $R5 holds whether we are reinstalling the same version or not
  ; $R5 == "1" -> different versions
  ; $R5 == "2" -> same version
  ;
  ; $R1 holds the radio buttons state. its meaning is dependant on the context
  StrCmp $R5 "1" 0 +2 ; Existing install is not the same version?
    StrCmp $R1 "1" reinst_uninstall reinst_done ; $R1 == "1", then user chose to uninstall existing version, otherwise skip uninstalling
  StrCmp $R1 "1" reinst_done ; Same version? skip uninstalling

  reinst_uninstall:
    HideWindow
    ClearErrors

    ${If} $R7 == "wix"
      ReadRegStr $R1 HKLM "$R6" "UninstallString"
      ExecWait '$R1' $0
    ${Else}
      ReadRegStr $4 SHCTX "${MANUPRODUCTKEY}" ""
      ReadRegStr $R1 SHCTX "${UNINSTKEY}" "UninstallString"
      ExecWait '$R1 /P _?=$4' $0
    ${EndIf}

    BringToFront

    ${IfThen} ${Errors} ${|} StrCpy $0 2 ${|} ; ExecWait failed, set fake exit code

    ${If} $0 <> 0
    ${OrIf} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
      ${If} $0 = 1 ; User aborted uninstaller?
        StrCmp $R5 "2" 0 +2 ; Is the existing install the same version?
          Quit ; ...yes, already installed, we are done
        Abort
      ${EndIf}
      MessageBox MB_ICONEXCLAMATION "$(unableToUninstall)"
      Abort
    ${Else}
      StrCpy $0 $R1 1
      ${IfThen} $0 == '"' ${|} StrCpy $R1 $R1 -1 1 ${|} ; Strip quotes from UninstallString
      Delete $R1
      RMDir $INSTDIR
    ${EndIf}
  reinst_done:
FunctionEnd

; 5. Choose install directoy page
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
!insertmacro MUI_PAGE_DIRECTORY

; 6. Swoop: no start menu folder page; the shortcut goes straight into $SMPROGRAMS,
;    which is where Windows 10/11 list apps.

; 7. Installation page
!insertmacro MUI_PAGE_INSTFILES

; 8. Finish page
;
; Swoop: jump straight to the finish page; "Show details" stays available while installing.
!define MUI_FINISHPAGE_TITLE "$(swoopFinishTitle)"
!define MUI_FINISHPAGE_TEXT "$(swoopFinishText)"
; Use show readme button in the finish page as a button create a desktop shortcut
!define MUI_FINISHPAGE_SHOWREADME
!define MUI_FINISHPAGE_SHOWREADME_TEXT "$(createDesktop)"
!define MUI_FINISHPAGE_SHOWREADME_FUNCTION CreateDesktopShortcut
; Show run app after installation.
; Swoop: the installer may hold an administrator token; start the app through the shell so it
; runs with the signed-in user's normal token instead of inheriting the elevation.
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_FUNCTION RunMainBinary
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
!insertmacro MUI_PAGE_FINISH

; Uninstaller Pages
; 1. Confirm uninstall page
{{#if appdata_paths}}
Var DeleteAppDataCheckbox
Var DeleteAppDataCheckboxState
!define /ifndef WS_EX_LAYOUTRTL         0x00400000
!define MUI_PAGE_CUSTOMFUNCTION_SHOW un.ConfirmShow
Function un.ConfirmShow
    FindWindow $1 "#32770" "" $HWNDPARENT ; Find inner dialog
    ; Swoop: place the checkbox 8 dialog units below the "uninstall from" field and size it
    ; in dialog units, so it follows the dialog font and DPI instead of fixed pixels.
    GetDlgItem $2 $1 1000
    System::Call '*(i, i, i, i) p .r3'
    System::Call 'USER32::GetWindowRect(p r2, p r3)'
    System::Call 'USER32::MapWindowPoints(p 0, p r1, p r3, i 2)'
    System::Call '*$3(i, i, i, i .r4)'
    System::Call '*$3(i 0, i 8, i 0, i 20)'
    System::Call 'USER32::MapDialogRect(p r1, p r3)'
    System::Call '*$3(i, i .r5, i, i .r6)'
    System::Call 'USER32::GetClientRect(p r1, p r3)'
    System::Call '*$3(i, i, i .r7, i)'
    System::Free $3
    IntOp $6 $6 - $5
    IntOp $5 $4 + $5
    ${If} $(^RTL) == 1
      System::Call 'USER32::CreateWindowEx(i${__NSD_CheckBox_EXSTYLE}|${WS_EX_LAYOUTRTL},t"${__NSD_CheckBox_CLASS}",t "$(deleteAppData)",i${__NSD_CheckBox_STYLE},i 0,i r5,i r7,i r6,p r1,p 0,p 0,p 0)p.s'
    ${Else}
      System::Call 'USER32::CreateWindowEx(i${__NSD_CheckBox_EXSTYLE},t"${__NSD_CheckBox_CLASS}",t "$(deleteAppData)",i${__NSD_CheckBox_STYLE},i 0,i r5,i r7,i r6,p r1,p 0,p 0,p 0)p.s'
    ${EndIf}
    Pop $DeleteAppDataCheckbox
    SendMessage $HWNDPARENT ${WM_GETFONT} 0 0 $1
    SendMessage $DeleteAppDataCheckbox ${WM_SETFONT} $1 1
FunctionEnd
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE un.ConfirmLeave
Function un.ConfirmLeave
    SendMessage $DeleteAppDataCheckbox ${BM_GETCHECK} 0 0 $DeleteAppDataCheckboxState
FunctionEnd
{{/if}}
!insertmacro MUI_UNPAGE_CONFIRM

; 2. Uninstalling Page
!insertmacro MUI_UNPAGE_INSTFILES

;Languages
{{#each languages}}
!insertmacro MUI_LANGUAGE "{{this}}"
{{/each}}
!insertmacro MUI_RESERVEFILE_LANGDLL
{{#each language_files}}
  !include "{{this}}"
{{/each}}

; Swoop: the stock language files pick bitmap-era fonts (SimSun 9 for Chinese, MS Shell Dlg 8
; otherwise), which look jagged on modern Windows. Use the system UI fonts instead.
!ifdef LANG_SIMPCHINESE
  SetFont /LANG=${LANG_SIMPCHINESE} "Microsoft YaHei UI" 9
  LangString swoopWelcomeTitle ${LANG_SIMPCHINESE} "欢迎安装 ${PRODUCTNAME}"
  LangString swoopWelcomeText ${LANG_SIMPCHINESE} "${PRODUCTNAME} ${VERSION} 是一款多连接分段下载器，支持断点续传、浏览器接管、FTP 与流媒体下载。$\r$\n$\r$\n默认只为当前用户安装。若你是管理员，启动时会收到一次 UAC 授权请求，用于把浏览器扩展登记到系统中。$\r$\n$\r$\n点击“下一步”继续。"
  LangString swoopFinishTitle ${LANG_SIMPCHINESE} "${PRODUCTNAME} 已安装完成"
  LangString swoopFinishText ${LANG_SIMPCHINESE} "${PRODUCTNAME} 已安装到这台电脑。$\r$\n$\r$\n点击“完成”退出安装程序。"
  LangString swoopNotRegistered ${LANG_SIMPCHINESE} "$INSTDIR 不是已登记的 ${PRODUCTNAME} 安装目录，卸载程序不会处理它。$\r$\n$\r$\n便携版直接删除这个文件夹即可；已安装的 ${PRODUCTNAME} 请在 Windows 设置的“应用”中卸载。"
!endif
!ifdef LANG_ENGLISH
  SetFont /LANG=${LANG_ENGLISH} "Segoe UI" 9
  LangString swoopWelcomeTitle ${LANG_ENGLISH} "Welcome to ${PRODUCTNAME}"
  LangString swoopWelcomeText ${LANG_ENGLISH} "${PRODUCTNAME} ${VERSION} is a multi-connection download manager with resumable downloads, browser integration, FTP and streaming media support.$\r$\n$\r$\nInstalls for the current user by default. Administrators will see one UAC prompt at startup so the browser extension can be registered.$\r$\n$\r$\nClick Next to continue."
  LangString swoopFinishTitle ${LANG_ENGLISH} "${PRODUCTNAME} is ready"
  LangString swoopFinishText ${LANG_ENGLISH} "${PRODUCTNAME} has been installed on this computer.$\r$\n$\r$\nClick Finish to close Setup."
  LangString swoopNotRegistered ${LANG_ENGLISH} "$INSTDIR is not a registered ${PRODUCTNAME} installation, so the uninstaller will leave it alone.$\r$\n$\r$\nTo remove a portable copy, delete this folder. To remove an installed ${PRODUCTNAME}, use Apps in Windows Settings."
!endif

!macro SetContext
  !if "${INSTALLMODE}" == "currentUser"
    SetShellVarContext current
  !else if "${INSTALLMODE}" == "perMachine"
    SetShellVarContext all
  !endif

  ${If} ${RunningX64}
    !if "${ARCH}" == "x64"
      SetRegView 64
    !else if "${ARCH}" == "arm64"
      SetRegView 64
    !else
      SetRegView 32
    !endif
  ${EndIf}
!macroend

Var PassiveMode
; Swoop: the directory given with /D. MULTIUSER_INIT below replaces $INSTDIR with the install
; mode's default (or the remembered previous location), which silently ignored /D.
Var CommandLineInstDir
Function .onInit
  StrCpy $CommandLineInstDir $INSTDIR
  ${GetOptions} $CMDLINE "/P" $PassiveMode
  IfErrors +2 0
    StrCpy $PassiveMode 1

  !if "${DISPLAYLANGUAGESELECTOR}" == "true"
    !insertmacro MUI_LANGDLL_DISPLAY
  !endif

  !insertmacro SetContext

  ${If} $INSTDIR == ""
    ; Set default install location
    !if "${INSTALLMODE}" == "perMachine"
      ${If} ${RunningX64}
        !if "${ARCH}" == "x64"
          StrCpy $INSTDIR "$PROGRAMFILES64\${PRODUCTNAME}"
        !else if "${ARCH}" == "arm64"
          StrCpy $INSTDIR "$PROGRAMFILES64\${PRODUCTNAME}"
        !else
          StrCpy $INSTDIR "$PROGRAMFILES\${PRODUCTNAME}"
        !endif
      ${Else}
        StrCpy $INSTDIR "$PROGRAMFILES\${PRODUCTNAME}"
      ${EndIf}
    !else if "${INSTALLMODE}" == "currentUser"
      StrCpy $INSTDIR "$LOCALAPPDATA\${PRODUCTNAME}"
    !endif

    Call RestorePreviousInstallLocation
  ${EndIf}


  !if "${INSTALLMODE}" == "both"
    !insertmacro MULTIUSER_INIT
  !endif

  ${If} $CommandLineInstDir != ""
    StrCpy $INSTDIR $CommandLineInstDir
  ${EndIf}
FunctionEnd


Section EarlyChecks
  ; Abort silent installer if downgrades is disabled
  !if "${ALLOWDOWNGRADES}" == "false"
  IfSilent 0 silent_downgrades_done
    ; If downgrading
    ${If} $R0 == -1
      System::Call 'kernel32::AttachConsole(i -1)i.r0'
      ${If} $0 != 0
        System::Call 'kernel32::GetStdHandle(i -11)i.r0'
        System::call 'kernel32::SetConsoleTextAttribute(i r0, i 0x0004)' ; set red color
        FileWrite $0 "$(silentDowngrades)"
      ${EndIf}
      Abort
    ${EndIf}
  silent_downgrades_done:
  !endif

SectionEnd

{{#if preinstall_section}}
{{unescape_newlines preinstall_section}}
{{/if}}

!macro CheckIfAppIsRunning
  nsis_tauri_utils::FindProcess "${MAINBINARYNAME}.exe"
  Pop $R0
  ${If} $R0 = 0
      IfSilent kill 0
      ${IfThen} $PassiveMode != 1 ${|} MessageBox MB_OKCANCEL "$(appRunningOkKill)" IDOK kill IDCANCEL cancel ${|}
      kill:
        ; Swoop: ask the running instance to quit normally (tasks saved, database closed) and
        ; give it ten seconds; only then end the process. The installed CLI is the running
        ; app's own version. Any exit code but 0 means the request never reached it (a version
        ; without quit, an instance using another account's or data directory), so waiting
        ; would only stall: end the process right away.
        IfFileExists "$INSTDIR\swoop-cli.exe" 0 force_kill
          nsExec::Exec '"$INSTDIR\swoop-cli.exe" quit'
          Pop $R0
          StrCmp $R0 "0" 0 force_kill
          StrCpy $R1 0
          wait_quit:
            Sleep 500
            nsis_tauri_utils::FindProcess "${MAINBINARYNAME}.exe"
            Pop $R0
            IntCmp $R0 0 0 app_check_done app_check_done
            IntOp $R1 $R1 + 1
            IntCmp $R1 20 force_kill wait_quit force_kill
      force_kill:
        nsis_tauri_utils::KillProcess "${MAINBINARYNAME}.exe"
        Pop $R0
        Sleep 500
        ${If} $R0 = 0
          Goto app_check_done
        ${Else}
          IfSilent silent ui
          silent:
            System::Call 'kernel32::AttachConsole(i -1)i.r0'
            ${If} $0 != 0
              System::Call 'kernel32::GetStdHandle(i -11)i.r0'
              System::call 'kernel32::SetConsoleTextAttribute(i r0, i 0x0004)' ; set red color
              FileWrite $0 "$(appRunning)$\n"
            ${EndIf}
            Abort
          ui:
            Abort "$(failedToKillApp)"
        ${EndIf}
      cancel:
        Abort "$(appRunning)"
  ${EndIf}
  app_check_done:
!macroend

Section Install
  SetOutPath $INSTDIR

  !insertmacro CheckIfAppIsRunning

  ; Copy main executable
  File "${MAINBINARYSRCPATH}"

  ; Create resources directory structure
  {{#each resources_dirs}}
    CreateDirectory "$INSTDIR\\{{this}}"
  {{/each}}

  ; Copy resources
  {{#each resources}}
    File /a "/oname={{this}}" "{{@key}}"
  {{/each}}

  ; Copy external binaries
  {{#each binaries}}
    File /a "/oname={{this}}" "{{@key}}"
  {{/each}}

  ; Create file associations
  {{#each file_associations as |association| ~}}
    {{#each association.extensions as |ext| ~}}
       !insertmacro APP_ASSOCIATE "{{ext}}" "{{or association.name ext}}" "{{association-description association.description ext}}" "$INSTDIR\${MAINBINARYNAME}.exe,0" "Open with ${PRODUCTNAME}" "$INSTDIR\${MAINBINARYNAME}.exe $\"%1$\""
    {{/each}}
  {{/each}}

  ; Register deep links
  {{#each deep_link_protocols as |protocol| ~}}
    WriteRegStr SHCTX "Software\Classes\\{{protocol}}" "URL Protocol" ""
    WriteRegStr SHCTX "Software\Classes\\{{protocol}}" "" "URL:${BUNDLEID} protocol"
    WriteRegStr SHCTX "Software\Classes\\{{protocol}}\DefaultIcon" "" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\",0"
    WriteRegStr SHCTX "Software\Classes\\{{protocol}}\shell\open\command" "" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\" $\"%1$\""
  {{/each}}

  ; Create uninstaller
  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; Save $INSTDIR in registry for future installations
  WriteRegStr SHCTX "${MANUPRODUCTKEY}" "" $INSTDIR

  !if "${INSTALLMODE}" == "both"
    ; Save install mode to be selected by default for the next installation such as updating
    ; or when uninstalling
    WriteRegStr SHCTX "${UNINSTKEY}" $MultiUser.InstallMode 1
  !endif

  ; Registry information for add/remove programs
  WriteRegStr SHCTX "${UNINSTKEY}" "DisplayName" "${PRODUCTNAME}"
  WriteRegStr SHCTX "${UNINSTKEY}" "DisplayIcon" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\""
  WriteRegStr SHCTX "${UNINSTKEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr SHCTX "${UNINSTKEY}" "Publisher" "${MANUFACTURER}"
  WriteRegStr SHCTX "${UNINSTKEY}" "InstallLocation" "$\"$INSTDIR$\""
  WriteRegStr SHCTX "${UNINSTKEY}" "UninstallString" "$\"$INSTDIR\uninstall.exe$\""
  WriteRegDWORD SHCTX "${UNINSTKEY}" "NoModify" "1"
  WriteRegDWORD SHCTX "${UNINSTKEY}" "NoRepair" "1"
  WriteRegDWORD SHCTX "${UNINSTKEY}" "EstimatedSize" "${ESTIMATEDSIZE}"

  ; Create shortcuts for silent and passive installers, which
  ; can be disabled by passing `/NS` flag
  ; Swoop: the GUI installer always adds the start menu shortcut (there is no start menu
  ; page any more); the finish page has a checkbox for the desktop one.
  IfSilent check_ns_flag 0
  ${IfThen} $PassiveMode == 1 ${|} Goto check_ns_flag ${|}
  Call CreateStartMenuShortcut
  Goto shortcuts_done
  check_ns_flag:
    ${GetOptions} $CMDLINE "/NS" $R0
    IfErrors 0 shortcuts_done
      Call CreateDesktopShortcut
      Call CreateStartMenuShortcut
  shortcuts_done:

  ; Swoop: 尽力把浏览器扩展登记到识别到的浏览器（失败不影响安装本身）。
  ; 安装包以 Highest 请求执行级别：管理员启动时已带提权令牌，这里能直接写入
  ; HKCU\Software\Policies 下的 Edge ExtensionInstallForcelist；普通用户（无管理员凭据）
  ; 运行时此步会失败并只进日志，可在 Swoop 设置页点“一键安装”补登记（会请求 UAC）。
  IfFileExists "$INSTDIR\swoop-cli.exe" 0 ext_install_done
  DetailPrint "Registering browser extension..."
  nsExec::ExecToLog '"$INSTDIR\swoop-cli.exe" browsers install --all --silent'
  Pop $0
  StrCmp $0 "0" ext_install_done 0
    DetailPrint "Browser extension registration incomplete (exit $0); finish it later in Swoop Settings."
  ext_install_done:

  ; Auto close this page for passive mode
  ${IfThen} $PassiveMode == 1 ${|} SetAutoClose true ${|}
SectionEnd

Function .onInstSuccess
  ; Check for `/R` flag only in silent and passive installers because
  ; GUI installer has a toggle for the user to (re)start the app
  IfSilent check_r_flag 0
  ${IfThen} $PassiveMode == 1 ${|} Goto check_r_flag ${|}
  Goto run_done
  check_r_flag:
    ${GetOptions} $CMDLINE "/R" $R0
    IfErrors run_done 0
      Call RunMainBinary
  run_done:
FunctionEnd

; Swoop: explorer.exe hands the launch to the running shell, which starts the app with the
; user's unelevated token even when this installer runs elevated.
Function RunMainBinary
  Exec '"$WINDIR\explorer.exe" "$INSTDIR\${MAINBINARYNAME}.exe"'
FunctionEnd

Function un.onInit
  !insertmacro SetContext

  !if "${INSTALLMODE}" == "both"
    !insertmacro MULTIUSER_UNINIT
  !endif

  !insertmacro MUI_UNGETLANGUAGE

  ; Swoop: 便携 zip 也带 uninstall.exe（供应用内更新替换）。只处理登记过的安装目录，避免在便携
  ; 目录里运行时删掉另一份已登记安装的卸载项、启动项和浏览器扩展登记。
  ReadRegStr $R0 SHCTX "${UNINSTKEY}" "InstallLocation"
  StrCpy $R1 $R0 1
  ${If} $R1 == '"'
    StrCpy $R0 $R0 -1 1
  ${EndIf}
  StrCpy $R1 $R0 "" -1
  ${If} $R1 == "\"
    StrCpy $R0 $R0 -1
  ${EndIf}
  ; 统一成长文件名再比较（StrCmp 不区分大小写）；路径不存在时保留原值。
  System::Call 'kernel32::GetLongPathName(t R0, t .R2, i ${NSIS_MAX_STRLEN}) i .R3'
  ${IfThen} $R3 > 0 ${|} StrCpy $R0 $R2 ${|}
  System::Call 'kernel32::GetLongPathName(t "$INSTDIR", t .R2, i ${NSIS_MAX_STRLEN}) i .R3'
  StrCpy $R4 $INSTDIR
  ${IfThen} $R3 > 0 ${|} StrCpy $R4 $R2 ${|}
  ${If} $R0 == ""
  ${OrIf} $R0 != $R4
    IfSilent +2
      MessageBox MB_ICONEXCLAMATION|MB_OK "$(swoopNotRegistered)"
    Abort
  ${EndIf}
FunctionEnd

Section Uninstall
  !insertmacro CheckIfAppIsRunning

  ; Swoop: 先清理浏览器扩展登记（此时扩展文件尚未删除）
  IfFileExists "$INSTDIR\swoop-cli.exe" 0 un_ext_done
  nsExec::ExecToLog '"$INSTDIR\swoop-cli.exe" browsers uninstall'
  Pop $0
  StrCmp $0 "0" un_ext_done 0
    DetailPrint "Browser extension cleanup incomplete (exit $0); leftover policy entries can be removed in Swoop Settings."
  un_ext_done:

  ; Delete the app directory and its content from disk
  ; Copy main executable
  Delete "$INSTDIR\${MAINBINARYNAME}.exe"

  ; Delete resources
  {{#each resources}}
    Delete "$INSTDIR\\{{this}}"
  {{/each}}

  ; Delete external binaries
  {{#each binaries}}
    Delete "$INSTDIR\\{{this}}"
  {{/each}}

  ; Delete app associations
  {{#each file_associations as |association| ~}}
    {{#each association.ext as |ext| ~}}
      !insertmacro APP_UNASSOCIATE "{{ext}}" "{{or association.name ext}}"
    {{/each}}
  {{/each}}

  ; Delete deep links
  {{#each deep_link_protocols as |protocol| ~}}
    ReadRegStr $R7 SHCTX "Software\Classes\\{{protocol}}\shell\open\command" ""
    !if $R7 == "$\"$INSTDIR\${MAINBINARYNAME}.exe$\" $\"%1$\""
      DeleteRegKey SHCTX "Software\Classes\\{{protocol}}"
    !endif
  {{/each}}

  ; Swoop 运行时登记的通知标识（crates/app/src/notifications.rs）
  DeleteRegKey HKCU "Software\Classes\AppUserModelId\com.muffin.swoop"

  ; Swoop: 应用自己写入的登录启动项（crates/app/src/startup.rs）。只删指向本安装的那一条，
  ; 另一份安装登记的启动项保留。StrCmp 不区分大小写。
  ReadRegStr $R0 HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Swoop"
  StrCmp $R0 '"$INSTDIR\${MAINBINARYNAME}.exe" --background' un_run_owned
  StrCmp $R0 '"$INSTDIR\${MAINBINARYNAME}.exe"--background' un_run_owned
  StrCmp $R0 '"$INSTDIR\${MAINBINARYNAME}.exe"' un_run_owned un_run_done
  un_run_owned:
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Swoop"
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "Swoop"
  un_run_done:

  ; Swoop: 应用内更新留在安装目录的旧版备份、未发布的新版和回滚暂存（crates/updater）
  Delete "$INSTDIR\.swoop-backup-*"
  Delete "$INSTDIR\.swoop-new-*"
  Delete "$INSTDIR\.swoop-rollback-*"
  Delete "$INSTDIR\.swoop-probe-*"

  ; Delete uninstaller
  Delete "$INSTDIR\uninstall.exe"

  {{#each resources_dirs}}
  RMDir /REBOOTOK "$INSTDIR\\{{this}}"
  {{/each}}
  RMDir "$INSTDIR"

  ; Remove start menu shortcut
  Delete "$SMPROGRAMS\${PRODUCTNAME}.lnk"
  ; Swoop: earlier installers used the default "$SMPROGRAMS\${PRODUCTNAME}" folder.
  Delete "$SMPROGRAMS\${PRODUCTNAME}\${PRODUCTNAME}.lnk"
  RMDir "$SMPROGRAMS\${PRODUCTNAME}"

  ; Remove desktop shortcuts
  Delete "$DESKTOP\${PRODUCTNAME}.lnk"

  ; Remove registry information for add/remove programs
  !if "${INSTALLMODE}" == "both"
    DeleteRegKey SHCTX "${UNINSTKEY}"
  !else if "${INSTALLMODE}" == "perMachine"
    DeleteRegKey HKLM "${UNINSTKEY}"
  !else
    DeleteRegKey HKCU "${UNINSTKEY}"
  !endif

  DeleteRegValue HKCU "${MANUPRODUCTKEY}" "Installer Language"

  ; Delete app data
  {{#if appdata_paths}}
  ${If} $DeleteAppDataCheckboxState == 1
      SetShellVarContext current
      {{#each appdata_paths}}
      RmDir /r "{{unescape_dollar_sign this}}"
      {{/each}}
  ${EndIf}
  {{/if}}

  ${GetOptions} $CMDLINE "/P" $R0
  IfErrors +2 0
    SetAutoClose true
SectionEnd

Function RestorePreviousInstallLocation
  ReadRegStr $4 SHCTX "${MANUPRODUCTKEY}" ""
  StrCmp $4 "" +2 0
    StrCpy $INSTDIR $4
FunctionEnd

Function SkipIfPassive
  ${IfThen} $PassiveMode == 1  ${|} Abort ${|}
FunctionEnd

Function CreateDesktopShortcut
  CreateShortcut "$DESKTOP\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  ApplicationID::Set "$DESKTOP\${PRODUCTNAME}.lnk" "${IDENTIFIER}"
FunctionEnd

Function CreateStartMenuShortcut
  CreateShortcut "$SMPROGRAMS\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  ApplicationID::Set "$SMPROGRAMS\${PRODUCTNAME}.lnk" "${IDENTIFIER}"
FunctionEnd

; Swoop: brand bitmaps come in 100/125/150/175/200/250% variants next to the configured
; 100% files (scripts/make_installer_art.py). Windows stretches bitmaps with a plain
; nearest-pixel filter, so pick the smallest variant at least as tall as the control,
; measured with the dialog's real font and DPI, and only ever shrink it slightly.
!macro SwoopPickArt SRC KIND NEED DEST H100 H125 H150 H175 H200
  !searchreplace SWOOP_ART_DIR "${SRC}" "${KIND}-100.bmp" ""
  ${If} ${NEED} > ${H200}
    File "/oname=${DEST}" "${SWOOP_ART_DIR}${KIND}-250.bmp"
  ${ElseIf} ${NEED} > ${H175}
    File "/oname=${DEST}" "${SWOOP_ART_DIR}${KIND}-200.bmp"
  ${ElseIf} ${NEED} > ${H150}
    File "/oname=${DEST}" "${SWOOP_ART_DIR}${KIND}-175.bmp"
  ${ElseIf} ${NEED} > ${H125}
    File "/oname=${DEST}" "${SWOOP_ART_DIR}${KIND}-150.bmp"
  ${ElseIf} ${NEED} > ${H100}
    File "/oname=${DEST}" "${SWOOP_ART_DIR}${KIND}-125.bmp"
  ${Else}
    File "/oname=${DEST}" "${SWOOP_ART_DIR}${KIND}-100.bmp"
  ${EndIf}
  !undef SWOOP_ART_DIR
!macroend

!macro SwoopGUIInit UN
Function ${UN}SwoopGUIInit
  Push $0
  Push $1
  !if "${UN}" == ""
  !if "${SIDEBARIMAGE}" != ""
    ; Welcome/finish pages draw the sidebar in a 109x193 dialog-unit control.
    System::Call '*(i 0, i 0, i 109, i 193) p .r1'
    System::Call 'USER32::MapDialogRect(p $HWNDPARENT, p r1)'
    System::Call '*$1(i, i, i, i .r0)'
    System::Free $1
    !insertmacro SwoopPickArt "${SIDEBARIMAGE}" sidebar $0 "$PLUGINSDIR\modern-wizard.bmp" 314 393 471 550 628
  !endif
  !endif
  !if "${HEADERIMAGE}" != ""
    GetDlgItem $0 $HWNDPARENT 1046
    System::Call '*(i, i, i, i) p .r1'
    System::Call 'USER32::GetClientRect(p r0, p r1)'
    System::Call '*$1(i, i, i, i .r0)'
    System::Free $1
    !insertmacro SwoopPickArt "${HEADERIMAGE}" header $0 "$PLUGINSDIR\modern-header.bmp" 57 71 86 100 114
    SetBrandingImage /IMGID=1046 /RESIZETOFIT "$PLUGINSDIR\modern-header.bmp"
  !endif
  Pop $1
  Pop $0
FunctionEnd
!macroend
!insertmacro SwoopGUIInit ""
!insertmacro SwoopGUIInit "un."

