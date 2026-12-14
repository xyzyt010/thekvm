param([string]$ExeName, [string]$Out)
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class WinCapK {
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint flags);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
  public struct RECT { public int Left, Top, Right, Bottom; }
}
"@
$p = Get-Process -Name $ExeName -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $p) { "not running: $ExeName"; exit 1 }
$hwnd = $p.MainWindowHandle
[WinCapK]::SetForegroundWindow($hwnd) | Out-Null
[WinCapK]::ShowWindow($hwnd, 3) | Out-Null
Start-Sleep 1
$r = New-Object WinCapK+RECT
[WinCapK]::GetWindowRect($hwnd, [ref]$r) | Out-Null
$w = $r.Right - $r.Left; $h = $r.Bottom - $r.Top
$bmp = [System.Drawing.Bitmap]::new($w, $h)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$dc = $g.GetHdc()
[WinCapK]::PrintWindow($hwnd, $dc, 2) | Out-Null
$g.ReleaseHdc($dc); $g.Dispose()
$bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()
"captured $ExeName -> $Out ${w}x${h}"
