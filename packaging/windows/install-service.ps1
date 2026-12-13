param(
    [string]$InstallDirectory = "$env:ProgramFiles\TheKVM",
    [string]$DataDirectory = "$env:ProgramData\TheKVM",
    [string]$PeerAddress = "",
    [string]$DeviceName = "",
    [ValidateSet("bidirectional", "server-client", "receiver-only")]
    [string]$Mode = "",
    [switch]$EnableLockScreenControl
)

$serviceName = "TheKVM"
$scriptDirectory = Split-Path -Parent $MyInvocation.MyCommand.Path
$binary = Join-Path $InstallDirectory "kvm-daemon.exe"

# Require elevation: service registration, Program Files writes, and the
# firewall rule all need administrator rights.
$principal = New-Object Security.Principal.WindowsPrincipal(
    [Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw "Run this installer from an elevated PowerShell (Run as Administrator)"
}

# Self-contained install: copy the binaries from the installer directory
# (release zip or source checkout) into Program Files first.
$sourceDaemon = Join-Path $scriptDirectory "kvm-daemon.exe"
$sourceUi = Join-Path $scriptDirectory "kvm-ui.exe"
if (-not (Test-Path -LiteralPath $sourceDaemon)) {
    $checkoutDaemon = Join-Path $scriptDirectory "..\..\target\release\kvm-daemon.exe"
    if (Test-Path -LiteralPath $checkoutDaemon) {
        $sourceDaemon = (Resolve-Path -LiteralPath $checkoutDaemon).Path
        $checkoutUi = Join-Path $scriptDirectory "..\..\target\release\kvm-ui.exe"
        if (Test-Path -LiteralPath $checkoutUi) {
            $sourceUi = (Resolve-Path -LiteralPath $checkoutUi).Path
        }
    } else {
        throw "kvm-daemon.exe was not found beside $scriptDirectory"
    }
}
New-Item -ItemType Directory -Path $InstallDirectory -Force | Out-Null
Copy-Item -LiteralPath $sourceDaemon -Destination $binary -Force
if (Test-Path -LiteralPath $sourceUi) {
    Copy-Item -LiteralPath $sourceUi -Destination (Join-Path $InstallDirectory "kvm-ui.exe") -Force
}

New-Item -ItemType Directory -Path $DataDirectory -Force | Out-Null

# Manual-zip installs default to the same both-ways mode as the Inno
# setup fresh-install path. The old receiver-only default made a
# PS-installed machine unable to drive (or be driven from) its peer
# until the user discovered the Settings mode switch — the same
# install-path divergence the Inno wizard already fixed.
$effectiveMode = if (-not [string]::IsNullOrWhiteSpace($Mode)) {
    $Mode
} elseif ([string]::IsNullOrWhiteSpace($PeerAddress)) {
    "bidirectional"
} else {
    "server-client"
}
if ($effectiveMode -eq "receiver-only" -and -not [string]::IsNullOrWhiteSpace($PeerAddress)) {
    throw "-Mode receiver-only cannot be combined with -PeerAddress"
}

# The service runs as LocalSystem and resolves its default state below
# ProgramData. Configure that same directory here; otherwise an elevated
# installer can accidentally write the peer/configuration to the installing
# user's profile and the service will start with a different identity.
$previousDataDirectory = $env:THEKVM_DATA_DIR
$env:THEKVM_DATA_DIR = $DataDirectory

sc.exe stop $serviceName 2>$null | Out-Null
sc.exe delete $serviceName 2>$null | Out-Null

$configureArguments = @("configure", "--mode", $effectiveMode)
if (-not [string]::IsNullOrWhiteSpace($DeviceName)) {
    $configureArguments += @("--device-name", $DeviceName)
}
# Both lock-screen opt-ins move together. Selecting only one of them creates
# the one-way trap this product exists to avoid: `allow_prelogin_auto_connect`
# alone lets the service dial out at the boot greeter, but the daemon's inbound
# admission ALSO requires `allow_lock_screen_control`, so the peer's dial is
# refused and control can never come back to this machine.
if ($EnableLockScreenControl) {
    $configureArguments += "--allow-lock-screen-control"
    $configureArguments += "--allow-prelogin-auto-connect"
} else {
    $configureArguments += "--disable-lock-screen-control"
    $configureArguments += "--disable-prelogin-auto-connect"
}
if (-not [string]::IsNullOrWhiteSpace($PeerAddress)) {
    $configureArguments += @("--auto-connect", $PeerAddress)
} else {
    # A receiver-only reinstall must not inherit a previously configured
    # privileged controller peer.
    $configureArguments += "--clear-auto-connect"
}
& $binary @configureArguments
$configureExitCode = $LASTEXITCODE
if ($configureExitCode -ne 0) {
    if ($null -eq $previousDataDirectory) {
        Remove-Item Env:THEKVM_DATA_DIR -ErrorAction SilentlyContinue
    } else {
        $env:THEKVM_DATA_DIR = $previousDataDirectory
    }
    throw "TheKVM configuration failed with exit code $configureExitCode"
}

if ($null -eq $previousDataDirectory) {
    Remove-Item Env:THEKVM_DATA_DIR -ErrorAction SilentlyContinue
} else {
    $env:THEKVM_DATA_DIR = $previousDataDirectory
}

# The identity key is DPAPI machine-protected because both an elevated CLI and
# LocalSystem may need to use the daemon-owned identity. Keep the directory
# itself readable only by the service and local administrators.
icacls.exe $DataDirectory /inheritance:r /grant:r `
    '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' | Out-Host
if ($LASTEXITCODE -ne 0) {
    throw "Could not secure TheKVM data directory $DataDirectory"
}

# Service diagnostics must stay readable by everyone: the service log
# lives in a dedicated Logs directory with Users read access (the
# locked-down data directory above holds identity keys and stays
# restricted). Created here so reinstalls and upgrades repair it even
# if deleted; the service itself only appends inside it.
$logDirectory = Join-Path $DataDirectory "Logs"
New-Item -ItemType Directory -Path $logDirectory -Force | Out-Null
icacls.exe $logDirectory /inheritance:r /grant:r `
    '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' '*S-1-1-0:(OI)(CI)R' | Out-Host
if ($LASTEXITCODE -ne 0) {
    throw "Could not secure TheKVM log directory $logDirectory"
}

sc.exe create $serviceName binPath= "`"$binary`" serve --service" start= auto obj= LocalSystem | Out-Host
sc.exe description $serviceName "TheKVM privileged receiver service" | Out-Host
sc.exe failure $serviceName reset= 86400 actions= restart/5000/restart/5000/restart/10000 | Out-Host
sc.exe start $serviceName | Out-Host

# Idempotent firewall rule: replace any previous TheKVM rule. Public is
# included (installer parity): a PS-installed machine on a Public-classed
# network blackholed ALL Mint->Windows inbound while Windows->Mint worked.
Get-NetFirewallRule -DisplayName "TheKVM QUIC and discovery" -ErrorAction SilentlyContinue |
    Remove-NetFirewallRule -ErrorAction SilentlyContinue
# 42110 QUIC, 42111 discovery, 42112 UDP motion fast path (Inno parity —
# missing 42112 silently demoted motion to the QUIC fallback).
New-NetFirewallRule -DisplayName "TheKVM QUIC and discovery" -Direction Inbound -Action Allow -Protocol UDP -LocalPort 42110,42111,42112 -Program $binary -Profile Domain,Private,Public | Out-Null
Write-Host "TheKVM installed to $InstallDirectory and the $serviceName service is running."
