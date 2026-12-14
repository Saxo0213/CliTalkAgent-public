Option Explicit

' Launches a command detached and hidden (no console window).
'
' Args: <exe> [args...] ["LOG=<path>"]
' A trailing LOG=<path> argument (optional) opts into stdout/stderr capture: the command
' is then run through cmd.exe with stdout/stderr redirected to that file, and the previous run's
' log is rotated to <path>.prev first.
' The log keeps panics and fatal startup errors of a process that runs hidden.

Dim shell, fso, args, count, index
Dim logPath, command, part, logDir

Set shell = CreateObject("WScript.Shell")
Set fso = CreateObject("Scripting.FileSystemObject")
Set args = WScript.Arguments

If args.Count = 0 Then
  WScript.Quit 1
End If

count = args.Count
logPath = ""

If count > 1 Then
  part = args(count - 1)
  If Left(part, 4) = "LOG=" Then
    logPath = Mid(part, 5)
    count = count - 1
  End If
End If

command = """" & args(0) & """"
For index = 1 To count - 1
  command = command & " """ & args(index) & """"
Next

If logPath <> "" Then
  ' Logging is best-effort and never blocks the launch.
  On Error Resume Next
  logDir = fso.GetParentFolderName(logPath)
  If logDir <> "" And Not fso.FolderExists(logDir) Then
    fso.CreateFolder logDir
  End If
  If fso.FileExists(logPath) Then
    If fso.FileExists(logPath & ".prev") Then
      fso.DeleteFile logPath & ".prev", True
    End If
    fso.MoveFile logPath, logPath & ".prev"
  End If
  Err.Clear
  ' If the log file is locked, write to a timestamped sibling file so the launch still goes ahead.
  If Not CanAppend(logPath) Then
    logPath = logPath & "." & Timestamp() & ".log"
  End If
  Err.Clear
  On Error GoTo 0
  command = "cmd.exe /c """ & command & " >> """ & logPath & """ 2>&1"""
End If

shell.Run command, 0, False

Function CanAppend(path)
  Dim stream
  On Error Resume Next
  Set stream = fso.OpenTextFile(path, 8, True)
  If Err.Number = 0 Then
    stream.Close
    CanAppend = True
  Else
    CanAppend = False
  End If
  Err.Clear
End Function

Function Timestamp()
  Dim now_
  now_ = Now
  Timestamp = Year(now_) & Right("0" & Month(now_), 2) & Right("0" & Day(now_), 2) & "-" & _
    Right("0" & Hour(now_), 2) & Right("0" & Minute(now_), 2) & Right("0" & Second(now_), 2)
End Function
