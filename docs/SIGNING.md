# Signing the Windows download

**Status: the build can sign everything, but nobody has bought or applied for a certificate, so
the downloads are unsigned.** Windows therefore shows "Windows protected your PC" (SmartScreen)
when someone runs the setup wizard, and "Unknown publisher" in the install dialog.

Signing needs an identity that only the owner of the project can get. This file says what is
ready, what the owner has to do, and what signing will and will not change.

## What is ready

- `installer/sign.ps1` signs one file with `signtool`, reading the certificate from the
  environment (`ZS_SIGN_PFX`, `ZS_SIGN_PFX_PASSWORD`, `ZS_SIGN_TIMESTAMP`). Nothing secret is
  ever put on a command line.
- `installer/build.ps1 -Sign` signs `zipstream.exe` and `ZipStreamApp.exe` before they are
  packed, and has Inno Setup sign the setup wizard and the uninstaller (`SignedUninstaller`).
- `.github/workflows/release.yml` signs when the repository has the secrets
  `WINDOWS_SIGN_PFX_BASE64` and `WINDOWS_SIGN_PFX_PASSWORD`, and builds unsigned (as now) when it
  does not.
- CI runs `installer/test-signing.ps1` on every push: it makes a throwaway self-signed
  certificate and checks that the programs, the setup wizard, the installed programs and the
  uninstaller all carry a signature from it. That proves the plumbing; it says nothing about
  trust, because a self-signed certificate is trusted by nobody.

## The catch: most certificates no longer come as a file

Since June 2023 certificate authorities issue code-signing certificates only with the private
key in a hardware token or a cloud signing service; the key cannot be exported as a `.pfx`
(DigiCert and SSL.com both say so on their sites). The secrets above only fit a certificate that
still exists as a `.pfx` file (one issued before then, or one from a private authority).

For everything else, `installer/sign.ps1` is the only file to change: it receives one file path
and must sign that file or fail. Replace its `signtool` call with the command of the service you
use, add that service's credentials as repository secrets, and pass them in the "Build the setup
wizard" step of the release workflow. `test-signing.ps1` signs through `sign.ps1` as well, so it
needs a matching change (or a skip) at that point.

## Ways to get a signature (checked December 2026, from the providers' own pages)

| Way | Cost | What it takes |
|---|---|---|
| **SignPath Foundation** | Free for open-source projects | An application, which they review (public repository, an open-source licence, a build that runs on GitHub Actions). Signing then runs through their service, so `sign.ps1` changes as described above. See their site for the current rules. |
| **Azure Artifact Signing** (formerly Trusted Signing) | About $10 a month (Basic) | A paid Azure subscription and identity validation. Microsoft lists public-trust availability for organizations in the USA, Canada, the EU and the UK; the page I could read cut off the list for individual developers, and India is not in the part I saw. Check eligibility before spending time on it. |
| **A certificate authority** (DigiCert, Sectigo, SSL.com and others) | About $150 to $500 a year for OV | Identity checks, then a hardware token or the authority's cloud signing. |
| **Microsoft Store** | Free signing of MSIX packages | A different package format and a Store account; not what this installer is. |

## What signing will and will not change

- It replaces "Unknown publisher" with your verified name.
- It does **not** remove the SmartScreen warning at once. SmartScreen also judges reputation,
  and a new certificate or a new program starts with none; Microsoft says warnings continue
  until enough people have downloaded and run the file, which takes weeks. Azure Artifact
  Signing and EV certificates are described as starting with better reputation, but nobody
  promises zero warnings.
- Antivirus programs that flag unsigned installers by habit usually stop.

## The Linux and macOS downloads

They are not signed or notarized. On Apple silicon the Rust linker already adds the ad-hoc
signature the system needs to run the program, but a browser-downloaded tarball may still carry
Gatekeeper's quarantine flag; `xattr -d com.apple.quarantine zipstream` clears it. Notarizing
needs an Apple Developer account (about $99 a year) and is not prepared.
