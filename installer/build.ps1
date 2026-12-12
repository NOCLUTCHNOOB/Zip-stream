# Builds the Windows setup wizard. Run from the repository root after
# `cargo build --release -p zs-cli --locked --features rar` and, in app/,
# `cargo build --release --locked --features rar` (see installer/vcpkg-libarchive.ps1 for libarchive).
param([Parameter(Mandatory = $true)][string]$Version)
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

& $iscc "/DMyAppVersion=$Version" "/DMyAppNumeric=$numeric" 'installer\zipstream.iss'
if ($LASTEXITCODE -ne 0) { throw "ISCC failed with exit code $LASTEXITCODE" }
Get-ChildItem installer\Output
