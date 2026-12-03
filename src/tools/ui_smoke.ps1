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
    [switch]$DamagedProfile,
    [switch]$SourceSelection,
    [switch]$Background,
    [ValidateSet('native', '1', '1.5')][string]$Scale = 'native'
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
if ($Background) { $settings=$settings.TrimEnd('}')+',"close_to_tray":true}' }
if ($DamagedProfile) { $settings = '{"lan_only":' }
$settingsPath = Join-Path $profileDir 'settings.json'
[IO.File]::WriteAllText($settingsPath, $settings, (New-Object System.Text.UTF8Encoding($false)))

. (Join-Path $PSScriptRoot 'ui_native.ps1')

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
function LogicalHash([string]$path, [int]$left, [int]$top, [int]$right, [int]$bottom) {
    $scale = [UiSmoke]::Scale($script:window)
    RegionHash $path ([int]($left * $scale)) ([int]($top * $scale)) ([int]($right * $scale)) ([int]($bottom * $scale))
}
function TitleHash([string]$path) { LogicalHash $path 264 60 500 100 }
function SettingsHeadingHash([string]$path) {
    $scale = [UiSmoke]::Scale($script:window)
    RegionHash $path ([int](285 * $scale)) ([int](174 * $scale)) ([int](560 * $scale)) ([int](203 * $scale))
}
function ClickLogical([double]$x, [double]$y) { [UiSmoke]::Click($script:window, $x, $y) }

# --- run ---------------------------------------------------------------------
$stderrPath = Join-Path $Out 'client-stderr.txt'
function Start-Client {
    param([switch]$LaunchBackground)
    $oldScale = $env:SLINT_SCALE_FACTOR
    try {
        if ($Scale -ne 'native') {
            $env:SLINT_SCALE_FACTOR = $Scale
            [UiSmoke]::LogicalScale = [double]::Parse($Scale,[Globalization.CultureInfo]::InvariantCulture)
        }
        $arguments=@('--data-dir', ('"{0}"' -f $profileDir))
        if($LaunchBackground){$arguments+='--background'}
        Start-Process $Exe -ArgumentList $arguments -RedirectStandardError $stderrPath -PassThru
    } finally { $env:SLINT_SCALE_FACTOR = $oldScale }
}
function Wait-ClientWindow($process) {
    for ($i = 0; $i -lt 80; $i++) {
        Start-Sleep -Milliseconds 250
        $process.Refresh()
        if ($process.HasExited) { throw "client exited during startup (code $($process.ExitCode))" }
        $found = [UiSmoke]::Find([uint32]$process.Id)
        if ($found -ne [IntPtr]::Zero) { return $found }
    }
    throw 'main window was never created'
}
$client = Start-Client
try {
    $script:window = Wait-ClientWindow $client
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

    if ($Background) {
        $tray=[UiSmoke]::Tray([uint32]$client.Id)
        if ($tray -eq [IntPtr]::Zero) { throw 'Native notification icon window was not created' }
        [UiSmoke]::PostMessage($script:window,0x0010,[IntPtr]::Zero,[IntPtr]::Zero) | Out-Null
        Start-Sleep -Milliseconds 800
        $client.Refresh()
        if ($client.HasExited -or [UiSmoke]::IsWindowVisible($script:window)) { throw 'Close-to-tray did not retain a hidden running client' }
        [UiSmoke]::PostMessage($tray,0x802C,[IntPtr]::Zero,[IntPtr]1024) | Out-Null
        Start-Sleep -Milliseconds 800
        if (-not [UiSmoke]::IsWindowVisible($script:window)) { throw 'Tray Open did not restore the client' }
        [UiSmoke]::PostMessage($tray,[UiSmoke]::RegisterWindowMessage('TaskbarCreated'),[IntPtr]::Zero,[IntPtr]::Zero) | Out-Null
        Start-Sleep -Milliseconds 500
        Shot 'tray-restored' | Out-Null
        # A real visible Exit action, through the existing About panel.
        ClickLogical $Layout.NavSettings[0] $Layout.NavSettings[1]
        ClickLogical 691 127
        ClickLogical 956 212
        if (-not $client.WaitForExit(10000)) { throw 'Explicit Exit did not stop a close-to-tray client' }
        if ($client.ExitCode -ne 0) { throw 'Tray client failed during shutdown' }
        if ((Get-Item $stderrPath).Length -ne 0) {throw 'Tray client wrote stderr'}
        $stderrPath=Join-Path $Out 'client-background-stderr.txt'
        $client=Start-Client -LaunchBackground
        $script:window=[IntPtr]::Zero
        for($i=0;$i -lt 80;$i++) {
            Start-Sleep -Milliseconds 250
            $client.Refresh()
            if($client.HasExited){throw 'Background client exited during startup'}
            $script:window=[UiSmoke]::Find([uint32]$client.Id,$false)
            if($script:window -ne [IntPtr]::Zero -and -not [UiSmoke]::IsWindowVisible($script:window)){break}
        }
        if($script:window -eq [IntPtr]::Zero -or [UiSmoke]::IsWindowVisible($script:window)){throw 'Background launch did not retain a hidden main window'}
        $tray=[UiSmoke]::Tray([uint32]$client.Id)
        if($tray -eq [IntPtr]::Zero){throw 'Background launch has no recoverable tray window'}
        [UiSmoke]::PostMessage($tray,0x802C,[IntPtr]::Zero,[IntPtr]66560)|Out-Null
        Start-Sleep -Milliseconds 800
        if(-not [UiSmoke]::IsWindowVisible($script:window)){throw 'Background launch cannot be restored from tray'}
        Shot 'background-restored'|Out-Null
        ClickLogical $Layout.NavSettings[0] $Layout.NavSettings[1]
        ClickLogical 691 127
        ClickLogical 956 212
        if(-not $client.WaitForExit(10000) -or $client.ExitCode -ne 0){throw 'Background client did not exit normally'}
        Ok 'close-to-tray, callback Open, taskbar notification, background launch/recovery and explicit graceful exit'

    } elseif ($SourceSelection) {
        ClickLogical $Layout.NavSettings[0] $Layout.NavSettings[1]
        $index = [UiSmoke]::CaptureChoiceIndex($script:window)
        ClickLogical 1000 352
        if ([UiSmoke]::CaptureChoiceIndex($script:window) -ne $index) { throw 'Source catalog changed during selection' }
        ClickLogical 600 384
        for ($i=0; $i -lt $index; $i++) { [UiSmoke]::Key($script:window, 0x28) }
        [UiSmoke]::Key($script:window, 0x0D)
        Start-Sleep -Milliseconds 600
        $saved = Get-Content $settingsPath -Raw | ConvertFrom-Json
        if ($null -eq $saved.capture_window -or @($saved.capture_window.PSObject.Properties).Count -ne 0) { throw 'Window choice was not saved without native identifiers' }
        Shot 'source-selected' | Out-Null
        Close-UiClient $client $script:window
        if ((Get-Item $stderrPath).Length -ne 0) { throw 'First source client wrote stderr' }
        $stderrPath = Join-Path $Out 'client-restarted-stderr.txt'
        $client = Start-Client
        $script:window = Wait-ClientWindow $client
        Start-Sleep -Seconds $StartupSeconds
        ClickLogical $Layout.NavSettings[0] $Layout.NavSettings[1]
        Shot 'source-after-restart' | Out-Null
        if ($null -eq (Get-Content $settingsPath -Raw | ConvertFrom-Json).capture_window) { throw 'Restart discarded window mode' }
        ClickLogical 1000 352
        $count = [UiSmoke]::CaptureChoiceCount()
        ClickLogical 600 384
        # The restored, unavailable window is appended after the fresh catalog.
        # Slint's ComboBox supports arrows rather than Home/End navigation.
        for ($i=0; $i -lt $count; $i++) { [UiSmoke]::Key($script:window, 0x26) }
        [UiSmoke]::Key($script:window, 0x0D)
        Start-Sleep -Milliseconds 600
        if ($null -ne (Get-Content $settingsPath -Raw | ConvertFrom-Json).capture_window) { throw 'Explicit display selection did not clear window mode' }
        Shot 'source-display-selected' | Out-Null
        Ok 'owned window selected, identifiers omitted, restart retains mode, explicit display selection restores sharing'
    } else {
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
    if (-not $DamagedProfile) {
        ClickLogical 473 127
        $beforeDraft = LogicalHash (Shot '08-network-before-draft') 286 334 700 358
        ClickLogical 410 346
        [UiSmoke]::Text($script:window, 'https://draft.invalid')
        ClickLogical 410 566
        [UiSmoke]::Text($script:window, '37')
        ClickLogical 800 456
        $serverDraft = LogicalHash (Shot '08-network-drafts') 286 334 700 358
        if ($serverDraft -eq $beforeDraft) { Fail 'connection draft did not change through real keyboard input' }
        ClickLogical 293 127
        ClickLogical $Layout.SettingAllowControl[0] $Layout.SettingAllowControl[1]
        Start-Sleep -Seconds 2
        ClickLogical 473 127
        if ((LogicalHash (Shot '08-network-after-unrelated-save') 286 334 700 358) -ne $serverDraft) { Fail 'unrelated preference save overwrote connection draft' }
        ClickLogical 987 566
        Start-Sleep -Seconds 2
        if ((Get-Content $settingsPath -Raw | ConvertFrom-Json).upload_limit_mbps -ne 37) { Fail 'upload draft was lost or not persisted' }
        else { Ok 'upload draft retained across unrelated save and persisted' }
        if ((LogicalHash (Shot '08-network-after-upload-save') 286 334 700 358) -ne $serverDraft) { Fail 'upload save overwrote connection draft' }
        else { Ok 'connection draft retained across preference and upload saves' }
        ClickLogical 373 127
        ClickLogical 658 251
        Shot '08-video-custom' | Out-Null
        ClickLogical 410 295
        [UiSmoke]::Text($script:window, '1000')
        ClickLogical 660 295
        [UiSmoke]::Text($script:window, '700')
        ClickLogical 910 295
        [UiSmoke]::Text($script:window, '45')
        ClickLogical 293 127
        ClickLogical $Layout.SettingAllowControl[0] $Layout.SettingAllowControl[1]
        Start-Sleep -Seconds 2
        ClickLogical 373 127
        Shot '08-video-after-unrelated-save' | Out-Null
        ClickLogical 974 338
        Start-Sleep -Seconds 2
        $quality = Get-Content $settingsPath -Raw | ConvertFrom-Json
        if ($quality.video.max_width -ne 1000 -or $quality.video.max_height -ne 700 -or $quality.video.fps -ne 45 -or $quality.video_preset -ne 'custom') { Fail "custom video draft was lost or not persisted: $($quality.video | ConvertTo-Json -Compress)" }
        else { Ok 'custom video draft retained across unrelated save and persisted' }
    }
    if (-not $DamagedProfile) {
    # A native Slint popup owns Tab navigation, Esc cancellation and the saved
    # invoking focus. Enter after closing must reopen the same account action.
    ClickLogical 124 697
    $modalHeader = LogicalHash (Shot '09-account-modal') 180 128 680 178
    for ($i = 0; $i -lt 24; $i++) { [UiSmoke]::Key($script:window, 0x09) }
    [UiSmoke]::Key($script:window, 0x1B)
    $closedHeader = LogicalHash (Shot '09-modal-closed') 180 128 680 178
    if ($closedHeader -eq $modalHeader) { Fail 'Escape did not close account popup' }
    [UiSmoke]::Key($script:window, 0x0D)
    if ((LogicalHash (Shot '09-modal-reopened') 180 128 680 178) -ne $modalHeader) { Fail 'closing modal did not restore invoking keyboard focus' }
    else { Ok 'modal Tab navigation, Escape and invoking focus restoration' }
    [UiSmoke]::Key($script:window, 0x1B)
    }
    Shot '07-final' | Out-Null
    }
    $client.Refresh()
    if (-not $Background -and $client.HasExited) { Fail "client exited during the run (code $($client.ExitCode))" }
    Close-UiClient $client $script:window
} catch {
    if ($script:window -ne [IntPtr]::Zero) { try { Shot 'failure' | Out-Null } catch {} }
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
