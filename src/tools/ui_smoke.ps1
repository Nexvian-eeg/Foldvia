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
    [int]$StartupSeconds = 4,
    [switch]$DamagedProfile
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
$profileDir = Join-Path $Out ('profile-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory $profileDir | Out-Null

# Logical coordinates of the fixed shell (sidebar 240px, page padding 24px).
# The assertions below fail loudly when the layout moves, which is the point.
$Layout = @{
    NavDevices          = @(140, 189)
    NavFiles            = @(140, 231)
    NavSettings         = @(140, 274)
    SettingAllowControl = @(982, 221)
}
$SettingTabs = @(
    @('display', 373), @('network', 473), @('account', 582), @('about', 691)
)

$settings = '{"lan_only":false,"selected":"http://127.0.0.1:1","saved_servers":[],"block_incoming":false,"bound_without_confirmation":false,"request_clipboard":false,"allow_audio":true,"update_source":"auto","check_updates_on_start":false}'
if ($DamagedProfile) { $settings = '{"lan_only":' }
$settingsPath = Join-Path $profileDir 'settings.json'
[IO.File]::WriteAllText($settingsPath, $settings, (New-Object System.Text.UTF8Encoding($false)))

$drawingReferences = @([System.Drawing.Bitmap].Assembly.Location, [System.Drawing.Rectangle].Assembly.Location) | Select-Object -Unique
if ($PSVersionTable.PSEdition -eq 'Core') {
    $framework = Split-Path -Parent ([System.Drawing.Bitmap].Assembly.Location)
    $drawingReferences = @($drawingReferences) + @('System.Threading.Thread') + @(
        Get-ChildItem -LiteralPath $framework -Filter 'System.Private.Windows.*.dll' |
            Select-Object -ExpandProperty FullName
    )
}
Add-Type -ReferencedAssemblies $drawingReferences -TypeDefinition @'
using System; using System.Drawing; using System.Drawing.Imaging; using System.Runtime.InteropServices;
public static class UiSmoke {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr c);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint f);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern uint MapVirtualKey(uint code, uint type);
  [DllImport("user32.dll", EntryPoint="GetWindowThreadProcessId")] public static extern uint Pid(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr h, System.Text.StringBuilder s, int n);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, System.Text.StringBuilder s, int n);
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  public static void Init(){ SetProcessDpiAwarenessContext((IntPtr)(-4)); }
  public static double Scale(IntPtr h){ return GetDpiForWindow(h)/96.0; }
  public static string Size(IntPtr h){ RECT r; GetWindowRect(h,out r); return (r.Right-r.Left) + "x" + (r.Bottom-r.Top); }
  public static string Title(IntPtr h){ var s=new System.Text.StringBuilder(256); GetWindowText(h,s,256); return s.ToString(); }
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
  public static void ClickRecovery(IntPtr h){
    RECT r;
    if (!GetClientRect(h, out r)) throw new InvalidOperationException("Recovery window client area unavailable");
    double scale = Scale(h);
    Click(h, r.Right / scale - 80, r.Bottom / scale - 32);
  }
  public static void Key(IntPtr h, uint key){
    int scan = (int)MapVirtualKey(key, 0) << 16;
    SendMessage(h, 0x0100, (IntPtr)key, (IntPtr)(scan | 1));
    SendMessage(h, 0x0101, (IntPtr)key, (IntPtr)(scan | unchecked((int)0xc0000001)));
    System.Threading.Thread.Sleep(500);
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
function RegionHash([string]$path, [int]$left, [int]$top, [int]$right, [int]$bottom) {
    $bmp = [System.Drawing.Bitmap]::FromFile($path)
    try {
        $sum = [long]17
        for ($y = $top; $y -lt $bottom; $y += 2) {
            for ($x = $left; $x -lt $right; $x += 2) {
                if ($x -lt $bmp.Width -and $y -lt $bmp.Height) {
                    $sum = ($sum * 31 + $bmp.GetPixel($x, $y).ToArgb()) -band 0x7FFFFFFF
                }
            }
        }
        return $sum
    } finally { $bmp.Dispose() }
}
function TitleHash([string]$path) { RegionHash $path 380 60 700 130 }
function SettingsHeadingHash([string]$path) {
    $scale = [UiSmoke]::Scale($script:window)
    RegionHash $path ([int](285 * $scale)) ([int](174 * $scale)) ([int](560 * $scale)) ([int](203 * $scale))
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
    if ($DamagedProfile) {
        $recoveryTitle = -join ([char[]]@(0x914d, 0x7f6e, 0x6062, 0x590d))
        if (-not ([UiSmoke]::Title($script:window).Contains($recoveryTitle))) {
            throw 'invalid settings did not open the recovery window'
        }
        if ([IO.File]::ReadAllText($settingsPath) -ne $settings) { throw 'startup altered the damaged file' }
        Start-Sleep -Seconds $StartupSeconds
        Shot '00-recovery' | Out-Null
        [UiSmoke]::ClickRecovery($script:window)
        for ($i = 0; $i -lt 80; $i++) {
            Start-Sleep -Milliseconds 250
            $client.Refresh()
            if ($client.HasExited) { throw "client exited after the recovery action" }
            $script:window = [UiSmoke]::Find([uint32]$client.Id)
            if ($script:window -ne [IntPtr]::Zero -and -not ([UiSmoke]::Title($script:window).Contains($recoveryTitle))) { break }
        }
        if ($script:window -eq [IntPtr]::Zero -or ([UiSmoke]::Title($script:window).Contains($recoveryTitle))) {
            if ($script:window -ne [IntPtr]::Zero) { Shot '00-recovery-after-action' | Out-Null }
            $backups = @(Get-ChildItem -LiteralPath $profileDir -Filter 'settings.damaged-*.json')
            throw "the main window did not follow recovery ($($backups.Count) backups)"
        }
        $copies = @(Get-ChildItem -LiteralPath $profileDir -Filter 'settings.damaged-*.json')
        if ($copies.Count -ne 1 -or [IO.File]::ReadAllText($copies[0].FullName) -ne $settings) {
            throw 'recovery did not preserve the damaged settings'
        }
        $recovered = Get-Content $settingsPath -Raw | ConvertFrom-Json
        if (-not $recovered.lan_only -or -not $recovered.block_incoming -or $recovered.allow_audio) {
            throw 'recovery did not retain safe network defaults'
        }
        Ok 'damaged settings backed up and recovered'
    }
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
    if (-not $DamagedProfile) {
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
    }

    $headings = @{}
    $headings[(SettingsHeadingHash (Shot '05-settings-general'))] = 'general'
    foreach ($tab in $SettingTabs) {
        ClickLogical $tab[1] 127
        $hash = SettingsHeadingHash (Shot "06-settings-$($tab[0])")
        if ($headings.ContainsKey($hash)) {
            Fail "settings '$($tab[0])' shows the same panel as '$($headings[$hash])'"
        } else {
            $headings[$hash] = $tab[0]
            Ok "opened settings panel '$($tab[0])'"
        }
    }
    # Focus General by pointer, then reach and activate the adjacent tab with keys.
    ClickLogical 293 127
    [UiSmoke]::Key($script:window, 0x09)
    [UiSmoke]::Key($script:window, 0x0D)
    $keyboardHash = SettingsHeadingHash (Shot '06-settings-keyboard')
    if ($headings[$keyboardHash] -ne 'display') { Fail 'Tab and Enter did not activate the display panel' }
    else { Ok 'Tab and Enter activate the display panel' }
    Shot '07-final' | Out-Null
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
if (-not $Keep) {
    $resolvedProfile = (Resolve-Path -LiteralPath $profileDir).Path
    if ((Split-Path -Parent $resolvedProfile) -ne $Out) { throw 'unexpected fixture profile path' }
    Remove-Item -LiteralPath $resolvedProfile -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Output "screenshots: $Out"
if ($script:failures.Count -gt 0) {
    Write-Output "RESULT: FAIL ($($script:failures.Count) problem(s))"
    exit 1
}
Write-Output 'RESULT: PASS'
exit 0
