<# Real Release UI directory pagination over an owned loopback account/peer. #>
param([string]$Out='verification/local/ui-files')
$ErrorActionPreference='Stop'
if (($PSVersionTable.PSEdition -eq 'Core' -and -not $IsWindows) -or -not [Environment]::UserInteractive) {
    Write-Output 'SKIP: file UI acceptance requires an interactive Windows desktop.'
    exit 2
}
. (Join-Path $PSScriptRoot 'ui_native.ps1')
[UiSmoke]::LogicalScale=1
$src=(Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $src
New-Item -ItemType Directory -Force $Out | Out-Null
$Out=(Resolve-Path $Out).Path
$fixture=$null
$client=$null
$fixtureRoot=$null
$window=[IntPtr]::Zero
$oldScale=$env:SLINT_SCALE_FACTOR
function Capture([string]$name) { [UiSmoke]::Cap($window,(Join-Path $Out "$name.png")) }
function ScrollbarHash([string]$path) {
    $bitmap=[Drawing.Bitmap]::FromFile($path)
    try {
        $hash=[long]17
        for($y=290;$y -lt 630;$y+=2){
            for($x=1016;$x -lt 1025;$x++){
                $hash=($hash*31+$bitmap.GetPixel($x,$y).ToArgb()) -band 0x7fffffff
            }
        }
        return $hash
    } finally {$bitmap.Dispose()}
}
function Downloaded([string]$name,[string]$expected) {
    $path=[IO.Path]::Combine($manifest.download_directory,$name)
    for($i=0;$i -lt 100 -and -not (Test-Path -LiteralPath $path);$i++) {
        $client.Refresh()
        if($client.HasExited){throw 'client exited during download'}
        Start-Sleep -Milliseconds 50
    }
    if(-not (Test-Path -LiteralPath $path)){throw "UI download did not commit $name"}
    if([IO.File]::ReadAllText($path) -ne $expected){throw "UI download content differs for $name"}
    Write-Output "ok: downloaded $name through the real UI"
}
try {
    $fixture=Start-Process 'target/release/examples/file_ui_fixture.exe' -WindowStyle Hidden -PassThru `
        -RedirectStandardOutput (Join-Path $Out 'fixture.stdout') -RedirectStandardError (Join-Path $Out 'fixture.stderr')
    $manifest=$null
    for($i=0;$i -lt 100;$i++){
        Start-Sleep -Milliseconds 200
        $manifestPath=Get-Content (Join-Path $Out 'fixture.stdout') -First 1
        if($manifestPath -and (Test-Path -LiteralPath $manifestPath)){
            $manifest=Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
            $fixtureRoot=[IO.Path]::GetDirectoryName($manifestPath)
            break
        }
        $fixture.Refresh()
        if($fixture.HasExited){throw 'loopback fixture exited before readiness'}
    }
    if(-not $manifest){throw 'loopback fixture readiness timed out'}
    Copy-Item -LiteralPath $manifestPath -Destination (Join-Path $Out 'manifest.json')
    $env:SLINT_SCALE_FACTOR='1'
    $client=Start-Process 'target/release/foldvia-client.exe' -ArgumentList '--data-dir',$manifest.profile -PassThru `
        -RedirectStandardError (Join-Path $Out 'client.stderr')
    for($i=0;$i -lt 80;$i++){
        Start-Sleep -Milliseconds 250
        $client.Refresh()
        if($client.HasExited){throw 'client exited before startup'}
        $window=[UiSmoke]::Find([uint32]$client.Id)
        if($window -ne [IntPtr]::Zero){break}
    }
    if($window -eq [IntPtr]::Zero){throw 'owned client window was not created'}
    Start-Sleep -Seconds 4
    [UiSmoke]::Click($window,140,231)
    Capture '01-devices'
    [UiSmoke]::Click($window,770,326)
    Start-Sleep -Seconds 2
    [UiSmoke]::Click($window,875,222)
    [UiSmoke]::Text($window,$manifest.remote_directory)
    [UiSmoke]::Key($window,13)
    Start-Sleep -Seconds 1
    Capture '02-first-page'
    $previous=ScrollbarHash (Join-Path $Out '02-first-page.png')
    for($page=2;$page -le 4;$page++){
        [UiSmoke]::Click($window,824,665)
        $changed=$false
        for($i=0;$i -lt 25;$i++){
            Capture "03-page-$page"
            $current=ScrollbarHash (Join-Path $Out "03-page-$page.png")
            if($current -ne $previous){$changed=$true;break}
            Start-Sleep -Milliseconds 200
        }
        if(-not $changed){throw "Directory page $page did not update the real list"}
        # Wait for the actor projection before sending another command.
        Start-Sleep -Milliseconds 300
        Capture "03-page-$page"
        $previous=ScrollbarHash (Join-Path $Out "03-page-$page.png")
    }
    # The first-page entry must remain in the accumulated model after page 4.
    [UiSmoke]::Click($window,750,360)
    [UiSmoke]::Click($window,850,708)
    [UiSmoke]::Text($window,$manifest.download_directory)
    [UiSmoke]::Click($window,998,708)
    Downloaded 'page-00.txt' 'owned-page-00'
    # Slint animates wheel movement. Drive the owned list to its boundary and
    # observe a stable scrollbar instead of selecting a moving/clipped row.
    $previous=$null
    $settled=$false
    for($i=0;$i -lt 8;$i++){
        [UiSmoke]::Wheel($window,850,450,-12000)
        Capture '04-last-page'
        $current=ScrollbarHash (Join-Path $Out '04-last-page.png')
        if($current -eq $previous){$settled=$true;break}
        $previous=$current
    }
    if(-not $settled){throw 'Remote list did not settle at its scroll boundary'}
    [UiSmoke]::Click($window,750,562)
    [UiSmoke]::Click($window,998,602)
    Downloaded 'page-24.txt' 'owned-page-24'
    Capture '05-complete'
    if((Get-Item (Join-Path $Out 'client.stderr')).Length -ne 0){throw 'client wrote stderr'}
    Close-UiClient $client $window
    Write-Output 'RESULT: PASS (27 entries, four pages, first and last page downloads)'
    exit 0
} catch {
    if($window -ne [IntPtr]::Zero){Capture 'failure'}
    Write-Output "FAIL: $($_.Exception.Message)"
    Write-Output $_.ScriptStackTrace
    exit 1
} finally {
    $env:SLINT_SCALE_FACTOR=$oldScale
    foreach($process in @($client,$fixture)){
        if($process){
            $process.Refresh()
            if(-not $process.HasExited){Stop-Process -Id $process.Id; $process.WaitForExit()}
        }
    }
    if($fixtureRoot){
        # Only the random child created by this exact fixture may be removed.
        if($fixtureRoot.StartsWith('\\?\')){$fixtureRoot=$fixtureRoot.Substring(4)}
        $parent=[IO.Path]::GetFullPath((Join-Path $src 'verification/gui'))
        if((Split-Path -Parent $fixtureRoot) -ne $parent -or (Split-Path -Leaf $fixtureRoot) -notmatch '^file-ui-[0-9a-f]{12}$'){
            throw "Refusing to remove unexpected fixture directory: $fixtureRoot"
        }
        Remove-Item -LiteralPath $fixtureRoot -Recurse -Force
    }
}
