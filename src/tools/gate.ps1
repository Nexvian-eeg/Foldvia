<#
.SYNOPSIS
  Foldvia quality gate runner: runs the checks that match the change scope.

.DESCRIPTION
  Every tier is a superset of the previous one. Pick the smallest tier that
  covers the change; CI runs `-Tier full` on main and release tags.

    fast     format + architecture boundaries + workspace check          (~1 min)
    unit     fast + library/unit tests for the changed crates             (~3 min)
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
    [switch]$SkipUi
)
$ErrorActionPreference = 'Stop'
$src = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $src
New-Item -ItemType Directory -Force $LogDir | Out-Null

$cargoArgs = @()
if ($Offline) { $cargoArgs += @('--offline', '--locked') }

$script:failed = @()
function Step([string]$name, [scriptblock]$body) {
    Write-Output "== $name"
    $log = Join-Path $LogDir ($name.ToLower() -replace '[^a-z0-9]+', '-') + '.log'
    $started = Get-Date
    try {
        & $body 2>&1 | Tee-Object -FilePath $log | Select-Object -Last 12
        if ($LASTEXITCODE -ne 0) { throw "exit code $LASTEXITCODE" }
        Write-Output ("   ok ({0:N1}s) -> {1}" -f ((Get-Date) - $started).TotalSeconds, $log)
    } catch {
        $script:failed += $name
        Write-Output ("   FAILED: {0}  -> {1}" -f $_.Exception.Message, $log)
    }
}

$toolchain = $env:RUSTUP_TOOLCHAIN
if (-not $toolchain) { $env:RUSTUP_TOOLCHAIN = '1.100.0-x86_64-pc-windows-gnu' }

Step 'architecture' { python tools/check_architecture.py }
Step 'format' { cargo fmt --all -- --check }
Step 'clippy' { cargo clippy --workspace --all-targets --release @cargoArgs -- -D warnings }

if ($Tier -eq 'fast') { }
elseif ($Tier -eq 'unit') {
    Step 'unit-tests' { cargo test --workspace --release @cargoArgs --lib -- --test-threads=1 }
} else {
    Step 'workspace-tests' { cargo test --workspace --release @cargoArgs -- --test-threads=1 }
}

if ($Tier -in @('ui', 'full') -and -not $SkipUi) {
    Step 'release-build' { cargo build --workspace --release @cargoArgs }
    Step 'ui-smoke' {
        pwsh -NoProfile -File tools/ui_smoke.ps1 -Out (Join-Path $LogDir 'ui')
        if ($LASTEXITCODE -eq 2) {
            Write-Output 'UI smoke skipped: no interactive desktop in this session.'
            $global:LASTEXITCODE = 0
        }
    }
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
        cargo test -p foldvia-server --release @cargoArgs --test accounts_online -- --ignored --nocapture --test-threads=1
    }
    Step 'hardware-video' {
        cargo test -p foldvia-server --release @cargoArgs --test video_session wgc_hardware_video_through_current_server_relay -- --ignored --nocapture --test-threads=1
    }
    Step 'benches' { cargo bench -p foldvia-server @cargoArgs --bench dual_plane --bench shared_link }
}

if ($script:failed.Count -gt 0) {
    Write-Output ("GATE {0}: FAIL ({1})" -f $Tier, ($script:failed -join ', '))
    exit 1
}
Write-Output "GATE ${Tier}: PASS"
exit 0
