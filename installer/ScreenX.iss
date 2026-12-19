; ScreenX Windows Setup Installer Script (Inno Setup 6)
; Build via: .\scripts\build-installer.ps1  (or: ISCC.exe installer\ScreenX.iss)

#ifndef MyAppVersion
  #define MyAppVersion "0.0.8"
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
VersionInfoDescription=ScreenX Setup - iOS & iPadOS USB Screen Mirroring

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

; Gracefully close any running screenx.exe before upgrading or uninstalling
CloseApplications=yes
CloseApplicationsFilter=screenx.exe
RestartApplications=no

; Output installer binary into ..\dist\ScreenX-Setup-0.0.3-x64.exe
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
; Official LGPL-2.1 FFmpeg 7.1 shared decoder runtime (standalone zero-delay 4:4:4 H.264/HEVC on clean PCs)
Source: "..\third_party\ffmpeg-lgpl\avutil-59.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\third_party\ffmpeg-lgpl\swresample-5.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\third_party\ffmpeg-lgpl\avcodec-61.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\third_party\ffmpeg-lgpl\FFMPEG-LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion
; Optional pure-Rust DirectShow Virtual Camera & Virtual Audio filter (OBS / Discord)
Source: "{#BinDir}\screenx_vcam.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
; App icon, license, and documentation
Source: "..\assets\screenx.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\screenx.ico"; Comment: "Native Rust iOS & iPadOS USB Dock Connector Screen Mirroring"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\screenx.ico"; Comment: "Native Rust iOS & iPadOS USB Dock Connector Screen Mirroring"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent
