# Builds the Windows setup wizard. Run from the repository root after
# `cargo build --release -p zs-cli --locked`.
param([Parameter(Mandatory = $true)][string]$Version)
$ErrorActionPreference = 'Stop'

$iscc = Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'
if (-not (Test-Path $iscc)) {
    choco install innosetup --no-progress -y
    if ($LASTEXITCODE -ne 0) { throw 'could not install Inno Setup' }
}
if (-not (Test-Path 'target\release\zipstream.exe')) { throw 'build the release binary first' }

& $iscc "/DMyAppVersion=$Version" 'installer\zipstream.iss'
if ($LASTEXITCODE -ne 0) { throw "ISCC failed with exit code $LASTEXITCODE" }
Get-ChildItem installer\Output
