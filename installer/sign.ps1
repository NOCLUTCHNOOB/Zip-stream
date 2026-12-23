# Signs one file with the certificate named in the environment. Called by build.ps1 for the
# programs and by Inno Setup (through its SignTool setting) for the setup wizard and the
# uninstaller. The password only ever travels in the environment, never on a command line.
#   ZS_SIGN_PFX            path of the .pfx file
#   ZS_SIGN_PFX_PASSWORD   its password
#   ZS_SIGN_TIMESTAMP      timestamp server URL; empty means no timestamp (tests only)
param([Parameter(Mandatory = $true)][string]$File)
$ErrorActionPreference = 'Stop'

foreach ($name in 'ZS_SIGN_PFX', 'ZS_SIGN_PFX_PASSWORD') {
    if (-not (Get-Item "env:$name" -ErrorAction SilentlyContinue)) { throw "$name is not set" }
}
if (-not (Test-Path $env:ZS_SIGN_PFX)) { throw "no certificate file at $env:ZS_SIGN_PFX" }

$signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin" -Recurse -Filter signtool.exe -ErrorAction SilentlyContinue |
    Where-Object { $_.FullName -match '\\x64\\' } | Sort-Object FullName -Descending | Select-Object -First 1
if (-not $signtool) { throw 'signtool.exe (Windows SDK) not found' }

$stamp = @()
if ($env:ZS_SIGN_TIMESTAMP) { $stamp = '/tr', $env:ZS_SIGN_TIMESTAMP, '/td', 'sha256' }
& $signtool.FullName sign /f $env:ZS_SIGN_PFX /p $env:ZS_SIGN_PFX_PASSWORD /fd sha256 @stamp $File
if ($LASTEXITCODE -ne 0) { throw "signtool failed with exit code $LASTEXITCODE for $File" }
