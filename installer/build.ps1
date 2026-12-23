# Builds the Windows setup wizard. Run from the repository root after
# `cargo build --release -p zs-cli --locked --features rar` and, in app/,
# `cargo build --release --locked --features rar` (see installer/vcpkg-libarchive.ps1 for libarchive).
#
# With -Sign the programs, the setup wizard and the uninstaller are signed (see sign.ps1 for the
# environment it reads, and docs/SIGNING.md).
param([Parameter(Mandatory = $true)][string]$Version, [switch]$Sign)
$ErrorActionPreference = 'Stop'

$iscc = Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'
if (-not (Test-Path $iscc)) {
    choco install innosetup --no-progress -y
    if ($LASTEXITCODE -ne 0) { throw 'could not install Inno Setup' }
}
foreach ($exe in 'target\release\zipstream.exe', 'app\target\release\ZipStreamApp.exe') {
    if (-not (Test-Path $exe)) { throw "build the release binaries first: missing $exe" }
}

# The file-properties version must be numeric a.b.c.d; take the digits of the version.
$nums = @(([regex]::Match($Version, '^\d+(\.\d+){0,3}').Value -split '\.') | ForEach-Object { [int]$_ })
while ($nums.Count -lt 4) { $nums += 0 }
$numeric = ($nums | Select-Object -First 4) -join '.'

$signArgs = @()
if ($Sign) {
    $script = (Resolve-Path 'installer\sign.ps1').Path
    # Signed before they are packed, so the installed programs carry the signature.
    foreach ($exe in 'target\release\zipstream.exe', 'app\target\release\ZipStreamApp.exe') {
        & $script (Resolve-Path $exe).Path
    }
    # Inno Setup signs the setup wizard and the uninstaller with this command ($f is the file).
    $signArgs = "/Ssign=powershell -NoProfile -ExecutionPolicy Bypass -File $script `$f", '/DSigning'
}

& $iscc "/DMyAppVersion=$Version" "/DMyAppNumeric=$numeric" @signArgs 'installer\zipstream.iss'
if ($LASTEXITCODE -ne 0) { throw "ISCC failed with exit code $LASTEXITCODE" }
Get-ChildItem installer\Output
