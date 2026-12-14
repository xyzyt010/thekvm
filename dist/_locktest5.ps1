# PC is locked (verified by screenshot). Kill UI -> lease lapses ->
# service controller should engage at the lock screen. Inject
# centre/right-edge/centre/left-edge mouse moves, dump new log lines,
# screenshot the console, relaunch UI. Leaves PC locked.
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class Win5 {
  [StructLayout(LayoutKind.Sequential)]
  public struct MOUSEINPUT { public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
  [StructLayout(LayoutKind.Sequential)]
  public struct INPUT { public int type; public MOUSEINPUT mi; }
  [DllImport("user32.dll", SetLastError=true)]
  public static extern uint SendInput(uint n, INPUT[] inputs, int cbSize);
}
"@
function Send-Mouse([int]$dx, [int]$dy, [uint32]$flags) {
    $inp = New-Object Win5+INPUT
    $inp.type = 0
    $inp.mi.dx = $dx; $inp.mi.dy = $dy; $inp.mi.dwFlags = $flags
    [Win5]::SendInput(1, @($inp), [System.Runtime.InteropServices.Marshal]::SizeOf($inp)) | Out-Null
}
$log = "C:\ProgramData\TheKVM\Logs\daemon.log"
$before = (Get-Content $log).Count
taskkill /IM kvm-ui.exe /F 2>$null | Out-Null
"ui killed; waiting 50s for presence lease lapse + controller engage"
Start-Sleep 50
Send-Mouse 32768 32768 ([uint32]0x8001)
Start-Sleep 3
Send-Mouse 64500 32768 ([uint32]0x8001)
for ($i = 0; $i -lt 16; $i++) { Send-Mouse 40 0 ([uint32]0x0001); Start-Sleep -Milliseconds 150 }
Start-Sleep 4
Send-Mouse 32768 32768 ([uint32]0x8001)
Start-Sleep 3
for ($i = 0; $i -lt 20; $i++) { Send-Mouse -40 0 ([uint32]0x0001); Start-Sleep -Milliseconds 150 }
Start-Sleep 6
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms
$b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
$bmp = [System.Drawing.Bitmap]::new($b.Width, $b.Height)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($b.X, $b.Y, 0, 0, $b.Size); $g.Dispose()
$bmp.Save("$PWD\dist\_screen-locktest5.png"); $bmp.Dispose()
"--- daemon.log since UI kill (relevant) ---"
Get-Content $log | Select-Object -Skip $before | ForEach-Object { $_ -replace "`e\[[0-9;]*m", "" } | Where-Object { $_ -match 'controller|greeter|seeded|crossing|return|reclaim|exclusive|pre-login|prelogin|episode|helpers|secure|takeover|lock|presence|desktop app' } | ForEach-Object { $_.Substring(0, [Math]::Min(210, $_.Length)) } | Select-Object -First 60
"--- end; relaunch UI ---"
Start-Process "C:\Program Files\TheKVM\kvm-ui.exe"
