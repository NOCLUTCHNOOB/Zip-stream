# Installs libarchive for the Windows build, as static libraries, so that RAR support is part of
# the program and nothing has to be installed next to it. Used by CI and by the release build.
# Only the core of libarchive is needed: RAR is the one format ZipStream hands to it.
$ErrorActionPreference = 'Stop'

$root = $env:VCPKG_INSTALLATION_ROOT
if (-not $root) { $root = 'C:\vcpkg' }
$vcpkg = Join-Path $root 'vcpkg.exe'
if (-not (Test-Path $vcpkg)) { throw "vcpkg not found at $vcpkg" }

# x64-windows-static-md: static libraries, the shared C runtime, which is what Rust uses.
& $vcpkg install 'libarchive[core]:x64-windows-static-md' --clean-after-build
if ($LASTEXITCODE -ne 0) { throw "vcpkg install failed with exit code $LASTEXITCODE" }

# libarchive and zlib are built into the program, so their licences travel with it (the
# installer ships whatever is in installer\third-party).
$share = Join-Path $root 'installed\x64-windows-static-md\share'
$dest = Join-Path $PSScriptRoot 'third-party'
New-Item -ItemType Directory -Force $dest | Out-Null
foreach ($port in 'libarchive', 'zlib') {
    $from = Join-Path $share "$port\copyright"
    if (-not (Test-Path $from)) { throw "no licence text for $port at $from" }
    Copy-Item $from (Join-Path $dest "$port-license.txt") -Force
}

# The `vcpkg` crate (used by compress-tools) looks here.
"VCPKG_ROOT=$root" | Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8
& $vcpkg list libarchive
