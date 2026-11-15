; Builds Ryft's Windows installer with Inno Setup 6.3+:
;   ISCC /DRyftVersion=0.2.0 /Odist script\windows\ryft.iss
; Paths are relative to this file. Run `cargo build --release -p ryft` first.

#ifndef RyftVersion
  #error Pass /DRyftVersion=<version> to ISCC
#endif

[Setup]
AppId={{8F3B2C1E-6D4A-4E7B-9A51-2C7D9E0F4B63}
AppName=Ryft
AppVersion={#RyftVersion}
AppVerName=Ryft {#RyftVersion}
AppPublisher=Ryft
AppPublisherURL=https://github.com/sympact06/Ryft
AppSupportURL=https://github.com/sympact06/Ryft/issues
AppUpdatesURL=https://github.com/sympact06/Ryft/releases
DefaultDirName={autopf}\Ryft
DefaultGroupName=Ryft
DisableProgramGroupPage=yes
; Installs per user without a UAC prompt, so silent updates need no elevation.
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputBaseFilename=Ryft-{#RyftVersion}-windows-x86_64-setup
SetupIconFile=..\..\assets\Ryft.ico
UninstallDisplayIcon={app}\ryft.exe
UninstallDisplayName=Ryft
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
CloseApplications=force
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\..\target\release\ryft.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Ryft"; Filename: "{app}\ryft.exe"
Name: "{autodesktop}\Ryft"; Filename: "{app}\ryft.exe"; Tasks: desktopicon

[Run]
; No skipifsilent: this entry relaunches Ryft after a /VERYSILENT update.
Filename: "{app}\ryft.exe"; Description: "{cm:LaunchProgram,Ryft}"; Flags: nowait postinstall
