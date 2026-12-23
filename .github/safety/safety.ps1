# Checks on Windows, with the real browser, that pages can't fake the address
# bar or crash the search bar, that a clicked pop-up can answer its page, that
# Stop stops, and that a second RBz hands over to the first.
param([string]$Exe)
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public struct POINT { public int X, Y; }
public static class Win {
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint x, uint y, uint d, UIntPtr e);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr h, int x, int y, int w, int hh, bool r);
}
"@
$web = "http://127.0.0.1:8770"
$root = Join-Path $env:RUNNER_TEMP "rbz-safety"
$env:APPDATA = Join-Path $root "Roaming"; $env:LOCALAPPDATA = Join-Path $root "Local"
$dir = Join-Path $env:APPDATA "RBz"
New-Item -ItemType Directory -Force $dir, $env:LOCALAPPDATA, safety | Out-Null
$session = Join-Path $dir "session.tsv"
"a`t$web/`tOpener`np`t$web/second`tSecond" | Out-File -Encoding utf8NoBOM $session
$env:RBZ_DEBUG = "1"
$log = "safety/stderr.txt"
$failed = 0

function Check($name, $ok) {
  if ($ok) { "ok    $name" } else { "FAIL  $name"; $script:failed++ }
}
function Log { [string](Get-Content $log -Raw) }
function WaitLog($pattern, $seconds) {
  for ($i = 0; $i -lt $seconds * 4; $i++) { if ((Log) -match $pattern) { return $true }; Start-Sleep -Milliseconds 250 }
  $false
}
function Click($x, $y) {
  for ($i = 3; $i -ge 0; $i--) {
    $pt = New-Object POINT; $pt.X = $x - 6 * $i; $pt.Y = $y + 4 * $i
    $null = [Win]::ClientToScreen($p.MainWindowHandle, [ref]$pt)
    $null = [Win]::SetCursorPos($pt.X, $pt.Y); Start-Sleep -Milliseconds 60
  }
  Start-Sleep -Milliseconds 150
  [Win]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 80
  [Win]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
}
function Shot($name) {
  $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
  [System.Drawing.Graphics]::FromImage($bmp).CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
  $bmp.Save("$PWD/safety/$name.png")
}

$server = Start-Process python -ArgumentList "$PSScriptRoot/server.py", "8770" -PassThru
$p = Start-Process $Exe -PassThru -RedirectStandardError $log -RedirectStandardOutput safety/stdout.txt
try {
  Check "the page loads" (WaitLog 'LoadFinished\("http://127.0.0.1:8770/"\)' 40)
  Check "a page's own address change is shown" (WaitLog 'UrlChanged\("http://127.0.0.1:8770/moved"\)' 10)
  Check "a page can't show another site's address" ((Log) -notmatch 'UrlChanged\("https://')
  $flags = (Get-CimInstance Win32_Process -Filter "Name='msedgewebview2.exe'" | ForEach-Object CommandLine) -join "`n"
  Check "SmartScreen is not turned off" ($flags -and $flags -notmatch "msSmartScreenProtection")
  Check "sites are kept in separate processes" ($flags -notmatch "disable-site-isolation-trials|site-per-process|renderer-process-limit")

  $p.Refresh(); $null = [Win]::MoveWindow($p.MainWindowHandle, 20, 20, 960, 680, $true); Start-Sleep 1
  Click 600 350
  Start-Sleep 1; Shot "popup"
  Check "a clicked pop-up answers its page" (WaitLog 'TitleChanged\("answer: signed in"\)' 15)
  Check "it is a window, not a tab" ((Log) -notmatch 'NewWindowRequested')

  $null = (New-Object -ComObject WScript.Shell).AppActivate($p.Id); Start-Sleep 1
  [System.Windows.Forms.SendKeys]::SendWait("^t"); Start-Sleep 2
  Check "Ctrl+T works after an odd address" (-not $p.HasExited)
  [System.Windows.Forms.SendKeys]::SendWait("127.0.0.1:8770/slow{ENTER}"); Start-Sleep 1
  # Addresses without a scheme open as https, which this server isn't.
  [System.Windows.Forms.SendKeys]::SendWait("^l"); Start-Sleep 1
  [System.Windows.Forms.SendKeys]::SendWait("$web/slow{ENTER}")
  Check "a slow page starts loading" (WaitLog 'LoadStarted\("http://127.0.0.1:8770/slow"\)' 15)
  Start-Sleep 1; Shot "loading"
  Click 235 22
  Check "the X button asks to stop" (WaitLog 'message Stop' 5)
  Check "the page stops loading" (WaitLog 'LoadFinished\("http://127.0.0.1:8770/slow"\)' 10)

  $before = Get-Content $session -Raw
  $second = Start-Process $Exe -PassThru -RedirectStandardError safety/second.txt
  Check "a second RBz closes by itself" ($second.WaitForExit(15000))
  Check "the first RBz hears of it" (WaitLog 'message OpenedAgain' 5)
  Check "the saved tabs are untouched" ($before -match "Second" -and (Get-Content $session -Raw) -eq $before)
  Check "the first RBz still runs" (-not $p.HasExited)
} finally {
  Shot "end"
  foreach ($q in @($p, $server, $second)) { if ($q -and -not $q.HasExited) { Stop-Process $q -Force } }
}
if ($failed) { Get-Content $log | Select-Object -Last 80; exit 1 }
