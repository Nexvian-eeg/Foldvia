<#
.SYNOPSIS
  Real-client UI smoke test for Foldvia: drives the shipped release client.

.DESCRIPTION
  Launches `foldvia-client.exe` against a throwaway data directory, navigates the
  main window with real window messages, captures screenshots, and asserts on
  observable results (page changes, persisted settings, no stderr, process alive).

  This complements `cargo test`: those tests exercise the core without a window,
  this one proves the packaged UI is wired to the core.

  Requirements: an unlocked interactive Windows desktop. On a session without a
  visible desktop the script exits with code 2 (skipped) instead of failing.

.EXAMPLE
  pwsh -File tools/ui_smoke.ps1
  pwsh -File tools/ui_smoke.ps1 -Out D:\shots -Keep
#>
param(
    [string]$Exe = "target/release/foldvia-client.exe",
    [string]$Out = ".tmp/ui-smoke",
    [switch]$Keep,
    [int]$StartupSeconds = 4
)

$ErrorActionPreference = 'Stop'

# --- preconditions -----------------------------------------------------------
if ($PSVersionTable.PSEdition -eq 'Core' -and -not $IsWindows) {
    Write-Output "SKIP: UI smoke test requires Windows."
    exit 2
}
if (-not [Environment]::UserInteractive) {
    Write-Output "SKIP: UI smoke test requires an interactive desktop session."
    exit 2
}
if (-not (Test-Path $Exe)) {
    Write-Output "FAIL: client binary not found: $Exe (run cargo build --release first)"
    exit 1
}
$Exe = (Resolve-Path $Exe).Path
New-Item -ItemType Directory -Force $Out | Out-Null
$Out = (Resolve-Path $Out).Path
$profileDir = Join-Path $Out 'profile'
Remove-Item -Recurse -Force $profileDir -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $profileDir | Out-Null

# Logical coordinates of the fixed shell (sidebar 240px, page padding 24px).
# The assertions below fail loudly when the layout moves, which is the point.
$Layout = @{
    NavDevices          = @(140, 189)
    NavFiles            = @(140, 231)
    NavSettings         = @(140, 274)
    SettingAllowControl = @(982, 221)
}

$settings = '{"lan_only":false,"selected":"https://remote.networkcore.top","saved_servers":[],"block_incoming":false,"bound_without_confirmation":false,"request_clipboard":false,"allow_audio":true,"update_source":"auto","check_updates_on_start":false}'
$settingsPath = Join-Path $profileDir 'settings.json'
[IO.File]::WriteAllText($settingsPath, $settings, (New-Object System.Text.UTF8Encoding($false)))

Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System; using System.Drawing; using System.Drawing.Imaging; using System.Runtime.InteropServices;
public static class UiSmoke {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint f);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll", EntryPoint="GetWindowThreadProcessId")] public static extern uint Pid(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr h, System.Text.StringBuilder s, int n);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, System.Text.StringBuilder s, int n);
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  public static void Init(){ SetProcessDpiAwarenessContext((IntPtr)(-4)); }
  public static double Scale(IntPtr h){ return GetDpiForWindow(h)/96.0; }
  public static string Size(IntPtr h){ RECT r; GetWindowRect(h,out r); return (r.Right-r.Left) + "x" + (r.Bottom-r.Top); }
  public static void Cap(IntPtr h, string p){
    RECT r; GetWindowRect(h,out r);
    using(var b=new Bitmap(r.Right-r.Left,r.Bottom-r.Top,PixelFormat.Format32bppArgb))
    using(var g=Graphics.FromImage(b)){ var dc=g.GetHdc(); PrintWindow(h,dc,2); g.ReleaseHdc(dc); b.Save(p,ImageFormat.Png); }
  }
  // Window messages carry client-area pixels, so logical coordinates only need
  // the DPI scale; the window's screen position is irrelevant.
  public static void Click(IntPtr h, double lx, double ly){
    double s = Scale(h);
    int x = (int)Math.Round(lx*s), y = (int)Math.Round(ly*s);
    IntPtr lp = (IntPtr)((y << 16) | (x & 0xFFFF));
    SendMessage(h, 0x0200, IntPtr.Zero, lp);          // WM_MOUSEMOVE: hover state
    System.Threading.Thread.Sleep(80);
    SendMessage(h, 0x0201, (IntPtr)1, lp);            // WM_LBUTTONDOWN
    System.Threading.Thread.Sleep(60);
    SendMessage(h, 0x0202, IntPtr.Zero, lp);          // WM_LBUTTONUP
    System.Threading.Thread.Sleep(600);
  }
  public static IntPtr Find(uint pid){
    IntPtr found = IntPtr.Zero;
    EnumWindows((h,l) => {
      uint p; Pid(h, out p);
      if (p != pid || !IsWindowVisible(h)) return true;
      RECT r; if (!GetWindowRect(h, out r)) return true;
      if (r.Right-r.Left < 400 || r.Bottom-r.Top < 300) return true;
      var cls = new System.Text.StringBuilder(256); GetClassName(h, cls, 256);
      var title = new System.Text.StringBuilder(256); GetWindowText(h, title, 256);
      if (cls.ToString().Contains("Slint") || title.ToString().Contains("Foldvia")) { found = h; return false; }
      return true;
    }, IntPtr.Zero);
    return found;
  }
}
'@
[UiSmoke]::Init()

# --- helpers -----------------------------------------------------------------
$script:failures = [System.Collections.Generic.List[string]]::new()
function Fail([string]$message) { $script:failures.Add($message); Write-Output "FAIL: $message" }
function Ok([string]$message) { Write-Output "ok: $message" }
function Shot([string]$name) {
    $path = Join-Path $Out "$name.png"
    [UiSmoke]::Cap($script:window, $path)
    return $path
}
# Hash of a small, stable region (page title). Detects page changes without
# depending on toasts or animation frames.
function TitleHash([string]$path) {
    $bmp = [System.Drawing.Bitmap]::FromFile($path)
    try {
        $sum = [long]17
        for ($y = 60; $y -lt 130; $y += 2) {
            for ($x = 380; $x -lt 700; $x += 2) {
                if ($x -lt $bmp.Width -and $y -lt $bmp.Height) {
                    $sum = ($sum * 31 + $bmp.GetPixel($x, $y).ToArgb()) -band 0x7FFFFFFF
                }
            }
        }
        return $sum
    } finally { $bmp.Dispose() }
}
function ClickLogical([double]$x, [double]$y) { [UiSmoke]::Click($script:window, $x, $y) }

# --- run ---------------------------------------------------------------------
$stderrPath = Join-Path $Out 'client-stderr.txt'
$client = Start-Process $Exe -ArgumentList '--data-dir', $profileDir `
    -RedirectStandardError $stderrPath -PassThru
try {
    $script:window = [IntPtr]::Zero
    for ($i = 0; $i -lt 80; $i++) {
        Start-Sleep -Milliseconds 250
        $client.Refresh()
        if ($client.HasExited) { throw "client exited during startup (code $($client.ExitCode))" }
        $script:window = [UiSmoke]::Find([uint32]$client.Id)
        if ($script:window -ne [IntPtr]::Zero) { break }
    }
    if ($script:window -eq [IntPtr]::Zero) { throw 'main window was never created' }
    Ok "window created ($([UiSmoke]::Size($script:window)))"
    Start-Sleep -Seconds $StartupSeconds

    $homeShot = Shot '01-home'
    $homeTitle = TitleHash $homeShot
    Ok 'captured home'

    # Sidebar pages must actually change the content area.
    $pairs = @(
        @('devices', $Layout.NavDevices, '02-devices'),
        @('files', $Layout.NavFiles, '03-files'),
        @('settings', $Layout.NavSettings, '04-settings')
    )
    $seen = @{}
    foreach ($pair in $pairs) {
        ClickLogical $pair[1][0] $pair[1][1]
        $path = Shot $pair[2]
        $hash = TitleHash $path
        if ($hash -eq $homeTitle) { Fail "page '$($pair[0])' did not change the content area" }
        elseif ($seen.ContainsKey($hash)) { Fail "page '$($pair[0])' shows the same content as '$($seen[$hash])'" }
        else { $seen[$hash] = $pair[0]; Ok "navigated to $($pair[0])" }
    }

    # A real switch must persist through the core to settings.json.
    $before = (Get-Content $settingsPath -Raw | ConvertFrom-Json).block_incoming
    ClickLogical $Layout.SettingAllowControl[0] $Layout.SettingAllowControl[1]
    Start-Sleep -Seconds 2
    $after = $null
    if (Test-Path $settingsPath) {
        $after = (Get-Content $settingsPath -Raw | ConvertFrom-Json).block_incoming
    }
    if ($null -eq $after) { Fail 'settings.json disappeared after toggling a switch' }
    elseif ($after -eq $before) { Fail "toggling the inbound switch did not persist (block_incoming stayed $before)" }
    else {
        Ok "switch persisted (block_incoming $before -> $after)"
        ClickLogical $Layout.SettingAllowControl[0] $Layout.SettingAllowControl[1]
        Start-Sleep -Seconds 2
        $restored = (Get-Content $settingsPath -Raw | ConvertFrom-Json).block_incoming
        if ($restored -ne $before) { Fail "switch did not toggle back (expected $before, got $restored)" }
        else { Ok 'switch toggled back' }
    }

    Shot '05-final' | Out-Null
    $client.Refresh()
    if ($client.HasExited) { Fail "client exited during the run (code $($client.ExitCode))" }
} catch {
    Fail $_.Exception.Message
} finally {
    $client.Refresh()
    if (-not $client.HasExited) { Stop-Process -Id $client.Id -Force }
    Start-Sleep -Milliseconds 400
}

$stderrText = if (Test-Path $stderrPath) { (Get-Content $stderrPath -Raw) } else { '' }
if ($stderrText -and $stderrText.Trim().Length -gt 0) {
    Fail "client wrote to stderr: $($stderrText.Trim())"
} else {
    Ok 'no stderr output'
}
if (-not $Keep) { Remove-Item -Recurse -Force $profileDir -ErrorAction SilentlyContinue }

Write-Output "screenshots: $Out"
if ($script:failures.Count -gt 0) {
    Write-Output "RESULT: FAIL ($($script:failures.Count) problem(s))"
    exit 1
}
Write-Output 'RESULT: PASS'
exit 0
