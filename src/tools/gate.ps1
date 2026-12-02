<#
.SYNOPSIS
  Foldvia quality gate runner: runs the checks that match the change scope.

.DESCRIPTION
  Every tier is a superset of the previous one. Pick the smallest tier that
  covers the change. Run full on a Windows desktop with supported hardware.

    fast     format + architecture boundaries + all-target Release Clippy (~1 min)
    unit     fast + workspace library tests                               (~3 min)
    standard unit + release workspace tests (what CI runs on every push)  (~10 min)
    ui       standard + real packaged client UI smoke test                (~12 min)
    full     ui + shaped-network, capacity and hardware/perf matrices     (long)

  Nothing here weakens a threshold to make a run pass: a failure is reported
  with the failing command and its log file.

.EXAMPLE
  pwsh -File tools/gate.ps1 -Tier standard
  pwsh -File tools/gate.ps1 -Tier ui -Offline
#>
param(
    [ValidateSet('fast', 'unit', 'standard', 'ui', 'full')]
    [string]$Tier = 'standard',
    [switch]$Offline,
    [string]$LogDir = 'verification/local',
    [switch]$SkipUi,
    [switch]$Visual1080p
)
$ErrorActionPreference = 'Stop'
$src = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $src
New-Item -ItemType Directory -Force $LogDir | Out-Null

$cargoArgs = @()
if ($Offline) { $cargoArgs += @('--offline', '--locked') }
$hostExe = if (Get-Command pwsh -ErrorAction SilentlyContinue) { 'pwsh' } else { 'powershell' }

$script:failed = @()
$script:skipped = @()
$script:results = [ordered]@{}
$script:details = [ordered]@{}
function Step([string]$name, [scriptblock]$body, [switch]$AllowSkip) {
    Write-Output "== $name"
    $slug = $name.ToLower() -replace '[^a-z0-9]+', '-'
    $log = Join-Path $LogDir "$slug.log"
    $started = Get-Date
    # Native tools write progress and warnings to stderr. With
    # $ErrorActionPreference = 'Stop' (set above) Windows PowerShell turns those
    # lines into terminating errors, so a successful cargo run would look like a
    # gate failure. Native steps are judged by their exit code instead.
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $global:LASTEXITCODE = 0
    $scriptError = $false
    try {
        & $body *>&1 | ForEach-Object {
            # Continue is needed for native stderr in Windows PowerShell, but
            # must not hide command-not-found or other PowerShell errors.
            if ($_ -is [System.Management.Automation.ErrorRecord] -and
                $_.FullyQualifiedErrorId -notmatch '^NativeCommandError(Message)?$') {
                $scriptError = $true
            }
            $_
        } | Tee-Object -FilePath $log | Select-Object -Last 12 | ForEach-Object {
            # Preserve full reports in the raw log without duplicating a large
            # single-line JSON report into the gate's console transcript.
            $line = $_.ToString()
            if ($line.Length -gt 2000) { $line.Substring(0, 2000) + " ... [full line: $log]" }
            else { $_ }
        }
        $code = if ($scriptError) { 1 } else { $LASTEXITCODE }
    } catch {
        # A PowerShell launch/setup failure must not inherit an earlier native
        # exit code or prevent the remaining checks and gate.json being saved.
        $_ | Out-String | Tee-Object -FilePath $log -Append | Write-Output
        $code = 1
    } finally {
        $ErrorActionPreference = $previous
    }
    $script:details[$name] = [ordered]@{
        exit_code = $code
        duration_seconds = ((Get-Date) - $started).TotalSeconds
        log = $log
    }
    if ($AllowSkip -and $code -eq 2) {
        $script:skipped += $name
        $script:results[$name] = 'SKIP'
        Write-Output "   SKIP -> $log"
        return
    }
    if ($code -ne 0) {
        $script:failed += $name
        $script:results[$name] = 'FAIL'
        Write-Output ("   FAILED: exit code {0} -> {1}" -f $code, $log)
        return
    }
    $script:results[$name] = 'PASS'
    Write-Output ("   ok ({0:N1}s) -> {1}" -f ((Get-Date) - $started).TotalSeconds, $log)
}

$toolchain = $env:RUSTUP_TOOLCHAIN
if (-not $toolchain) { $env:RUSTUP_TOOLCHAIN = '1.100.0-x86_64-pc-windows-gnu' }
# A fresh shell may not have the Rust shims on PATH; find the per-user install.
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
    if (Test-Path (Join-Path $cargoBin 'cargo.exe')) {
        $env:PATH = "$cargoBin;$env:PATH"
    }
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Write-Output 'GATE: FAIL (cargo not found; install Rust or add %USERPROFILE%\.cargo\bin to PATH)'
    exit 1
}

Step 'architecture' { python tools/check_architecture.py }
Step 'weak-network-baseline' {
    python tools/relay_baseline.py --check docs/benchmarks/weak-network-2026-12-02.raw.json docs/benchmarks/weak-network-2026-12-02.json
}
Step 'format' { cargo fmt --all -- --check }
Step 'clippy' { cargo clippy --workspace --all-targets --release @cargoArgs -- -D warnings }

if ($Tier -eq 'unit') {
    Step 'unit-tests' { cargo test --workspace --release @cargoArgs --lib -- --test-threads=1 }
} elseif ($Tier -ne 'fast') {
    Step 'workspace-tests' { cargo test --workspace --release @cargoArgs -- --test-threads=1 }
}

if ($Tier -in @('ui', 'full') -and -not $SkipUi) {
    Step 'release-build' { cargo build --workspace --release @cargoArgs }
    Step 'ui-smoke' {
        & $hostExe -NoProfile -ExecutionPolicy Bypass -File tools/ui_smoke.ps1 -Scale 1 -Out (Join-Path $LogDir 'ui-100')
    } -AllowSkip
    Step 'ui-scaled' {
        & $hostExe -NoProfile -ExecutionPolicy Bypass -File tools/ui_smoke.ps1 -Scale 1.5 -Out (Join-Path $LogDir 'ui-150')
    } -AllowSkip
    Step 'ui-settings-recovery' {
        & $hostExe -NoProfile -ExecutionPolicy Bypass -File tools/ui_smoke.ps1 -Out (Join-Path $LogDir 'ui-recovery') -DamagedProfile
    } -AllowSkip
    Step 'file-ui-fixture' {
        cargo build -p foldvia-server --release @cargoArgs --example file_ui_fixture
    }
    if ($script:results['file-ui-fixture'] -eq 'PASS') {
        Step 'ui-file-pages' {
            & $hostExe -NoProfile -ExecutionPolicy Bypass -File tools/ui_files.ps1 -Out (Join-Path $LogDir 'ui-files')
        } -AllowSkip
    } else {
        $script:skipped += 'ui-file-pages'
        $script:results['ui-file-pages'] = 'SKIP'
    }
} elseif ($Tier -in @('ui', 'full')) {
    $script:skipped += 'ui-smoke'
    $script:results['ui-smoke'] = 'SKIP'
    $script:skipped += 'ui-scaled'
    $script:results['ui-scaled'] = 'SKIP'
    $script:skipped += 'ui-settings-recovery'
    $script:results['ui-settings-recovery'] = 'SKIP'
    $script:skipped += 'ui-file-pages'
    $script:results['ui-file-pages'] = 'SKIP'
}

if ($Tier -eq 'full') {
    Step 'relay-network-matrix' {
        cargo test -p foldvia-server --release @cargoArgs --test network_routes authenticated_relay_bandwidth_and_impairment_matrix -- --ignored --nocapture --test-threads=1
    }
    Step 'path-upgrade-qos' {
        cargo test -p foldvia-server --release @cargoArgs --test network_routes authenticated_path_upgrade_qos_matrix_shapes_every_carrier -- --ignored --nocapture --test-threads=1
    }
    Step 'shared-qos' {
        cargo test -p foldvia-server --release @cargoArgs --test network_routes four_sessions_share_global_budget_without_starving_media_or_files -- --ignored --nocapture --test-threads=1
    }
    Step 'capacity' {
        $capacityArgs = @('-HoldWindows', '1', '-Out', (Join-Path $LogDir 'capacity-run'))
        if ($Offline) { $capacityArgs += '-Offline' }
        & $hostExe -NoProfile -ExecutionPolicy Bypass -File tools/capacity_soak.ps1 @capacityArgs
    }
    Step 'hardware-video' {
        cargo test -p foldvia-server --release @cargoArgs --test video_session repeated_mixed_load_keeps_file_and_text_deadline -- --ignored --nocapture --test-threads=1
    }
    Step 'hardware-custom-profile' {
        cargo test -p foldvia-server --release @cargoArgs --test video_session wgc_custom_resolution_fps_and_bitrate_are_negotiated_end_to_end -- --ignored --nocapture --test-threads=1
    }
    Step 'hardware-recovery' {
        cargo test -p foldvia-server --release @cargoArgs --test video_session wgc_media_only_faults_reauthorize_and_restore_the_actual_controller -- --ignored --nocapture --test-threads=1
    }
    Step 'hardware-sdr-quality' {
        cargo test -p foldvia-platform --release @cargoArgs --lib actual_wgc_color_bar_quality -- --ignored --nocapture --test-threads=1
    }
    Step 'hardware-native-input' {
        cargo test -p foldvia-platform --release @cargoArgs --lib actual_native_input_coordinates_unicode_shared_ownership_and_revocation -- --ignored --nocapture --test-threads=1
    }
    Step 'hardware-visual-cadence' {
        cargo test -p foldvia-server --release @cargoArgs --test video_session wgc_visual_cadence_and_static_resume -- --ignored --nocapture --test-threads=1
    }
    if ($Visual1080p) {
        Step 'hardware-visual-1080p' {
            $old = $env:FOLDVIA_VISUAL_1080P
            try {
                $env:FOLDVIA_VISUAL_1080P = '1'
                cargo test -p foldvia-server --release @cargoArgs --test video_session wgc_visual_cadence_and_static_resume -- --ignored --nocapture --test-threads=1
            } finally { $env:FOLDVIA_VISUAL_1080P = $old }
        }
    }
    Step 'hardware-audio-stimulus' {
        cargo build -p foldvia-platform --release @cargoArgs --example audio_tone
    }
    if ($script:results['hardware-audio-stimulus'] -eq 'PASS') {
        foreach ($audioCase in @(
            @('hardware-audio-authorization', 'active_audio_request_cancel_reject_approve_retry_and_revoke'),
            @('hardware-audio-retry', 'wgc_video_audio_files_and_visibility_share_authorized_relay')
        )) {
            Step $audioCase[0] {
                # Each bounded case owns a fresh stimulus. audio_tone accepts at
                # most 120 s; one invalid 180 s launch would exit before testing.
                $tone = Start-Process 'target/release/examples/audio_tone.exe' -ArgumentList '120' `
                    -WindowStyle Hidden -PassThru -RedirectStandardOutput (Join-Path $LogDir ($audioCase[0] + '-tone.log')) `
                    -RedirectStandardError (Join-Path $LogDir ($audioCase[0] + '-tone.stderr'))
                $old = $env:REMOTELINK_AUDIO_TONE_PID
                try {
                    $env:REMOTELINK_AUDIO_TONE_PID = [string]$tone.Id
                    Start-Sleep -Milliseconds 250
                    $tone.Refresh()
                    if ($tone.HasExited) { throw "Owned audio stimulus exited before $($audioCase[0]); see its tone.stderr" }
                    cargo test -p foldvia-server --release @cargoArgs --test video_session $audioCase[1] -- --ignored --nocapture --test-threads=1
                } finally {
                    $env:REMOTELINK_AUDIO_TONE_PID = $old
                    $tone.Refresh()
                    if (-not $tone.HasExited) { Stop-Process -Id $tone.Id }
                }
            }
        }
    } else {
        $script:skipped += 'hardware-audio'
        $script:results['hardware-audio'] = 'SKIP'
    }
    Step 'benches' { cargo bench -p foldvia-server @cargoArgs --bench dual_plane --bench shared_link }
}

$status = if ($script:failed.Count) { 'FAIL' } elseif ($script:skipped.Count) { 'SKIP' } else { 'PASS' }
[ordered]@{tier=$Tier; status=$status; checks=$script:results; details=$script:details} |
    ConvertTo-Json -Depth 4 | Set-Content (Join-Path $LogDir 'gate.json') -Encoding utf8
if ($status -eq 'FAIL') {
    Write-Output ("GATE {0}: FAIL ({1})" -f $Tier, ($script:failed -join ', '))
    exit 1
}
if ($status -eq 'SKIP') {
    Write-Output ("GATE {0}: SKIP ({1})" -f $Tier, ($script:skipped -join ', '))
    exit 2
}
Write-Output "GATE ${Tier}: PASS"
exit 0
