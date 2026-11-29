#ifndef MyAppVersion
  #define MyAppVersion "0.2.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\..\dist\my-remote-win-x64"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif
#ifndef OutputBaseFilename
  #define OutputBaseFilename "my-remote-win-x64-setup"
#endif

[Setup]
AppId={{7B6F5E34-8D72-4F55-9D31-51B7E9D6D2A1}
AppName=my_Remote
AppVersion={#MyAppVersion}
AppVerName=my_Remote {#MyAppVersion}
AppPublisher=my_Remote Contributors
AppPublisherURL=https://github.com/L1ear/my_Remote
AppSupportURL=https://github.com/L1ear/my_Remote/issues
DefaultDirName={autopf}\my_Remote
DefaultGroupName=my_Remote
AllowNoIcons=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}
SetupIconFile=..\..\assets\icon.ico
UninstallDisplayIcon={app}\my-remote-app.exe
UninstallDisplayName=my_Remote
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Additional options:"
Name: "autostart"; Description: "Start my_Remote silently in the system tray on Windows sign-in"; GroupDescription: "Additional options:"
Name: "firewall"; Description: "Allow my_Remote through Windows Firewall (recommended for P2P)"; GroupDescription: "Network options:"

[Files]
Source: "{#SourceDir}\my-remote-app.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\wintun.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\Packet.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\vcruntime140.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#SourceDir}\README_DEPLOY.txt"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#SourceDir}\start_mesh.ps1"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#SourceDir}\start_desktop_host.ps1"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#SourceDir}\connect_desktop.ps1"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
Name: "{group}\my_Remote"; Filename: "{app}\my-remote-app.exe"; IconFilename: "{app}\my-remote-app.exe"
Name: "{group}\Uninstall my_Remote"; Filename: "{uninstallexe}"
Name: "{autodesktop}\my_Remote"; Filename: "{app}\my-remote-app.exe"; IconFilename: "{app}\my-remote-app.exe"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "my_Remote"; ValueData: """{app}\my-remote-app.exe"" --minimized"; Flags: uninsdeletevalue; Tasks: autostart

[Run]
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""my_Remote"""; Flags: runhidden; Tasks: firewall
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""my_Remote"" dir=in action=allow program=""{app}\my-remote-app.exe"" enable=yes profile=any"; Flags: runhidden; Tasks: firewall
Filename: "{app}\my-remote-app.exe"; Description: "Launch my_Remote"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\my-remote-app.exe"; Parameters: "uninstall-service"; Flags: runhidden; RunOnceId: "UninstallMyRemoteService"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""my_Remote"""; Flags: runhidden; RunOnceId: "RemoveMyRemoteFirewall"

[Code]
var
  WasServiceRunning: Boolean;

function IsMyRemoteServiceRunning(): Boolean;
var
  ResultCode: Integer;
begin
  Result := False;
  if Exec(ExpandConstant('{sys}\cmd.exe'), '/C sc query MyRemoteService | findstr /I "RUNNING START_PENDING"', '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    Result := (ResultCode = 0);
end;

procedure StopMyRemoteServiceGracefully();
var
  ResultCode, Attempts: Integer;
begin
  Exec(ExpandConstant('{sys}\sc.exe'), 'stop MyRemoteService', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  // Wait up to 6s for clean stop so SCM SC_ACTION_RESTART does not respawn during file replacement
  for Attempts := 1 to 20 do
  begin
    if not Exec(ExpandConstant('{sys}\cmd.exe'), '/C sc query MyRemoteService | findstr /I "STOPPED"', '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
      Break;
    if ResultCode = 0 then
      Break;
    Sleep(300);
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  ResultCode: Integer;
  BinPathCmd: String;
begin
  if CurStep = ssInstall then
  begin
    WasServiceRunning := IsMyRemoteServiceRunning();
    if WasServiceRunning then
      StopMyRemoteServiceGracefully();
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM my-remote-app.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Sleep(300);
  end
  else if (CurStep = ssPostInstall) and WasServiceRunning then
  begin
    BinPathCmd := 'config MyRemoteService binPath= "\"' + ExpandConstant('{app}\my-remote-app.exe') + '\" service-daemon"';
    Exec(ExpandConstant('{sys}\sc.exe'), BinPathCmd, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Exec(ExpandConstant('{sys}\sc.exe'), 'start MyRemoteService', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  end;
end;
