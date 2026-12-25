# Installs the built setup silently, checks the result, uninstalls, and checks it is all gone.
param([Parameter(Mandatory = $true)][string]$Version)
$ErrorActionPreference = 'Stop'

$setup = (Resolve-Path "installer\Output\ZipStream-Setup-$Version.exe").Path
$dir = Join-Path $env:RUNNER_TEMP 'ZipStreamInstallTest'
if (Test-Path $dir) { Remove-Item $dir -Recurse -Force }

function Get-UserPath { (Get-ItemProperty -Path 'HKCU:\Environment' -Name Path -ErrorAction SilentlyContinue).Path }

Write-Host "== install"
$p = Start-Process $setup -ArgumentList "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CURRENTUSER /DIR=`"$dir`" /TASKS=addtopath,startmenu /LOG=`"$env:RUNNER_TEMP\setup.log`"" -Wait -PassThru
if ($p.ExitCode -ne 0) { Get-Content "$env:RUNNER_TEMP\setup.log" -Tail 40; throw "setup exit code $($p.ExitCode)" }

foreach ($f in 'zipstream.exe', 'ZipStreamApp.exe', 'README.md', 'CHANGELOG.md', 'LICENSE-APACHE', 'LICENSE-MIT', 'unins000.exe', 'licenses\libarchive-license.txt', 'licenses\zlib-license.txt') {
    if (-not (Test-Path (Join-Path $dir $f))) { throw "missing after install: $f" }
}
$v = & (Join-Path $dir 'zipstream.exe') --version
Write-Host "installed binary says: $v"
if ($v -notmatch '^zipstream \d+\.\d+\.\d+') { throw "unexpected --version output: '$v'" }
Write-Host "== RAR support is built in"
$rar = (Resolve-Path (Join-Path $PSScriptRoot '..\tests\fixtures\rar5_tree.rar')).Path
$rarOut = Join-Path $env:RUNNER_TEMP 'rar-out'
if (Test-Path $rarOut) { Remove-Item $rarOut -Recurse -Force }
$log = & (Join-Path $dir 'zipstream.exe') extract $rar $rarOut 2>&1
if ($LASTEXITCODE -ne 0) { throw "extracting a RAR archive failed with exit code ${LASTEXITCODE}: $log" }
$leaf = (Get-Content (Join-Path $rarOut 'tree\branch1\leaf') -Raw).Trim()
if ($leaf -ne 'Hello World') { throw "unexpected content from the RAR archive: '$leaf'" }
if ((Get-UserPath) -notlike "*$dir*") { throw 'install folder is not on the user PATH' }
$shortcut = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\ZipStream\ZipStream terminal.lnk'
if (-not (Test-Path $shortcut)) { throw 'Start Menu shortcut missing' }
$appShortcut = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\ZipStream\ZipStream.lnk'
if (-not (Test-Path $appShortcut)) { throw 'Start Menu shortcut for the app missing' }

# Pop-up notifications are shown under this name; Windows drops them if it is not registered.
$aumid = 'HKCU:\Software\Classes\AppUserModelId\io.github.noclutchnoob.zipstream'
if ((Get-ItemProperty -Path $aumid -Name DisplayName -ErrorAction SilentlyContinue).DisplayName -ne 'ZipStream') {
    throw 'notification name is not registered'
}
$conf = (Get-Content (Join-Path $PSScriptRoot '..\app\tauri.conf.json') -Raw | ConvertFrom-Json).identifier
if ($conf -ne 'io.github.noclutchnoob.zipstream') { throw "tauri.conf.json identifier is '$conf', the installer registers another name" }

Write-Host "== the window starts and stays up"
$app = Start-Process (Join-Path $dir 'ZipStreamApp.exe') -PassThru
Start-Sleep -Seconds 8
$app.Refresh()
if ($app.HasExited) { throw "ZipStreamApp.exe exited on its own with code $($app.ExitCode)" }
Write-Host "window title: '$($app.MainWindowTitle)'"
Stop-Process -Id $app.Id -Force
Start-Sleep -Seconds 3

Write-Host "== upgrade over the existing install (same AppId)"
$p = Start-Process $setup -ArgumentList "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CURRENTUSER /DIR=`"$dir`" /TASKS=addtopath /LOG=`"$env:RUNNER_TEMP\setup2.log`"" -Wait -PassThru
if ($p.ExitCode -ne 0) { throw "second setup exit code $($p.ExitCode)" }
$count = ([regex]::Matches((Get-UserPath), [regex]::Escape($dir))).Count
if ($count -ne 1) { throw "PATH has the install folder $count times after upgrade" }

Write-Host "== uninstall"
$p = Start-Process (Join-Path $dir 'unins000.exe') -ArgumentList '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART' -Wait -PassThru
if ($p.ExitCode -ne 0) { throw "uninstall exit code $($p.ExitCode)" }
Start-Sleep -Seconds 3
foreach ($f in 'zipstream.exe', 'ZipStreamApp.exe') {
    if (Test-Path (Join-Path $dir $f)) { throw "$f still present after uninstall" }
}
if (Test-Path $appShortcut) { throw 'app shortcut not removed' }
if (Test-Path $aumid) { throw 'notification name not removed by uninstall' }
if ((Get-UserPath) -like "*$dir*") { throw 'PATH entry not removed by uninstall' }
if (Test-Path $shortcut) { throw 'Start Menu shortcut not removed' }
Write-Host 'installer OK'
