; Inno Setup 6 installer script for Freefall (Windows x86_64).
;
; Supports both per-user installation (default, no UAC prompt) and per-machine
; installation (/ALLUSERS or interactive prompt), creates Start Menu and
; optional Desktop shortcuts, registers App Paths, and optionally adds the
; install directory to PATH with clean removal on uninstall.

#ifndef AppVersion
  #define AppVersion "0.29.0"
#endif
#ifndef NumericVersion
  #define NumericVersion "0.29.0.0"
#endif
#ifndef BinDir
  #define BinDir "..\..\target\x86_64-pc-windows-msvc\release"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif

#define AppName "Freefall"
#define AppPublisher "Ivan Malison"
#define AppURL "https://github.com/colonelpanic8/freefall"
#define AppUserModelId "io.github.colonelpanic8.freefall"

[Setup]
AppId={{8F6C8B3E-4A92-4D5A-9B3C-7E6F4E8A31D2}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}/issues
AppUpdatesURL={#AppURL}/releases
VersionInfoVersion={#NumericVersion}
VersionInfoProductName={#AppName}
VersionInfoProductVersion={#NumericVersion}
VersionInfoDescription={#AppName} Setup
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
LicenseFile=..\..\LICENSE
SetupIconFile=..\freefall.ico
UninstallDisplayIcon={app}\freefall.exe
UninstallDisplayName={#AppName}
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog commandline
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ChangesEnvironment=yes
CloseApplications=yes
CloseApplicationsFilter=freefall.exe,freefall-rtc.exe
RestartApplications=no
OutputDir={#OutputDir}
OutputBaseFilename=Freefall-{#AppVersion}-x86_64-setup

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "addtopath"; Description: "Add Freefall to &PATH (for PowerShell and terminal commands)"; GroupDescription: "Additional options:"
Name: "autostart"; Description: "Launch Freefall automatically when signing in to &Windows"; GroupDescription: "Additional options:"; Flags: unchecked
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#BinDir}\freefall.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\freefall-rtc.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\src\brand\inter\Inter-LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\src\ink\KaTeX-fonts-LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
; Launch freefall.exe with no arguments so windows_desktop_launch() detaches
; the private console cleanly and starts the floating control bar.
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\freefall.exe"; WorkingDir: "{app}"; Comment: "Launch Freefall floating control bar"; AppUserModelID: "{#AppUserModelId}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\freefall.exe"; WorkingDir: "{app}"; Comment: "Launch Freefall floating control bar"; AppUserModelID: "{#AppUserModelId}"; Tasks: desktopicon

[Registry]
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\freefall.exe"; ValueType: string; ValueName: ""; ValueData: "{app}\freefall.exe"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\freefall.exe"; ValueType: string; ValueName: "Path"; ValueData: "{app}"
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Freefall"; ValueData: """{app}\freefall.exe"""; Flags: uninsdeletevalue; Tasks: autostart

[Run]
Filename: "{app}\freefall.exe"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\freefall.exe"; Flags: nowait skipifnotsilent; Check: ShouldRelaunchAfterSilentUpdate

[Code]
const
  SYNCHRONIZE_ACCESS = $00100000;
  WAIT_PID_TIMEOUT_MS = 15000;

function OpenProcess(dwDesiredAccess: DWORD; bInheritHandle: BOOL; dwProcessId: DWORD): THandle;
  external 'OpenProcess@kernel32.dll stdcall';
function WaitForSingleObject(hHandle: THandle; dwMilliseconds: DWORD): DWORD;
  external 'WaitForSingleObject@kernel32.dll stdcall';
function CloseHandle(hObject: THandle): BOOL;
  external 'CloseHandle@kernel32.dll stdcall';

function ShouldRelaunchAfterSilentUpdate: Boolean;
begin
  Result := CompareText(Trim(ExpandConstant('{param:RESTARTFREEFALL|}')), '1') = 0;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  PidText: string;
  Pid: Integer;
  ProcHandle: THandle;
begin
  Result := '';
  PidText := Trim(ExpandConstant('{param:WAITPID|}'));
  if PidText <> '' then
  begin
    Pid := StrToIntDef(PidText, 0);
    if Pid > 0 then
    begin
      ProcHandle := OpenProcess(SYNCHRONIZE_ACCESS, False, Pid);
      if ProcHandle <> 0 then
      begin
        try
          WaitForSingleObject(ProcHandle, WAIT_PID_TIMEOUT_MS);
        finally
          CloseHandle(ProcHandle);
        end;
      end;
    end;
  end;
end;
procedure GetEnvKey(var RootKey: Integer; var SubKey: string);
begin
  if IsAdminInstallMode then
  begin
    RootKey := HKEY_LOCAL_MACHINE;
    SubKey := 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';
  end
  else
  begin
    RootKey := HKEY_CURRENT_USER;
    SubKey := 'Environment';
  end;
end;

function NormalizePathEntry(const Value: string): string;
begin
  Result := Trim(Value);
  while (Length(Result) > 1) and (Result[Length(Result)] = '\') do
    Delete(Result, Length(Result), 1);
end;

procedure EnvAddPath(const Dir: string);
var
  RootKey: Integer;
  SubKey, Paths, Remaining, Entry, NormDir: string;
  SepPos: Integer;
begin
  GetEnvKey(RootKey, SubKey);
  if not RegQueryStringValue(RootKey, SubKey, 'Path', Paths) then
    Paths := '';

  NormDir := NormalizePathEntry(Dir);
  Remaining := Paths;
  while Remaining <> '' do
  begin
    SepPos := Pos(';', Remaining);
    if SepPos > 0 then
    begin
      Entry := Copy(Remaining, 1, SepPos - 1);
      Delete(Remaining, 1, SepPos);
    end
    else
    begin
      Entry := Remaining;
      Remaining := '';
    end;

    if CompareText(NormalizePathEntry(Entry), NormDir) = 0 then
      Exit;
  end;

  if (Paths <> '') and (Paths[Length(Paths)] <> ';') then
    Paths := Paths + ';';
  Paths := Paths + Dir;

  RegWriteExpandStringValue(RootKey, SubKey, 'Path', Paths);
end;

procedure EnvRemovePath(const Dir: string);
var
  RootKey: Integer;
  SubKey, Paths, Remaining, Entry, Updated, NormDir: string;
  SepPos: Integer;
  Changed: Boolean;
begin
  GetEnvKey(RootKey, SubKey);
  if not RegQueryStringValue(RootKey, SubKey, 'Path', Paths) then
    Exit;

  NormDir := NormalizePathEntry(Dir);
  Remaining := Paths;
  Updated := '';
  Changed := False;

  while Remaining <> '' do
  begin
    SepPos := Pos(';', Remaining);
    if SepPos > 0 then
    begin
      Entry := Copy(Remaining, 1, SepPos - 1);
      Delete(Remaining, 1, SepPos);
    end
    else
    begin
      Entry := Remaining;
      Remaining := '';
    end;

    if CompareText(NormalizePathEntry(Entry), NormDir) = 0 then
    begin
      Changed := True;
    end
    else if Entry <> '' then
    begin
      if Updated <> '' then
        Updated := Updated + ';';
      Updated := Updated + Entry;
    end;
  end;

  if Changed then
    RegWriteExpandStringValue(RootKey, SubKey, 'Path', Updated);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addtopath') then
    EnvAddPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
    EnvRemovePath(ExpandConstant('{app}'));
end;
