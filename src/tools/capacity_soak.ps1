<# Run the real capacity test from an owned copy, leaving Cargo outputs unlocked. #>
param(
    [ValidateRange(1,160)][int]$HoldWindows=160,
    [string]$Out='verification/local/capacity-soak',
    [switch]$Offline
)
$ErrorActionPreference='Stop'
$src=(Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $src
New-Item -ItemType Directory -Force $Out | Out-Null
$Out=(Resolve-Path $Out).Path
if(-not (Get-Command cargo -ErrorAction SilentlyContinue)){
    $env:PATH="$(Join-Path $env:USERPROFILE '.cargo/bin');$env:PATH"
}
$oldToolchain=$env:RUSTUP_TOOLCHAIN
if(-not $oldToolchain){$env:RUSTUP_TOOLCHAIN='1.100.0-x86_64-pc-windows-gnu'}
$oldProcess=$env:FOLDVIA_CAPACITY_SERVER_PROCESS
$oldWindows=$env:FOLDVIA_CAPACITY_HOLD_WINDOWS
$ownedRun=$null
try {
    $cargoArgs=@('test','-p','foldvia-server','--release','--test','accounts_online','--no-run','--message-format=json')
    if($Offline){$cargoArgs+=@('--offline','--locked')}
    # Cargo's structured artifact path avoids hard-coded target hashes and
    # prevents running a stale executable after a failed build.
    $previous=$ErrorActionPreference
    $ErrorActionPreference='Continue'
    try {
        & cargo @cargoArgs 1> (Join-Path $Out 'build.jsonl') 2> (Join-Path $Out 'build.stderr')
        $buildCode=$LASTEXITCODE
    } finally {$ErrorActionPreference=$previous}
    if($buildCode -ne 0){throw "capacity build failed ($buildCode); see build.stderr"}
    $artifacts=@(Get-Content (Join-Path $Out 'build.jsonl') | ForEach-Object {
        $record=$_ | ConvertFrom-Json
        if($record.reason -eq 'compiler-artifact' -and $record.target.name -eq 'accounts_online' -and $record.executable){
            $record.executable
        }
    })
    if($artifacts.Count -ne 1){throw 'Cargo did not identify exactly one capacity test executable'}
    $ownedRun=Join-Path $Out ('run-'+[guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory $ownedRun | Out-Null
    $executable=Join-Path $ownedRun ([IO.Path]::GetFileName($artifacts[0]))
    Copy-Item -LiteralPath $artifacts[0] -Destination $executable
    $env:FOLDVIA_CAPACITY_SERVER_PROCESS='1'
    $env:FOLDVIA_CAPACITY_HOLD_WINDOWS=[string]$HoldWindows
    $previous=$ErrorActionPreference
    $ErrorActionPreference='Continue'
    try {
        & $executable --ignored --nocapture --test-threads=1 *>&1 |
            Tee-Object -FilePath (Join-Path $Out 'capacity.log')
        $code=$LASTEXITCODE
    } finally {$ErrorActionPreference=$previous}
    [ordered]@{status=$(if($code -eq 0){'PASS'}else{'FAIL'});hold_windows=$HoldWindows;exit_code=$code} |
        ConvertTo-Json | Set-Content (Join-Path $Out 'result.json') -Encoding utf8
    exit $code
} catch {
    Write-Output "FAIL: $($_.Exception.Message)"
    exit 1
} finally {
    $env:FOLDVIA_CAPACITY_SERVER_PROCESS=$oldProcess
    $env:FOLDVIA_CAPACITY_HOLD_WINDOWS=$oldWindows
    $env:RUSTUP_TOOLCHAIN=$oldToolchain
    if($ownedRun){
        $resolved=[IO.Path]::GetFullPath($ownedRun)
        if([IO.Path]::GetDirectoryName($resolved) -ne $Out -or [IO.Path]::GetFileName($resolved) -notmatch '^run-[0-9a-f]{32}$'){
            throw 'Unexpected capacity fixture cleanup target'
        }
        Remove-Item -LiteralPath $resolved -Recurse -Force
    }
}
