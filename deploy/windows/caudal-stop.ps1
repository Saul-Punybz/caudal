# Stops a background Caudal cleanly: sends Ctrl-C to its (hidden) console, the
# same clean shutdown as pressing Ctrl-C in a console window, and only forces
# it after 10 s. With -Restart, starts it again in the background afterwards.
param([switch]$Restart)

Add-Type -Namespace Caudal -Name Console -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool AttachConsole(uint pid);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool FreeConsole();
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool SetConsoleCtrlHandler(System.IntPtr handler, bool add);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool GenerateConsoleCtrlEvent(uint ev, uint group);
'@

# Only this installation's caudal.exe: other copies on the machine are left alone.
$exe = Join-Path $PSScriptRoot 'caudal.exe'
$mine = @(Get-Process caudal -ErrorAction SilentlyContinue | Where-Object { $_.Path -and ($_.Path -ieq $exe) })
foreach ($p in $mine) {
    [Caudal.Console]::FreeConsole() | Out-Null
    if ([Caudal.Console]::AttachConsole([uint32]$p.Id)) {
        # Ignore the Ctrl-C ourselves, send it to the console Caudal shares.
        [Caudal.Console]::SetConsoleCtrlHandler([IntPtr]::Zero, $true) | Out-Null
        [Caudal.Console]::GenerateConsoleCtrlEvent(0, 0) | Out-Null
        [Caudal.Console]::FreeConsole() | Out-Null
    }
    if (-not $p.WaitForExit(10000)) { Stop-Process -Id $p.Id -Force }
}

if ($Restart) {
    $vbs = Join-Path $PSScriptRoot 'caudal-background.vbs'
    Start-Process wscript.exe -ArgumentList "`"$vbs`""
}
