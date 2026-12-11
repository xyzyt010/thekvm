$ErrorActionPreference = 'Stop'
$src = "C:\Users\hemsh_sfya5gq\.gemini\antigravity\scratch\thekvm\target\release\kvm-ui.exe"
$dst = "C:\Program Files\TheKVM\kvm-ui.exe"
$log = "C:\Users\hemsh_sfya5gq\.gemini\antigravity\scratch\thekvm\dist\deploy-ui-v8.txt"
try {
    Get-Process kvm-ui -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Seconds 2
    Copy-Item -Force $src $dst
    $got = (Get-FileHash $dst -Algorithm SHA256).Hash.ToLower()
    $want = (Get-FileHash $src -Algorithm SHA256).Hash.ToLower()
    "installed $got matches=$($got -eq $want)" | Set-Content $log
} catch {
    "FAILED: $($_.Exception.Message)" | Set-Content $log
}
