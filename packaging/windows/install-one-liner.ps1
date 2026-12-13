<#
.SYNOPSIS
    TheKVM one-paste Windows installer (download latest release setup).

.DESCRIPTION
    One paste in PowerShell (run normally; the setup itself elevates
    through UAC):

        irm https://raw.githubusercontent.com/xyzyt010/thekvm/main/packaging/windows/install-one-liner.ps1 | iex

    Detects this machine's architecture (x64 or ARM64), downloads the
    matching setup.exe from the latest GitHub release, verifies it
    against the release SHA256SUMS.txt when published, and runs it
    silently. Pin a version with:

        & ([scriptblock]::Create((irm .../install-one-liner.ps1))) -Version 0.9.99

.PARAMETER Version
    Release version to install ("latest" by default, or e.g. "0.9.99").
#>
param(
    [string]$Version = "latest"
)

$ErrorActionPreference = "Stop"
$repo = "xyzyt010/thekvm"

# Native architecture of this Windows install (not the PowerShell host
# architecture — an x64 PowerShell on ARM64 Windows still needs the
# ARM64 build).
$osArch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
$assetSuffix = switch ($osArch) {
    "Arm64" { "-arm64" }
    "X64"   { "" }
    default { throw "TheKVM does not publish a Windows build for architecture '$osArch' (x64 and ARM64 are supported)." }
}

if ($Version -eq "latest") {
    $apiUrl = "https://api.github.com/repos/$repo/releases/latest"
} else {
    $tag = if ($Version.StartsWith("v")) { $Version } else { "v$Version" }
    $apiUrl = "https://api.github.com/repos/$repo/releases/tags/$tag"
}

Write-Host "Fetching release metadata from $apiUrl ..."
$release = Invoke-RestMethod -Uri $apiUrl -UseBasicParsing
$setupAsset = $release.assets | Where-Object {
    $_.name -match "^thekvm-[\d.]+\-setup$assetSuffix\.exe$"
} | Select-Object -First 1
if (-not $setupAsset) {
    throw "No setup.exe$assetSuffix asset found in release $($release.tag_name)."
}

$setupPath = Join-Path $env:TEMP $setupAsset.name
Write-Host "Downloading $($setupAsset.name) ..."
Invoke-WebRequest -Uri $setupAsset.browser_download_url -OutFile $setupPath -UseBasicParsing

# Verify against the release checksum list when one is published.
$sumsAsset = $release.assets | Where-Object { $_.name -eq "SHA256SUMS.txt" } | Select-Object -First 1
if ($sumsAsset) {
    $sumsPath = Join-Path $env:TEMP "thekvm-SHA256SUMS.txt"
    Invoke-WebRequest -Uri $sumsAsset.browser_download_url -OutFile $sumsPath -UseBasicParsing
    $expected = (Get-Content $sumsPath | Where-Object {
        $_ -match "\*?$([regex]::Escape($setupAsset.name))\s*$"
    } | Select-Object -First 1) -split "\s+" | Select-Object -First 1
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $setupPath).Hash.ToLowerInvariant()
    if ($expected -and $expected.ToLowerInvariant() -ne $actual) {
        throw "Checksum mismatch for $($setupAsset.name) (expected $expected, got $actual); refusing to run it."
    }
    if ($expected) {
        Write-Host "Checksum verified: $($setupAsset.name)"
    } else {
        Write-Warning "$($setupAsset.name) is not listed in SHA256SUMS.txt; continuing without verification."
    }
} else {
    Write-Warning "This release has no SHA256SUMS.txt; skipping checksum verification."
}

Write-Host "Running $($setupAsset.name) (accept the UAC prompt) ..."
$proc = Start-Process -FilePath $setupPath -ArgumentList "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART" -Wait -PassThru
if ($proc.ExitCode -ne 0) {
    throw "TheKVM setup exited with code $($proc.ExitCode). Re-run $setupPath interactively for details."
}
Write-Host "TheKVM installed. Launch it from the Start menu, pair with your other machine, Connect."
