# Elevated: deploy the release build, enable BOTH lock-screen opt-ins on the
# service config, relaunch the UI.
#
# The two flags have to move together. `--allow-prelogin-auto-connect` alone
# produces the exact one-way trap this product exists to avoid: the Windows
# service dials out and drives the peer, but `prelogin_inbound_allowed`
# demands `allow_lock_screen_control` as well, so the peer's inbound dial is
# refused and control can never come back.
$ErrorActionPreference = 'Continue'
& (Join-Path $PSScriptRoot 'deploy-windows-v4.ps1')
& 'C:\Program Files\TheKVM\kvm-daemon.exe' configure --allow-prelogin-auto-connect --allow-lock-screen-control 2>&1 |
    Add-Content (Join-Path $PSScriptRoot 'deploy-windows-v4.log')
