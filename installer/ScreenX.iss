; ScreenX Windows Setup Installer Script (Inno Setup 6)
; Build via: .\scripts\build-installer.ps1  (or: ISCC.exe installer\ScreenX.iss)

#ifndef MyAppVersion
  #define MyAppVersion "0.0.20"
#endif

#ifndef BinDir
  #define BinDir "..\target\release"
#endif

#define MyAppName "ScreenX"
#define MyAppPublisher "ScreenX Contributors"
#define MyAppURL "https://github.com/zh6xk/screenx"
#define MyAppExeName "screenx.exe"

[Setup]
; Unique stable AppId so future releases upgrade in-place cleanly
AppId={{6D7A3C19-8B2E-4E91-A5F4-2C8E9B7D1A3E}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
VersionInfoVersion={#MyAppVersion}.0
VersionInfoCompany={#MyAppPublisher}
VersionInfoProductName={#MyAppName}
VersionInfoProductVersion={#MyAppVersion}
VersionInfoDescription=ScreenX Setup - iOS, iPadOS & Android USB Screen Mirroring

; Install location: resolves to {localappdata}\Programs\ScreenX for per-user installs,
; or {commonpf}\ScreenX when the user selects all-users install in the privileges dialog.
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
AllowNoIcons=yes

; Open-source MIT license shown in Setup wizard
LicenseFile=..\LICENSE

; 64-bit Windows 10/11 only
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0

; No forced UAC prompt by default, with optional dialog override for all-users install
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog

; High-ratio solid LZMA2 compression & modern Windows 10/11 wizard
Compression=lzma2/ultra64
SolidCompression=yes
LZMAUseSeparateProcess=yes
WizardStyle=modern

; Crisp ScreenX branding & Add/Remove Programs metadata
SetupIconFile=..\assets\screenx.ico
UninstallDisplayIcon={app}\screenx.ico
UninstallDisplayName={#MyAppName}

; Gracefully close any running screenx.exe before upgrading or uninstalling (zero restart required)
CloseApplications=yes
CloseApplicationsFilter=screenx.exe,*.dll
RestartApplications=no
AlwaysRestart=no
RestartIfNeededByRun=no

; Output installer binary into ..\dist\ScreenX-Setup-<version>-x64.exe
OutputDir=..\dist
OutputBaseFilename=ScreenX-Setup-{#MyAppVersion}-x64

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
; Core native Rust binary
Source: "{#BinDir}\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
; Signed libusb-win32 runtime DLL (also embedded in binary as fallback)
Source: "..\assets\libusb0\amd64\libusb0.dll"; DestDir: "{app}"; Flags: ignoreversion
; Official LGPL v3 FFmpeg 7.1 shared decoder runtime (standalone zero-delay 4:4:4 H.264/HEVC on clean PCs)
Source: "..\third_party\ffmpeg-lgpl\avutil-59.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\third_party\ffmpeg-lgpl\swresample-5.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\third_party\ffmpeg-lgpl\avcodec-61.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\third_party\ffmpeg-lgpl\FFMPEG-LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion
; Standalone static FFmpeg 9.1 essentials CLI (GPLv3, separate subprocess for MP4 recording & Instant Replay)
; Placed in {app}\bin\ to keep it isolated from the LGPL v3 in-process mirroring decoder DLLs in {app}\
Source: "..\third_party\ffmpeg-cli\ffmpeg.exe"; DestDir: "{app}\bin"; Flags: ignoreversion
Source: "..\third_party\ffmpeg-cli\FFMPEG-CLI-LICENSE.txt"; DestDir: "{app}\bin"; Flags: ignoreversion
Source: "..\third_party\ffmpeg-cli\FFMPEG-CLI-README.txt"; DestDir: "{app}\bin"; Flags: ignoreversion
; Optional pure-Rust DirectShow Virtual Camera & Virtual Audio filter (OBS / Discord)
Source: "{#BinDir}\screenx_vcam.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
; Unified live chat bridge script (YouTube fallback + TikTok zero-extension headless capture)
Source: "..\scripts\live-chat-bridge.py"; DestDir: "{app}\scripts"; Flags: ignoreversion
; App icon, license, and documentation
Source: "..\assets\screenx.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\THIRD_PARTY_NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\screenx.ico"; Comment: "Native Rust iOS & iPadOS USB Dock Connector Screen Mirroring"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\screenx.ico"; Comment: "Native Rust iOS & iPadOS USB Dock Connector Screen Mirroring"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
Type: files; Name: "{localappdata}\ScreenX\session.log"
Type: files; Name: "{localappdata}\ScreenX\crash.log"
Type: filesandordirs; Name: "{localappdata}\ScreenX\driver_tmp"
Type: dirifempty; Name: "{localappdata}\ScreenX"
Type: dirifempty; Name: "{app}\bin"
Type: dirifempty; Name: "{app}"

[Code]
function RegisterWindowMessageW(lpString: string): Cardinal;
  external 'RegisterWindowMessageW@user32.dll stdcall';

function GetTickCount(): Cardinal;
  external 'GetTickCount@kernel32.dll stdcall';

procedure CleanupEvacuatedTempFiles();
var
  TempDir: string;
  FindRec: TFindRec;
begin
  TempDir := ExpandConstant('{localappdata}\Temp');
  if FindFirst(TempDir + '\screenx_removed_*.tmp', FindRec) then
  begin
    try
      repeat
        DeleteFile(TempDir + '\' + FindRec.Name);
      until not FindNext(FindRec);
    finally
      FindClose(FindRec);
    end;
  end;
end;

procedure StopRunningScreenX();
var
  ForceQuitMsg: Cardinal;
  ResultCode: Integer;
  I: Integer;
begin
  { 1. Broadcast graceful force-quit to all ScreenX instances (including tray-hidden ones) }
  ForceQuitMsg := RegisterWindowMessageW('ScreenX_ForceQuit');
  if ForceQuitMsg <> 0 then
    PostMessage(HWND_BROADCAST, ForceQuitMsg, 0, 0);

  { 2. Also send standard WM_CLOSE for older builds }
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM screenx.exe /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);

  { 3. Wait briefly for clean shutdown so USB/tray/log handles close gracefully }
  for I := 0 to 5 do
  begin
    if FindWindowByClassName('ScreenXNativeD3D11Window') = 0 then
      Break;
    Sleep(150);
  end;

  { 4. Force-terminate any lingering process (e.g. older build minimized to tray) and wait for kernel release }
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM screenx.exe /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(300);
end;

procedure UnregisterVCamKeys();
begin
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\CLSID\{8E94A4D0-6D43-4F2C-9C8A-53585643414D}');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\CLSID\{8E94A4D1-6D43-4F2C-9C8A-535856415544}');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\CLSID\{860BB310-5D01-11D0-BD3B-00A0C911CE86}\Instance\{8E94A4D0-6D43-4F2C-9C8A-53585643414D}');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\CLSID\{33D9A762-90C8-11D0-BD43-00A0C911CE86}\Instance\{8E94A4D1-6D43-4F2C-9C8A-535856415544}');
end;

procedure EvacuateLockedFile(const FilePath, Tag: string);
var
  DestPath: string;
begin
  if FileExists(FilePath) then
  begin
    if not DeleteFile(FilePath) then
    begin
      { NTFS allows renaming a DLL even while mapped into another process (e.g. Discord/OBS/Browser), }
      { letting the app folder and uninstaller finish cleanly with ZERO Windows restart required! }
      DestPath := ExpandConstant('{localappdata}\Temp\screenx_removed_') + Tag + '_' + IntToStr(GetTickCount()) + '.tmp';
      RenameFile(FilePath, DestPath);
    end;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): string;
begin
  NeedsRestart := False;
  StopRunningScreenX();
  CleanupEvacuatedTempFiles();
  EvacuateLockedFile(ExpandConstant('{app}\screenx_vcam.dll'), 'vcam');
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  StopRunningScreenX();
  Result := True;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  ResultCode: Integer;
begin
  if (CurStep = ssDone) and (ExpandConstant('{param:RELAUNCH|0}') = '1') then
  begin
    Exec(ExpandConstant('{app}\{#MyAppExeName}'), '', ExpandConstant('{app}'), SW_SHOWNORMAL, ewNoWait, ResultCode);
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    StopRunningScreenX();
    UnregisterVCamKeys();
    EvacuateLockedFile(ExpandConstant('{app}\screenx_vcam.dll'), 'vcam');
    EvacuateLockedFile(ExpandConstant('{app}\libusb0.dll'), 'libusb');
    EvacuateLockedFile(ExpandConstant('{app}\avcodec-61.dll'), 'avcodec');
    EvacuateLockedFile(ExpandConstant('{app}\avutil-59.dll'), 'avutil');
    EvacuateLockedFile(ExpandConstant('{app}\swresample-5.dll'), 'swr');
    EvacuateLockedFile(ExpandConstant('{app}\bin\ffmpeg.exe'), 'ffmpeg');
    CleanupEvacuatedTempFiles();
  end;
end;
