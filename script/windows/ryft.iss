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
AppPublisher=Olivier Flentge
AppCopyright=Copyright (C) 2026 Olivier Flentge
AppPublisherURL=https://github.com/sympact06/Ryft
AppSupportURL=https://github.com/sympact06/Ryft/issues
AppUpdatesURL=https://ryft.accesshlabs.com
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
; The addtopath task changes the user's PATH.
ChangesEnvironment=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "addtopath"; Description: "Add the ryft command to PATH"; GroupDescription: "Command line:"

[Files]
Source: "..\..\target\release\ryft.exe"; DestDir: "{app}"; Flags: ignoreversion
; The console `ryft` command; Ryft's own executable can't print to a terminal.
Source: "..\..\target\release\ryft-cli.exe"; DestDir: "{app}\bin"; DestName: "ryft.exe"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\..\THIRD_PARTY_LICENSES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Ryft"; Filename: "{app}\ryft.exe"
Name: "{autodesktop}\Ryft"; Filename: "{app}\ryft.exe"; Tasks: desktopicon

[Run]
; Relaunches Ryft after the updater's silent install (/RELAUNCH=1); other silent installs don't launch it.
Filename: "{app}\ryft.exe"; Description: "{cm:LaunchProgram,Ryft}"; Flags: nowait postinstall; Check: ShouldLaunch

[Registry]
Root: HKCU; Subkey: "Environment"; ValueType: expandsz; ValueName: "Path"; ValueData: "{olddata};{app}\bin"; Tasks: addtopath; Check: NeedsAddPath(ExpandConstant('{app}\bin'))

[Code]
function ShouldLaunch: Boolean;
begin
  Result := (not WizardSilent) or (ExpandConstant('{param:relaunch|0}') = '1');
end;

{ Whether the user's PATH lacks Folder, so updates don't add it again. }
function NeedsAddPath(Folder: string): Boolean;
var
  Paths: string;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, 'Environment', 'Path', Paths) then
  begin
    Result := True;
    exit;
  end;
  Result := Pos(';' + Uppercase(Folder) + ';', ';' + Uppercase(Paths) + ';') = 0;
end;
