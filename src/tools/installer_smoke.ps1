<# Actual Inno failure/repair acceptance, using a unique AppId/name and user install.
   The [Run] entry is omitted from the fixture; elevation and automatic restart
   remain separate acceptance items. Never modifies the installed Foldvia AppId. #>
param([string]$Out='verification/local/installer-smoke',[switch]$StartupCleanupOnly)
$ErrorActionPreference='Stop'
$src=(Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $src
New-Item -ItemType Directory -Force $Out|Out-Null
$out=(Resolve-Path $Out).Path
$compiler=Join-Path $env:LOCALAPPDATA 'Programs/Inno Setup 6/ISCC.exe'
if(-not (Test-Path $compiler)){Write-Output 'SKIP: Inno Setup 6 is unavailable';exit 2}
$version=python -c "import tomllib; print(tomllib.load(open('Cargo.toml','rb'))['workspace']['package']['version'])"
if($LASTEXITCODE -ne 0){throw 'Cannot read workspace version'}
$sourceExe=Join-Path $src 'target/release/foldvia-client.exe'
if(-not (Test-Path $sourceExe)){throw 'Build the Release client first'}
$template=Get-Content (Join-Path $src 'packaging/foldvia-client.iss') -Raw
$identity='AppId={{6F1D0C3E-5B2A-4C8D-9E7F-1A2B3C4D5E6F}'
if(-not $template.Contains($identity)){throw 'Installer identity changed; review fixture isolation'}
$fixtureId=[guid]::NewGuid()
$template=$template.Replace($identity,'AppId={{'+$fixtureId.ToString('D')+'}')
$brand=[regex]::Match($template,'(?m)^#define AppName "([^"\r\n]+)"')
if(-not $brand.Success){throw 'Installer brand definition changed; review fixture isolation'}
$fixtureName=$brand.Groups[1].Value+' 验收-'+$fixtureId.ToString('N')
$template=$template.Replace($brand.Value,'#define AppName "'+$fixtureName+'"')
$shortcutFiles=@([Environment]::GetFolderPath('DesktopDirectory'),[Environment]::GetFolderPath('Programs'))|ForEach-Object {Join-Path $_ ($fixtureName+'.lnk')}
foreach($path in $shortcutFiles){if(Test-Path -LiteralPath $path){throw 'Private shortcut unexpectedly exists'}}
$existingShortcuts=@{}
foreach($kind in @('DesktopDirectory','CommonDesktopDirectory','Programs','CommonPrograms')) {
 $path=Join-Path ([Environment]::GetFolderPath($kind)) ($brand.Groups[1].Value+'.lnk')
 $existingShortcuts[$path]=if(Test-Path -LiteralPath $path){(Get-FileHash -LiteralPath $path).Hash}else{$null}
}

$startupSubkey='Software\Foldvia\Tests\InstallerStartup-'+[guid]::NewGuid().ToString('N')
$template=$template.Replace('#define StartupRunKey "Software\Microsoft\Windows\CurrentVersion\Run"','#define StartupRunKey "'+$startupSubkey+'"')
$startupRegistry='HKCU:\'+$startupSubkey

$template=$template.Replace('..\..\assets\branding\foldvia.ico',(Join-Path $src '../assets/branding/foldvia.ico'))
$template=$template.Replace('..\..\THIRD_PARTY_NOTICES.md',(Join-Path $src '../THIRD_PARTY_NOTICES.md'))
$run=$template.IndexOf('[Run]');$code=$template.IndexOf('[Code]')
if($run -lt 0 -or $code -le $run){throw 'Unexpected installer layout'}
$template=$template.Remove($run,$code-$run)
$fixture=Join-Path $out 'isolated-installer.iss'
$template|Set-Content $fixture -Encoding utf8BOM
$packageDir=Join-Path $out 'isolated-package'
& $compiler /Q "/DAppVersion=$version" /DInstallPrivileges=lowest "/DSourceExe=$sourceExe" "/DOutputDir=$packageDir" $fixture *> (Join-Path $out 'build.log')
if($LASTEXITCODE -ne 0){throw 'Installer fixture build failed; see build.log'}
$setup=Join-Path $packageDir "Foldvia-Setup-$version-x64.exe"
$install=Join-Path $out 'isolated-installed'
$flag=Join-Path (Split-Path $setup) 'uac-ready.flag'
function InnoPath($name,$path) { '/{0}="{1}"' -f $name,$path }
$common=@('/VERYSILENT','/SUPPRESSMSGBOXES','/SP-','/NORESTART','/TASKS=desktopicon',(InnoPath 'DIR' $install))
$results=[ordered]@{}
function RunCase($name,$arguments,$success) {
 $process=Start-Process $setup -ArgumentList ($common+$arguments+@((InnoPath 'LOG' (Join-Path $out ($name+'-install.log'))))) -WindowStyle Hidden -PassThru -Wait
 $results[$name]=@{exit_code=$process.ExitCode;expected_success=$success}
 if(($process.ExitCode -eq 0) -ne $success){throw "Unexpected installer outcome: $name exit=$($process.ExitCode)"}
 if(-not $success -and (Test-Path "$install/foldvia-client.exe")){throw 'Rejected update still installed files'}
}
try {
 # A successful previous run leaves its acknowledgement beside the fixture.
 if(Test-Path -LiteralPath $flag -PathType Leaf){Remove-Item -LiteralPath $flag}
 if(-not $StartupCleanupOnly) {
 RunCase 'missing-ack' @((InnoPath 'UPDATEFLAG' $flag)) $false
 RunCase 'wrong-flag-path' @((InnoPath 'UPDATEFLAG' (Join-Path $out 'uac-ready.flag')),'/UPDATEACK=abc123') $false
 New-Item -ItemType Directory -Force $flag|Out-Null
 RunCase 'unwritable-ack' @((InnoPath 'UPDATEFLAG' $flag),'/UPDATEACK=abc123') $false
 Remove-Item -LiteralPath $flag
 $mutex=[System.Threading.Mutex]::new($false,'Local\Foldvia.Client')
 try {
  RunCase 'client-still-running' @((InnoPath 'UPDATEFLAG' $flag),'/UPDATEACK=abc123') $false
 } finally {$mutex.Dispose()}
 if((Get-Content $flag -Raw) -ne 'abc123'){throw 'Missing exact attempt acknowledgement'}
 }
 RunCase 'normal-install' @() $true
 $shell=New-Object -ComObject WScript.Shell
 foreach($path in $shortcutFiles){
  if(-not (Test-Path -LiteralPath $path -PathType Leaf)){throw 'Private shortcut was not installed'}
  if($shell.CreateShortcut($path).TargetPath -ine "$install\foldvia-client.exe"){throw 'Private shortcut points outside its own install'}
 }
 $originalHash=(Get-FileHash $sourceExe).Hash
 if((Get-FileHash "$install/foldvia-client.exe").Hash -ne $originalHash){throw 'Installed binary mismatch'}
 $profile=Join-Path $out 'isolated-profile'
 New-Item -ItemType Directory -Force $profile|Out-Null
 Set-Content "$profile/settings-sentinel.json" 'owned-profile-preservation'
 $savedHash=(Get-FileHash "$profile/settings-sentinel.json").Hash
 if(-not $StartupCleanupOnly) {
 RunCase 'acknowledged-repair' @((InnoPath 'UPDATEFLAG' $flag),'/UPDATEACK=def456') $true
 if((Get-Content $flag -Raw) -ne 'def456'){throw 'Old acknowledgement reused'}
 if((Get-FileHash "$profile/settings-sentinel.json").Hash -ne $savedHash){throw 'External profile changed'}
 }
 $results['installed-file-version']=(Get-Item "$install/foldvia-client.exe").VersionInfo.ProductVersion
 if($results['installed-file-version'] -ne $version){throw 'Installed metadata differs from workspace version'}
 # Exercise only a private Run-equivalent key. The uninstaller must not
 # remove another installation's value, then must remove its exact command.
 New-Item -Path $startupRegistry -Force|Out-Null
 New-ItemProperty -Path $startupRegistry -Name Foldvia -Value '"C:\other-foldvia\foldvia-client.exe" --background' -PropertyType String -Force|Out-Null
 $uninstall=Join-Path $install 'unins000.exe'
 $p=Start-Process $uninstall -ArgumentList @('/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART') -WindowStyle Hidden -Wait -PassThru
 if($p.ExitCode -ne 0 -or (Get-ItemPropertyValue $startupRegistry Foldvia) -ne '"C:\other-foldvia\foldvia-client.exe" --background'){throw 'Uninstall removed a different startup registration'}
 RunCase 'startup-reinstall' @() $true
 New-ItemProperty -Path $startupRegistry -Name Foldvia -Value ('"'+$install+'\foldvia-client.exe" --background') -PropertyType String -Force|Out-Null
 $p=Start-Process $uninstall -ArgumentList @('/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART') -WindowStyle Hidden -Wait -PassThru
 if($p.ExitCode -ne 0 -or $null -ne (Get-ItemProperty $startupRegistry -Name Foldvia -ErrorAction SilentlyContinue)){throw 'Uninstall retained its own startup registration'}
 $results['startup-cleanup']='different value preserved; exact value removed'
 foreach($path in $shortcutFiles){if(Test-Path -LiteralPath $path){throw 'Private shortcut survived uninstall'}}
 foreach($path in $existingShortcuts.Keys){
  $after=if(Test-Path -LiteralPath $path){(Get-FileHash -LiteralPath $path).Hash}else{$null}
  if($after -ne $existingShortcuts[$path]){throw 'Existing Foldvia shortcut was changed'}
 }
 $results['shortcut-isolation']='private desktop/start-menu links created and removed; existing user/common links unchanged'

 $results|ConvertTo-Json -Depth 5|Set-Content "$out/installer-results.json"
 'INSTALLER CASES PASS'
} finally {
 if(Test-Path -LiteralPath $startupRegistry){Remove-Item -LiteralPath $startupRegistry}
 $uninstall=Join-Path $install 'unins000.exe'
 if([IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($install)) -ne $out){throw 'Unexpected fixture uninstall directory'}
 if(Test-Path $uninstall){$p=Start-Process $uninstall -ArgumentList @('/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART',(InnoPath 'LOG' (Join-Path $out 'uninstall.log'))) -WindowStyle Hidden -PassThru -Wait;if($p.ExitCode -ne 0){throw 'Owned uninstall failed'}}
}
