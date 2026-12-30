# Signing and Notarization

What is needed to sign binaries on Windows and macOS, and how to use the
ready-made build scripts.

## Why

- **Windows SmartScreen**: an unsigned exe → "Windows protected your PC".
  A signed certificate + accumulated reputation removes the warning.
- **macOS Gatekeeper**: on modern macOS any downloaded software must be
  signed with a Developer ID **and** notarized by Apple; otherwise — "cannot be opened
  because the developer cannot be verified". Notarization is mandatory.

---

## Windows

### What you need

1. **Code signing certificate** (OV or EV from a CA: DigiCert, Certum,
   GlobalSign, …).
   - ⚠️ CA/Browser Forum rule (since June 2023): the key of a new code
     certificate must reside on a FIPS 140-2/3 hardware token —
     a **USB token** (UltraEID, eWON) or a **cloud HSM** (Azure Key Vault,
     DigiCert Trusted Cloud). A plain `.pfx` is no longer
     issued for new certificates.
   - EV — USB token + fast SmartScreen reputation; OV — reputation
     accumulates more slowly.
   - Token-free alternative: **Azure Trusted Signing** — a cloud signing
     service (subscription, `azure-trusted-signing-cli` CLI or a
     signtool plugin).
2. **signtool.exe** — a Windows SDK component (installed with VS Build Tools when
   the Windows SDK component is selected). The script looks for it in PATH and via
   `vswhere`.
3. **Timestamp server** (free): `http://timestamp.digicert.com`,
   `https://timestamp.certum.pl`, `http://timestamp.sectigo.com`.

### Build + signing (script)

```powershell
# build only (native msvc target on a Windows host)
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1

# build + signing (the most suitable certificate from the store)
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1 -Sign

# a specific certificate
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1 -Sign -Thumbprint "ABCD1234..."
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1 -Sign -Subject "TinyDict OÜ"
```

The script: runs `cargo tauri build` (on a Windows host — msvc, NSIS +
MSI bundles), puts the artifacts in `dist/`, signs the exe files with signtool
(SHA256 + timestamp) and runs `signtool verify /pa`. The uninstaller is included in
the signed installer — it does not need to be signed separately.

### CI option

`tauri.conf.json → bundle.windows.sign_command` — a command with the `%1`
placeholder (path to the binary); the bundler invokes it for each file at build
time. Works with signtool using a token on the runner or with the Azure Trusted Signing CLI.
On Linux hosts signing is skipped (the cross-build remains unsigned).

---

## macOS

### What you need

1. **Apple Developer Program** — $99/year → a
   **"Developer ID Application"** certificate with its private key in the keychain
   (for CI — export/import a `.p12`).
2. **Xcode Command Line Tools** — `codesign`, `xcrun notarytool`, `stapler`
   (`xcode-select --install`).
3. **Notarization credentials** (any of the following):
   - Apple ID + **app-specific password** (created at appleid.apple.com →
     "App-Specific Passwords") + team ID;
   - App Store Connect **API key** — Key ID + Issuer ID + the `.p8` file
     (downloadable once) — more convenient for CI.
4. Notarization is mandatory: Apple issues a ticket, and `stapler` staples it to
   the file — otherwise Gatekeeper will not let it through even after signing.

### Why quarantine cannot be "removed" from the build

`com.apple.quarantine` is not a build defect: macOS marks every file that
arrives from the internet (browser, GitHub, …) with it, and Gatekeeper then
checks the signature. There is no flag in `tauri.conf.json`, `codesign` or the
packaging that prevents that mark. The only way for a normal user to open the
app without touching quarantine is the chain above: **Developer ID signature →
notarization → stapled ticket**, distributed as a `.dmg` (not a zip of an
unsigned `.app` cross-built on Linux — that stays blocked forever).

Disabling quarantine/Gatekeeper on the user's machine
(`sudo spctl --master-disable`, `xattr -dr com.apple.quarantine …`) is a
per-machine workaround, not a fix for distribution: it weakens the system,
Apple may re-enable it, and telling users to do it does not scale. Use it only
for your own test builds.

### Free alternative: build on the target Mac

`scripts/build-local-macos.sh` installs the toolchain, fetches the models and
compiles the `.app` on the user's own Mac. Because the binary is produced
locally, macOS does not mark it with `com.apple.quarantine` and Gatekeeper
lets it open without any signature. The script must be shipped with the
source tree (or a source tarball) — it is not a standalone installer, and
obfuscating the sources would defeat the purpose. For prebuilt binaries
distributed to many users, Developer ID + notarization above is still the
only clean path.

### Build + signing + notarization (script)

```sh
./scripts/build-macos.sh                       # build only (unsigned)
UNIVERSAL=0 ./scripts/build-macos.sh           # x86_64 + aarch64 separately

SIGN=1 ./scripts/build-macos.sh                # + signing (identity from the keychain)
IDENTITY="Developer ID Application: Your Name (TEAMID)" SIGN=1 ./scripts/build-macos.sh

# + notarization (the tauri bundler does it itself when credentials are in the env):
APPLE_ID=you@mail.com APPLE_PASSWORD=abcd-efgh-ijkl-mnop APPLE_TEAM_ID=TEAMID SIGN=1 ./scripts/build-macos.sh
# or an App Store Connect API key (APPLE_API_KEY is the Key ID, the .p8 is APPLE_API_KEY_PATH):
APPLE_API_KEY=XXXXXXXXXX APPLE_API_ISSUER=xxxxxxxx-xxxx-... \
  APPLE_API_KEY_PATH=/path/AuthKey_XXXXXXXXXX.p8 SIGN=1 ./scripts/build-macos.sh
```

On a macOS host the tauri bundler signs `.app`/`.dmg` on its own
(`APPLE_SIGNING_IDENTITY` env / keychain; `bundle.macos.signingIdentity` is
left `null` in `tauri.conf.json`, `hardenedRuntime` is on) and, upon finding
notarization credentials in the environment, notarizes and staples. The script
validates the credential set up front and verifies the result
(`codesign --verify --deep --strict`, `spctl -a -vv`, `stapler validate`).

### CI (`.github/workflows/release-macos.yml`)

The macOS release workflow imports the certificate into a throwaway keychain
and builds signed + notarized dmgs when these repository secrets are set
(otherwise it keeps building unsigned):

| Secret | Contents |
|---|---|
| `APPLE_CERTIFICATE` | base64-encoded `.p12` (Developer ID Application + key) |
| `APPLE_CERTIFICATE_PASSWORD` | password for the `.p12` |
| `APPLE_SIGNING_IDENTITY` | e.g. `Developer ID Application: Your Name (TEAMID)` |
| `APPLE_API_ISSUER` | Issuer UUID from App Store Connect → Integrations |
| `APPLE_API_KEY` | Key ID |
| `APPLE_API_KEY_CONTENTS` | contents of the `.p8` file |
| `KEYCHAIN_PASSWORD` | any throwaway string for the runner keychain |

### Manual verification

```sh
codesign --verify --deep --strict TinyDict.app
spctl -a -vv TinyDict.app
xcrun stapler validate TinyDict_0.1.0_universal.dmg
```

---

## What happens without signing

- **Windows**: SmartScreen warning "Windows protected your PC" →
  "More info" → "Run anyway". Reputation does not accumulate.
- **macOS**: Gatekeeper blocks `.app`/`.dmg` ("developer cannot be
  verified"); workaround — right-click → "Open" or `xattr -dr com.apple.quarantine`.

## Cost ballpark

- Windows OV certificate: ~$70–200/year (depends on the CA); EV — more expensive, requires
  a USB token; Azure Trusted Signing — from ~$7/month.
- Apple Developer Program: $99/year.