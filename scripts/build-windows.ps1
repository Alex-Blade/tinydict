#Requires -Version 5
<#
.SYNOPSIS
  Build TinyDict on a Windows host (native MSVC target) + optional signing.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1
  powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1 -Sign
  powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1 -Sign -Thumbprint "ABCD1234..."
  powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1 -Sign -Subject "TinyDict OU"

.NOTES
  Requires: Rust (msvc toolchain: rustup default stable-x86_64-pc-windows-msvc),
  Visual Studio Build Tools (linker), Windows SDK (signtool for -Sign).
  Signing requires a certificate in the store (USB token / Azure Key Vault /
  local store) - see SIGNING.md.
#>
param(
  [switch]$Sign,
  [string]$Thumbprint,
  [string]$Subject,
  [string]$TimestampUrl = "http://timestamp.digicert.com",
  [string]$OutDir
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path $PSScriptRoot -Parent
if (-not $OutDir) { $OutDir = Join-Path $RepoRoot "dist" }

function Need-Command($cmd, $hint) {
  if (-not (Get-Command $cmd -ErrorAction SilentlyContinue)) {
    Write-Error "Not found: $cmd. $hint"
  }
}

# ---------------------------------------------------------------- 0. toolchain
Need-Command cargo "Install Rust: https://rustup.rs (msvc target)"
Need-Command rustup "Install rustup: https://rustup.rs"

$hostTriple = (rustc -Vv | Select-String "^host:").ToString().Split(":")[1].Trim()
if ($hostTriple -notlike "*windows-msvc*") {
  Write-Warning "rustc host target is not msvc ($hostTriple). Recommended: rustup default stable-x86_64-pc-windows-msvc"
}

# ---------------------------------------------------------------- 1. build
Push-Location (Join-Path $RepoRoot "src-tauri")
try {
  cargo tauri build
  if ($LASTEXITCODE -ne 0) { throw "cargo tauri build exited with an error" }
}
finally {
  Pop-Location
}

$targetDir = Join-Path $RepoRoot "target\x86_64-pc-windows-msvc\release"
$bundleDir = Join-Path $targetDir "bundle"

# ---------------------------------------------------------------- 2. artifacts
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$artifacts = @()
$setup = Get-ChildItem -Path (Join-Path $bundleDir "nsis") -Filter "*setup.exe" -ErrorAction SilentlyContinue | Select-Object -First 1
$msi   = Get-ChildItem -Path (Join-Path $bundleDir "msi") -Filter "*.msi" -ErrorAction SilentlyContinue | Select-Object -First 1
$exe   = Join-Path $targetDir "tinydict.exe"
foreach ($f in @($setup, $msi)) {
  if ($f) {
    $dst = Join-Path $OutDir $f.Name
    Copy-Item $f.FullName $dst -Force
    $artifacts += $dst
  }
}
if (Test-Path $exe) {
  $verMatch = Select-String -Path (Join-Path $RepoRoot "Cargo.toml") -Pattern '^version\s*=\s*"([^"]+)"' |
    Select-Object -First 1
  $ver = if ($verMatch) { $verMatch.Matches[0].Groups[1].Value } else { "0.1.0" }
  $dst = Join-Path $OutDir "TinyDict_${ver}_x64.exe"
  Copy-Item $exe $dst -Force
  $artifacts += $dst
}

# ---------------------------------------------------------------- 3. signing
if ($Sign) {
  # signtool: PATH -> vswhere -> Windows SDK directories
  $signtool = (Get-Command signtool.exe -ErrorAction SilentlyContinue).Source
  if (-not $signtool) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    if (Test-Path $vswhere) {
      $vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.Windows10SDK -property installationPath 2>$null
      if ($vsPath) {
        $signtool = Get-ChildItem -Path (Join-Path $vsPath "Common7\IDE\CommonExtensions\Microsoft\Windows") -Recurse -Filter signtool.exe -ErrorAction SilentlyContinue |
          Where-Object { $_.FullName -like "*x64*" } | Select-Object -First 1 -ExpandProperty FullName
      }
    }
  }
  if (-not $signtool) {
    Write-Error "signtool.exe not found. Install Windows SDK (VS Build Tools component) or add signtool to PATH."
  }

  # certificate selection
  $certArgs = @()
  if ($Thumbprint) {
    $certArgs = @("/sha1", $Thumbprint)
  } elseif ($Subject) {
    $cert = Get-ChildItem Cert:\CurrentUser\My, Cert:\LocalMachine\My -ErrorAction SilentlyContinue |
      Where-Object { $_.Subject -like "*$Subject*" -and $_.HasPrivateKey } |
      Select-Object -First 1
    if (-not $cert) { Write-Error "Certificate with subject '*$Subject*' not found in the CurrentUser\My and LocalMachine\My stores." }
    $certArgs = @("/sha1", $cert.Thumbprint)
    Write-Host "Certificate: $($cert.Subject) ($($cert.Thumbprint))"
  } else {
    $certArgs = @("/a")  # the best match from the store
  }

  $signBase = @("sign", "/v", "/fd", "SHA256", "/td", "SHA256")
  if ($TimestampUrl) { $signBase += @("/tr", $TimestampUrl) }

  foreach ($f in $artifacts) {
    if ($f -notlike "*.exe") { continue }  # sign exe files (installer + binary)
    Write-Host "Signing: $f"
    & $signtool @signBase $certArgs $f
    if ($LASTEXITCODE -ne 0) { throw "Signing failed: $f" }
    & $signtool verify /pa /v $f | Out-Null
    if ($LASTEXITCODE -ne 0) { Write-Warning "verify /pa did not pass for $f (possibly missing root certificate - not necessarily an error)" }
  }
  Write-Host "Signing complete (the uninstaller is included in the signed installer)."
}

# ---------------------------------------------------------------- 4. summary
Write-Host ""
Write-Host "Artifacts in $OutDir:"
$artifacts | ForEach-Object { Write-Host "  $_" }
if (-not $Sign) {
  Write-Host "Without signing: SmartScreen will show a warning (see SIGNING.md)."
}
