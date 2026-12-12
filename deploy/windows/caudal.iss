; Caudal installer for Windows (Inno Setup 6).
;
;   iscc /DCaudalExe=path\to\caudal.exe /DAppVersion=0.1.0 deploy\windows\caudal.iss
;
; Installs caudal.exe to Program Files and keeps the configuration and logs in
; %ProgramData%\Caudal, which users can edit without administrator rights.
; By default Caudal runs in the background with no window and starts when the
; installing user signs in (a scheduled task); the desktop shortcut opens the
; dashboard, starting Caudal first if needed. Start menu > Caudal has Stop,
; Restart, the configuration, the logs, and a console-window mode.
; See docs/WINDOWS.md.

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
#ifndef CaudalExe
  #define CaudalExe "..\..\target\release\caudal.exe"
#endif
#define FwRule "Caudal (installer)"

[Setup]
AppId={{6F1C7E52-3C1B-4C55-9B7B-CA0DA1C0A5E1}
AppName=Caudal
AppVersion={#AppVersion}
AppVerName=Caudal {#AppVersion}
AppPublisher=Caudal
AppPublisherURL=https://github.com/Saul-Punybz/caudal
DefaultDirName={autopf}\Caudal
DefaultGroupName=Caudal
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
SetupIconFile=caudal.ico
UninstallDisplayIcon={app}\caudal.ico
OutputDir=..\..\target\installer
OutputBaseFilename=Caudal-Setup-{#AppVersion}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=no

[Tasks]
Name: background; Description: "Run Caudal in the background (no window) and start it when I sign in to Windows"; GroupDescription: "Running:"
Name: desktopicon; Description: "Create a desktop shortcut to the Caudal dashboard"; GroupDescription: "Shortcuts:"
Name: firewall; Description: "Allow Caudal through Windows Firewall (encoders, OMT and viewers on the network)"; GroupDescription: "Network:"

[Dirs]
Name: "{commonappdata}\Caudal"; Permissions: users-modify
Name: "{commonappdata}\Caudal\logs"; Permissions: users-modify

[Files]
Source: "{#CaudalExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "Caudal.cmd"; DestDir: "{app}"; Flags: ignoreversion
Source: "caudal-background.vbs"; DestDir: "{app}"; Flags: ignoreversion
Source: "caudal-open.vbs"; DestDir: "{app}"; Flags: ignoreversion
Source: "caudal-stop.ps1"; DestDir: "{app}"; Flags: ignoreversion
Source: "caudal.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\caudal.example.toml"; DestDir: "{app}"; Flags: ignoreversion
Source: "caudal.toml"; Flags: dontcopy

[Icons]
Name: "{autodesktop}\Caudal"; Filename: "{sys}\wscript.exe"; Parameters: """{app}\caudal-open.vbs"""; IconFilename: "{app}\caudal.ico"; Comment: "Open the Caudal dashboard (starts Caudal if needed)"; Tasks: desktopicon
Name: "{group}\Caudal"; Filename: "{sys}\wscript.exe"; Parameters: """{app}\caudal-open.vbs"""; IconFilename: "{app}\caudal.ico"; Comment: "Open the Caudal dashboard (starts Caudal if needed)"
Name: "{group}\Stop Caudal"; Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File ""{app}\caudal-stop.ps1"""; IconFilename: "{app}\caudal.ico"
Name: "{group}\Restart Caudal"; Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File ""{app}\caudal-stop.ps1"" -Restart"; IconFilename: "{app}\caudal.ico"
Name: "{group}\Caudal in a console window"; Filename: "{app}\Caudal.cmd"; WorkingDir: "{commonappdata}\Caudal"; IconFilename: "{app}\caudal.ico"; Comment: "Run Caudal in a window showing its log (stop the background one first)"
Name: "{group}\Edit configuration"; Filename: "{sys}\notepad.exe"; Parameters: """{commonappdata}\Caudal\caudal.toml"""
Name: "{group}\Logs"; Filename: "{commonappdata}\Caudal\logs"
Name: "{group}\Uninstall Caudal"; Filename: "{uninstallexe}"

[Run]
; Remove what an earlier build of this installer added under the plain name, for this program only.
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Caudal"" program=""{app}\caudal.exe"""; Flags: runhidden
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""{#FwRule}"""; Flags: runhidden; Tasks: firewall
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""{#FwRule}"" dir=in action=allow program=""{app}\caudal.exe"" enable=yes"; Flags: runhidden; StatusMsg: "Allowing Caudal through Windows Firewall..."; Tasks: firewall
Filename: "{sys}\schtasks.exe"; Parameters: "/Create /F /TN ""Caudal"" /SC ONLOGON /IT /RU ""{username}"" /TR ""\""{sys}\wscript.exe\"" \""{app}\caudal-background.vbs\"""""; Flags: runhidden; StatusMsg: "Starting Caudal when you sign in..."; Tasks: background
Filename: "{sys}\schtasks.exe"; Parameters: "/Delete /F /TN ""Caudal"""; Flags: runhidden; Tasks: not background
Filename: "{sys}\wscript.exe"; Parameters: """{app}\caudal-open.vbs"""; Description: "Start Caudal now and open the dashboard"; Flags: postinstall nowait skipifsilent runasoriginaluser

[UninstallRun]
Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File ""{app}\caudal-stop.ps1"""; Flags: runhidden waituntilterminated; RunOnceId: "CaudalStop"
Filename: "{sys}\schtasks.exe"; Parameters: "/Delete /F /TN ""Caudal"""; Flags: runhidden; RunOnceId: "CaudalTask"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""{#FwRule}"""; Flags: runhidden; RunOnceId: "CaudalFirewall"
[Code]
{ winget unpacks Gyan's build as ...\Gyan.FFmpeg_...\ffmpeg-X-full_build\bin\ffmpeg.exe }
function FindWingetFfmpeg(): String;
var
  R, S: TFindRec;
  Base: String;
begin
  Result := '';
  Base := ExpandConstant('{localappdata}') + '\Microsoft\WinGet\Packages\';
  if FindFirst(Base + 'Gyan.FFmpeg*', R) then
  try
    repeat
      if FindFirst(Base + R.Name + '\ffmpeg-*', S) then
      try
        repeat
          if FileExists(Base + R.Name + '\' + S.Name + '\bin\ffmpeg.exe') then
            Result := Base + R.Name + '\' + S.Name + '\bin\ffmpeg.exe';
        until (Result <> '') or not FindNext(S);
      finally
        FindClose(S);
      end;
    until (Result <> '') or not FindNext(R);
  finally
    FindClose(R);
  end;
end;

{ ffmpeg on PATH, from winget (Gyan builds) or in C:\ffmpeg; '' if none. }
function FindFfmpeg(): String;
begin
  Result := FileSearch('ffmpeg.exe', GetEnv('PATH'));
  if Result = '' then Result := FindWingetFfmpeg();
  if (Result = '') and FileExists('C:\ffmpeg\bin\ffmpeg.exe') then
    Result := 'C:\ffmpeg\bin\ffmpeg.exe';
end;

{ Writes %ProgramData%\Caudal\caudal.toml from the template, unless one exists. }
procedure WriteConfig();
var
  Dest, Ffmpeg, Line, Text: String;
  Raw: AnsiString;
begin
  Dest := ExpandConstant('{commonappdata}\Caudal\caudal.toml');
  if FileExists(Dest) then Exit;
  ExtractTemporaryFile('caudal.toml');
  LoadStringFromFile(ExpandConstant('{tmp}\caudal.toml'), Raw);
  Text := String(Raw);
  Ffmpeg := FindFfmpeg();
  if Ffmpeg <> '' then
    Line := '[transcode]' + #10 + 'ffmpeg = ''' + Ffmpeg + ''''
  else
    Line := '# [transcode]' + #10 + '# ffmpeg = ''C:\ffmpeg\bin\ffmpeg.exe''';
  StringChangeEx(Text, '@FFMPEG@', Line, True);
  SaveStringToFile(Dest, AnsiString(Text), False);
end;

{ Upgrading: stop the running Caudal cleanly so caudal.exe can be replaced. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Stop: String;
  Code: Integer;
begin
  Result := '';
  Stop := ExpandConstant('{app}\caudal-stop.ps1');
  if FileExists(Stop) then
    Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
      '-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File "' + Stop + '"',
      '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then WriteConfig();
end;
