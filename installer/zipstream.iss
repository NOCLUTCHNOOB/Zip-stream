; Inno Setup script for the ZipStream Windows installer.
; Build with:  ISCC.exe /DMyAppVersion=0.1.2 installer\zipstream.iss
; The compiled setup lands in installer\Output\.

#ifndef MyAppVersion
  #define MyAppVersion "0.0.0"
#endif
#ifndef MyAppNumeric
  #define MyAppNumeric "0.0.0.0"
#endif
#define MyAppName "ZipStream"
#define MyAppURL "https://github.com/NOCLUTCHNOOB/Zip-stream"

[Setup]
; Never change AppId: Windows uses it to recognise an earlier install and upgrade it in place.
AppId={{58D26B4B-7A13-45B7-BB5E-A102B74B4E0A}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher=ZipStream
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
VersionInfoVersion={#MyAppNumeric}
; Per-user by default (no administrator prompt); the wizard offers "all users" as a choice.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
DisableDirPage=auto
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
LicenseFile=..\LICENSE
OutputDir=Output
OutputBaseFilename=ZipStream-Setup-{#MyAppVersion}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
UninstallDisplayName={#MyAppName} {#MyAppVersion}
ChangesEnvironment=yes
CloseApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "addtopath"; Description: "Add ZipStream to my PATH (so you can type ""zipstream"" in any terminal)"; GroupDescription: "Options:"
Name: "startmenu"; Description: "Create a Start Menu shortcut that opens a terminal ready to use ZipStream"; GroupDescription: "Options:"

[Files]
Source: "..\target\release\zipstream.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\CHANGELOG.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
; ZipStream is a command-line program for now, so the shortcut opens PowerShell with the
; install folder on PATH and the help text showing.
Name: "{autoprograms}\{#MyAppName}\ZipStream terminal"; Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; \
  Parameters: "-NoExit -ExecutionPolicy Bypass -Command ""$env:Path += ';{app}'; Set-Location $HOME\Downloads; zipstream --help"""; \
  WorkingDir: "{userdocs}"; Comment: "Open a terminal with ZipStream ready to use"; Tasks: startmenu
Name: "{autoprograms}\{#MyAppName}\Read me"; Filename: "{app}\README.md"; Tasks: startmenu
Name: "{autoprograms}\{#MyAppName}\Uninstall {#MyAppName}"; Filename: "{uninstallexe}"; Tasks: startmenu

[Code]
const
  EnvKey = 'Environment';

// The user's PATH always lives under HKCU, even for an all-users install, so the setup
// never edits the machine-wide PATH.
procedure AddToPath;
var
  Paths, Dir: string;
begin
  Dir := ExpandConstant('{app}');
  if not RegQueryStringValue(HKCU, EnvKey, 'Path', Paths) then
    Paths := '';
  if Pos(';' + Uppercase(Dir) + ';', ';' + Uppercase(Paths) + ';') > 0 then
    exit;
  if (Paths <> '') and (Paths[Length(Paths)] <> ';') then
    Paths := Paths + ';';
  RegWriteExpandStringValue(HKCU, EnvKey, 'Path', Paths + Dir);
end;

procedure RemoveFromPath;
var
  Paths, Dir: string;
  P: Integer;
begin
  Dir := ExpandConstant('{app}');
  if not RegQueryStringValue(HKCU, EnvKey, 'Path', Paths) then
    exit;
  Paths := ';' + Paths + ';';
  P := Pos(';' + Uppercase(Dir) + ';', Uppercase(Paths));
  if P = 0 then
    exit;
  Delete(Paths, P, Length(Dir) + 1);
  if (Paths <> '') and (Paths[1] = ';') then
    Delete(Paths, 1, 1);
  if (Paths <> '') and (Paths[Length(Paths)] = ';') then
    Delete(Paths, Length(Paths), 1);
  RegWriteExpandStringValue(HKCU, EnvKey, 'Path', Paths);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addtopath') then
    AddToPath;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
    RemoveFromPath;
end;
