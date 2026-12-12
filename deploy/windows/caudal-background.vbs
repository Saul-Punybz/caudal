' Starts Caudal with no window, logging to %ProgramData%\Caudal\logs\caudal.log.
' Run by the "Caudal" scheduled task at logon and by the Caudal shortcut.
' Does nothing if Caudal is already running.
Option Explicit
Dim sh, fso, app, data, wmi, running, cmd
Set sh = CreateObject("WScript.Shell")
Set fso = CreateObject("Scripting.FileSystemObject")
app = fso.GetParentFolderName(WScript.ScriptFullName)
data = sh.ExpandEnvironmentStrings("%ProgramData%") & "\Caudal"
Set wmi = GetObject("winmgmts:\\.\root\cimv2")
Set running = wmi.ExecQuery("SELECT ProcessId FROM Win32_Process WHERE ExecutablePath = '" & _
  Replace(app & "\caudal.exe", "\", "\\") & "'")
If running.Count = 0 Then
  If Not fso.FolderExists(data & "\logs") Then fso.CreateFolder(data & "\logs")
  ' Keep the previous run's log next to the new one.
  If fso.FileExists(data & "\logs\caudal.log") Then
    fso.CopyFile data & "\logs\caudal.log", data & "\logs\caudal.previous.log", True
  End If
  cmd = "cmd /c cd /d """ & data & """ && """ & app & "\caudal.exe"" --config """ & data & "\caudal.toml"" > """ & data & "\logs\caudal.log"" 2>&1"
  sh.Run cmd, 0, False
End If
