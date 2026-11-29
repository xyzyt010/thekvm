# Deploy the current Windows release build to C:\Program Files\TheKVM.
# Must run elevated (service stop/start + Program Files writes).
# Stop service -> kill UI/user daemons -> backup -> hash-verified install
# -> start service -> relaunch UI. Logs to dist\deploy-windows-v4.log.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$log = Join-Path $PSScriptRoot 'deploy-windows-v4.log'
function Write-Log($msg) {
    $line = "$(Get-Date -Format HH:mm:ss) $msg"
    Write-Host $line
    Add-Content -Path $log -Value $line
}
Set-Content -Path $log -Value "=== deploy $(Get-Date -Format o)"

$installDir = 'C:\Program Files\TheKVM'
$backupDir = Join-Path $PSScriptRoot 'deploy-backup-v4'
New-Item -ItemType Directory -Force $backupDir | Out-Null

Write-Log 'stopping service TheKVM'
# `sc stop` returns immediately; Stop-Service blocks forever when a
# wedged daemon sits in STOP_PENDING (observed on Windows). Poll for a
# bounded time, then kill the service process so deployment always
# makes progress.
sc.exe stop TheKVM 2>&1 | Out-Null
$deadline = (Get-Date).AddSeconds(15)
while ((Get-Service TheKVM).Status -eq 'StopPending' -and (Get-Date) -lt $deadline) {
    Start-Sleep -Milliseconds 500
}
$svcState = (Get-Service TheKVM).Status
if ($svcState -ne 'Stopped') {
    $pidText = (sc.exe queryex TheKVM | Select-String -Pattern '^\s*PID\s*:\s*(\d+)').Matches
    if ($pidText.Count -gt 0) {
        $svcPid = [int]$pidText[0].Groups[1].Value
        if ($svcPid -gt 0) {
            Write-Log "service stuck in $svcState; force-killing pid $svcPid"
            taskkill /F /PID $svcPid 2>&1 | Out-Null
        }
    }
}
Start-Sleep -Seconds 2
Get-Process kvm-ui, kvm-daemon -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Seconds 2
Write-Log "kvm processes after wait: $((Get-Process kvm-ui,kvm-daemon -ErrorAction SilentlyContinue | Measure-Object).Count)"

# A disabled service cannot be started; earlier passes left it Disabled
# after manual troubleshooting, which makes the UI show "Background
# service is offline" forever. Deployment always restores Automatic.
Write-Log "service start type before: $((Get-Service TheKVM).StartType)"
Set-Service -Name TheKVM -StartupType Automatic
Write-Log "service start type after: $((Get-Service TheKVM).StartType)"

foreach ($name in 'kvm-daemon.exe', 'kvm-ui.exe') {
    $src = Join-Path $root "target\release\$name"
    $dst = Join-Path $installDir $name
    if (Test-Path $dst) {
        Copy-Item -Force $dst (Join-Path $backupDir "$name.bak")
        Write-Log "backed up $name"
    }
    Copy-Item -Force $src $dst
    Write-Log "installed $name"
}

Start-Service -Name TheKVM
Start-Sleep -Seconds 2
Write-Log "service after restart: $((Get-Service TheKVM).Status)"

foreach ($name in 'kvm-daemon.exe', 'kvm-ui.exe') {
    $srcHash = (Get-FileHash (Join-Path $root "target\release\$name")).Hash
    $dstHash = (Get-FileHash (Join-Path $installDir $name)).Hash
    Write-Log "$name hash match: $($srcHash -eq $dstHash)"
    if ($srcHash -ne $dstHash) { throw "hash mismatch for $name" }
}

Write-Log 'relaunching kvm-ui'
$ui = Start-Process (Join-Path $installDir 'kvm-ui.exe') -PassThru
Start-Sleep -Seconds 6
$ui.Refresh()
Write-Log "kvm-ui pid $($ui.Id) alive: $(-not $ui.HasExited) hwnd: $($ui.MainWindowHandle)"
if ($ui.HasExited) { throw "kvm-ui exited after launch (code $($ui.ExitCode))" }
if ($ui.MainWindowHandle -eq 0) { Write-Log 'WARNING: no main window handle yet' }
Write-Log '=== deploy complete'
