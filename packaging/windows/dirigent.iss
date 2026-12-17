; Windows installer (Inno Setup 6), built by release.yml from the same folder as the zip:
;   iscc /DVersion=X.Y.Z /DSrc=<unpacked zip dir> /O<out dir> packaging\windows\dirigent.iss
; Per user, no admin: %LOCALAPPDATA%\Programs\Dirigent, a Start menu entry, an entry in Installed apps. A running
; Dirigent (any instance started from here) is found through the Restart Manager and closed after asking.
; Sessions, settings and state live elsewhere (%APPDATA%, %LOCALAPPDATA%\dirigent) and survive an uninstall.

#ifndef Version
  #error Pass /DVersion=X.Y.Z
#endif
#ifndef Src
  #error Pass /DSrc=<the unpacked zip folder>
#endif

[Setup]
; Never change: Windows knows the installed app (upgrade, uninstall) by it.
AppId={{6C4A3FBD-3AF9-4EE4-8AEF-A0F704538F5E}
AppName=Dirigent
AppVersion={#Version}
AppVerName=Dirigent {#Version}
AppPublisher=Jakub Holas
AppPublisherURL=https://github.com/jakuubkoo/Dirigent
AppSupportURL=https://github.com/jakuubkoo/Dirigent/issues
AppUpdatesURL=https://github.com/jakuubkoo/Dirigent/releases
PrivilegesRequired=lowest
DefaultDirName={localappdata}\Programs\Dirigent
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
SetupIconFile=..\..\crates\app\assets\icon\dirigent.ico
UninstallDisplayIcon={app}\dirigent.exe
UninstallDisplayName=Dirigent
CloseApplications=yes
RestartApplications=no
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
OutputBaseFilename=dirigent-{#Version}-x86_64-windows-setup

[Tasks]
Name: desktopicon; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#Src}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{userprograms}\Dirigent"; Filename: "{app}\dirigent.exe"
Name: "{userdesktop}\Dirigent"; Filename: "{app}\dirigent.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\dirigent.exe"; Description: "{cm:LaunchProgram,Dirigent}"; Flags: nowait postinstall skipifsilent
; Dirigent's own update (crates/app/src/update.rs) runs this silently with /UPDATE=1: start the new version.
Filename: "{app}\dirigent.exe"; Flags: nowait; Check: IsUpdate

[Code]
function IsUpdate: Boolean;
begin
  Result := ExpandConstant('{param:UPDATE|0}') = '1';
end;
