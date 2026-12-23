# Proves the signing steps work, with a throwaway self-signed certificate: the programs, the
# setup wizard and the uninstaller must all carry a signature made with it. (A self-signed
# certificate is not trusted, so Windows calls the result "UnknownError"; what matters here
# is that the signature is there and comes from this certificate.) Run after the programs are
# built, from the repository root.
param([Parameter(Mandatory = $true)][string]$Version)
$ErrorActionPreference = 'Stop'

$cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject 'CN=ZipStream signing test' -CertStoreLocation Cert:\CurrentUser\My
$pass = [guid]::NewGuid().ToString('N')
$pfx = Join-Path $env:RUNNER_TEMP 'signing-test.pfx'
Export-PfxCertificate -Cert $cert -FilePath $pfx -Password (ConvertTo-SecureString $pass -AsPlainText -Force) | Out-Null

$env:ZS_SIGN_PFX = $pfx
$env:ZS_SIGN_PFX_PASSWORD = $pass
$env:ZS_SIGN_TIMESTAMP = ''   # no network needed for the test

./installer/build.ps1 -Version $Version -Sign

function Assert-Signed([string]$path) {
    $sig = Get-AuthenticodeSignature $path
    if (-not $sig.SignerCertificate -or $sig.SignerCertificate.Thumbprint -ne $cert.Thumbprint) {
        throw "$path is not signed with the test certificate (status $($sig.Status))"
    }
    Write-Host "signed: $path"
}
Assert-Signed (Resolve-Path 'target\release\zipstream.exe').Path
Assert-Signed (Resolve-Path 'app\target\release\ZipStreamApp.exe').Path
$setup = (Resolve-Path "installer\Output\ZipStream-Setup-$Version.exe").Path
Assert-Signed $setup

# The installed programs and the uninstaller are signed too.
$dir = Join-Path $env:RUNNER_TEMP 'ZipStreamSignedInstall'
if (Test-Path $dir) { Remove-Item $dir -Recurse -Force }
$p = Start-Process $setup -ArgumentList "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CURRENTUSER /DIR=`"$dir`" /LOG=`"$env:RUNNER_TEMP\signed-setup.log`"" -Wait -PassThru
if ($p.ExitCode -ne 0) { Get-Content "$env:RUNNER_TEMP\signed-setup.log" -Tail 40; throw "signed setup exit code $($p.ExitCode)" }
foreach ($f in 'zipstream.exe', 'ZipStreamApp.exe', 'unins000.exe') { Assert-Signed (Join-Path $dir $f) }
$p = Start-Process (Join-Path $dir 'unins000.exe') -ArgumentList '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART' -Wait -PassThru
if ($p.ExitCode -ne 0) { throw "uninstall exit code $($p.ExitCode)" }

# Without a certificate configured, signing must fail loudly, never produce an unsigned file.
Remove-Item env:ZS_SIGN_PFX
$failed = $false
try { & (Resolve-Path 'installer\sign.ps1').Path (Resolve-Path 'target\release\zipstream.exe').Path } catch { $failed = $true }
if (-not $failed) { throw 'sign.ps1 succeeded without a certificate' }
Write-Host 'signing OK'
