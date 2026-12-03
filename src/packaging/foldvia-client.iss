; Foldvia 折距 Windows 客户端安装程序
; 版本号由构建命令通过 /DAppVersion=<workspace version> 传入，唯一来源是 src/Cargo.toml。

#define AppName "Foldvia 折距"
#define AppExeName "foldvia-client.exe"
#define AppPublisher "Foldvia"
#define AppUrl "https://github.com/Nexvian-eeg/Foldvia"
#define StartupRunKey "Software\Microsoft\Windows\CurrentVersion\Run"

#ifndef AppVersion
  #error AppVersion must be supplied from the Cargo workspace version
#endif
; Local package output stays inside the development workspace.
#ifndef SourceExe
  #define SourceExe "..\target\release\foldvia-client.exe"
#endif
#ifndef OutputDir
  #define OutputDir "..\target\installer"
#endif
; `lowest` is only used by local silent-install tests; releases stay `admin`.
#ifndef InstallPrivileges
  #define InstallPrivileges "admin"
#endif

[Setup]
AppId={{6F1D0C3E-5B2A-4C8D-9E7F-1A2B3C4D5E6F}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppUrl}
AppSupportURL={#AppUrl}
AppUpdatesURL={#AppUrl}/releases
DefaultDirName={autopf}\Foldvia
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired={#InstallPrivileges}
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
SetupIconFile=..\..\assets\branding\foldvia.ico
UninstallDisplayIcon={app}\{#AppExeName}
OutputDir={#OutputDir}
OutputBaseFilename=Foldvia-Setup-{#AppVersion}-x64
; In-app updates close the running client without asking; the client has no
; unsaved state and has already confirmed the update with the user.
CloseApplications=force
RestartApplications=no
MinVersion=10.0
VersionInfoVersion={#AppVersion}.0
VersionInfoProductVersion={#AppVersion}.0
VersionInfoProductName={#AppName}
VersionInfoDescription={#AppName} 安装程序
VersionInfoCompany={#AppPublisher}

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\THIRD_PARTY_NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall runasoriginaluser

[Code]
// Remove only this installation's registration for the uninstalling user.
// Other installations/users are not rewritten by a machine-wide uninstaller.
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Value: String;
  Expected: String;
begin
  if CurUninstallStep <> usUninstall then Exit;
  Expected := '"' + ExpandConstant('{app}\{#AppExeName}') + '" --background';
  if RegQueryStringValue(HKCU, '{#StartupRunKey}', 'Foldvia', Value) and
     (CompareText(Value, Expected) = 0) then
    RegDeleteValue(HKCU, '{#StartupRunKey}', 'Foldvia');
end;

// The client starts Setup with normal user rights; Setup raises UAC itself.
// `/UPDATEFLAG=` asks Setup to acknowledge approval with the per-attempt
// `/UPDATEACK=` token so the client can exit. The flag is only written next to
// the package, never to an arbitrary path.
function InitializeSetup(): Boolean;
var
  Flag: String;
  Ack: String;
  Directory: String;
  Waited: Integer;
begin
  Result := True;
  Flag := ExpandConstant('{param:UPDATEFLAG|}');
  if Flag = '' then
    Exit;
  // An update attempt must fail closed if its acknowledgement is invalid or
  // cannot be persisted. Otherwise Restart Manager could close a live client
  // that never received permission to exit.
  Result := False;
  if (Length(Flag) >= 2) and (Flag[1] = '"') and (Flag[Length(Flag)] = '"') then
    Flag := Copy(Flag, 2, Length(Flag) - 2);
  Ack := ExpandConstant('{param:UPDATEACK|}');
  if Ack = '' then
    Exit;
  Directory := ExtractFileDir(ExpandConstant('{srcexe}'));
  if (CompareText(ExtractFileDir(Flag), Directory) <> 0) or
     (CompareText(ExtractFileName(Flag), 'uac-ready.flag') <> 0) then
    Exit;
  if not SaveStringToFile(Flag, Ack, False) then
    Exit;
  // The client exits after seeing the flag; wait for its mutex before the
  // executable is replaced. The timeout is a safety net only.
  Waited := 0;
  while CheckForMutexes('Global\Foldvia.Client,Local\Foldvia.Client') and (Waited < 300) do
  begin
    Sleep(100);
    Waited := Waited + 1;
  end;
  Result := not CheckForMutexes('Global\Foldvia.Client,Local\Foldvia.Client');
end;
