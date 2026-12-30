# Signing and notarization

## Effect of unsigned builds

- Windows SmartScreen: "Windows protected your PC". Signed certificate + reputation removes the warning.
- macOS Gatekeeper: any downloaded software must be Developer ID-signed and notarized, else "cannot be opened because the developer cannot be verified".

## Windows

### Requirements

1. Code signing certificate (OV or EV from a CA: DigiCert, Certum, GlobalSign, …).
   - CA/Browser Forum rule (since June 2023): new code-signing keys must be on FIPS 140-2/3 hardware — USB token (UltraEID, eWON) or cloud HSM (Azure Key Vault, DigiCert Trusted Cloud). Plain `.pfx` no longer issued for new certificates.
   - EV: USB token, fast SmartScreen reputation. OV: reputation accumulates more slowly.
   - Token-free: **Azure Trusted Signing** — cloud signing (subscription, `azure-trusted-signing-cli` or signtool plugin).
2. `signtool.exe` — Windows SDK component (VS Build Tools, Windows SDK component selected). Script searches PATH, then `vswhere`.
3. Timestamp server (free): `http://timestamp.digicert.com`, `https://timestamp.certum.pl`, `http://timestamp.sectigo.com`.

### Build and sign

```powershell
# Build only (native msvc target, Windows host)
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1

# Build + sign (best matching certificate from the store)
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1 -Sign

# Specific certificate
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1 -Sign -Thumbprint "ABCD1234..."
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1 -Sign -Subject "TinyDict OÜ"
```

Script: `cargo tauri build` on a Windows host (msvc, NSIS + MSI), artifacts to `dist/`, exe files signed with signtool (SHA256 + timestamp), then `signtool verify /pa`. Uninstaller is included in the signed installer — no separate signing needed.

### CI

`tauri.conf.json → bundle.windows.sign_command`: command with `%1` placeholder (path to the binary); bundler invokes it per file at build time. Works with signtool (token on runner) or Azure Trusted Signing CLI. Not currently set in `tauri.conf.json`. On Linux hosts signing is skipped (cross-build stays unsigned).

## macOS

### Requirements

1. Apple Developer Program ($99/year) → **"Developer ID Application"** certificate + private key in the keychain (for CI: export/import a `.p12`).
2. Xcode Command Line Tools — `codesign`, `xcrun notarytool`, `stapler` (`xcode-select --install`).
3. Notarization credentials (one of):
   - Apple ID + **app-specific password** (appleid.apple.com → "App-Specific Passwords") + team ID.
   - App Store Connect **API key** — Key ID + Issuer ID + `.p8` file (downloadable once). Preferred for CI.
4. Notarization is mandatory: Apple issues a ticket, `stapler` staples it — otherwise Gatekeeper blocks even a signed build.

### Quarantine

`com.apple.quarantine` is not a build defect: macOS marks every internet-downloaded file with it, then Gatekeeper checks the signature. No flag in `tauri.conf.json`, `codesign`, or packaging prevents the mark. Distribution path: **Developer ID signature → notarization → stapled ticket**, shipped as `.dmg` (not a zip of an unsigned `.app` cross-built on Linux — that stays blocked).

Per-machine workarounds (`sudo spctl --master-disable`, `xattr -dr com.apple.quarantine …`): weaken the system, Apple may re-enable, do not scale. Test builds only.

### Local build (no signing)

`scripts/build-local-macos.sh` installs the toolchain, fetches models, builds `.app` on the user's own Mac. Locally produced binary gets no `com.apple.quarantine`, so Gatekeeper opens it unsigned. Ship the script with the source tree (or source tarball) — it is not a standalone installer.

### Build, sign, notarize

```sh
./scripts/build-macos.sh                       # build only (unsigned)
UNIVERSAL=0 ./scripts/build-macos.sh           # x86_64 + aarch64 separately

SIGN=1 ./scripts/build-macos.sh                # + signing (identity from keychain)
IDENTITY="Developer ID Application: Your Name (TEAMID)" SIGN=1 ./scripts/build-macos.sh

# + notarization (tauri bundler does it when credentials are in the env):
APPLE_ID=you@mail.com APPLE_PASSWORD=abcd-efgh-ijkl-mnop APPLE_TEAM_ID=TEAMID SIGN=1 ./scripts/build-macos.sh
# or App Store Connect API key (APPLE_API_KEY = Key ID, APPLE_API_KEY_PATH = .p8):
APPLE_API_KEY=XXXXXXXXXX APPLE_API_ISSUER=xxxxxxxx-xxxx-... \
  APPLE_API_KEY_PATH=/path/AuthKey_XXXXXXXXXX.p8 SIGN=1 ./scripts/build-macos.sh
```

On a macOS host the tauri bundler signs `.app`/`.dmg` itself (`APPLE_SIGNING_IDENTITY` env / keychain; `bundle.macos.signingIdentity` is `null` in `tauri.conf.json`; `hardenedRuntime` is on) and notarizes + staples when credentials are present. Script validates the credential set up front and verifies the result (`codesign --verify --deep --strict`, `spctl -a -vv`, `stapler validate`).

### CI (`.github/workflows/release-macos.yml`)

Imports the certificate into a throwaway keychain; builds signed + notarized dmgs when these secrets are set, otherwise builds unsigned:

| Secret | Contents |
|---|---|
| `APPLE_CERTIFICATE` | base64-encoded `.p12` (Developer ID Application + key) |
| `APPLE_CERTIFICATE_PASSWORD` | `.p12` password |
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

## Unsigned

- Windows: SmartScreen warning → "More info" → "Run anyway". No reputation accumulation.
- macOS: Gatekeeper blocks `.app`/`.dmg`. Workarounds: right-click → "Open", or `xattr -dr com.apple.quarantine`.

## Cost

- Windows OV: ~$70–200/year (CA-dependent). EV: higher, requires USB token. Azure Trusted Signing: from ~$7/month.
- Apple Developer Program: $99/year.
