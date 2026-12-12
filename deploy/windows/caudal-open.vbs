' The "Caudal" shortcut: starts Caudal in the background if it isn't running,
' waits for its dashboard to answer, then opens it in the default browser.
Option Explicit
Dim sh, fso, app, url, http, i, up
Set sh = CreateObject("WScript.Shell")
Set fso = CreateObject("Scripting.FileSystemObject")
app = fso.GetParentFolderName(WScript.ScriptFullName)
url = "http://127.0.0.1:8080/"

Function Answers()
  On Error Resume Next
  Set http = CreateObject("MSXML2.ServerXMLHTTP.6.0")
  http.setTimeouts 1000, 1000, 1000, 1000
  http.Open "GET", url, False
  http.Send
  Answers = (Err.Number = 0) And (http.Status = 200)
  On Error GoTo 0
End Function

up = Answers()
If Not up Then
  sh.Run "wscript.exe """ & app & "\caudal-background.vbs""", 0, True
  For i = 1 To 30
    WScript.Sleep 500
    up = Answers()
    If up Then Exit For
  Next
End If

If up Then
  sh.Run url
Else
  MsgBox "Caudal did not start. Its log is in " & sh.ExpandEnvironmentStrings("%ProgramData%") & _
    "\Caudal\logs\caudal.log (check the configuration: Start menu > Caudal > Edit configuration).", 48, "Caudal"
  sh.Run "notepad.exe """ & sh.ExpandEnvironmentStrings("%ProgramData%") & "\Caudal\logs\caudal.log"""
End If
