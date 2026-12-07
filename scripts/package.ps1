<#
.SYNOPSIS
    Build the Windows x64 installer and portable ZIP; requires Inno Setup and cargo-about.
#>
#Requires -Version 7.0
[CmdletBinding()]
param(
    [string]$Iscc,
    [string]$CargoAbout,
    [switch]$SkipBuild,
    [switch]$StageOnly,
    [string]$SigningKeyFile,
    [switch]$RequireReleaseKey
)
$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot
$Pinned = Import-PowerShellDataFile (Join-Path $PSScriptRoot 'core-assets.psd1')

function Resolve-Tool([string]$Explicit, [string]$Name, [string[]]$Candidates) {
    if ($Explicit) { return (Resolve-Path -LiteralPath $Explicit).Path }
    $command = Get-Command $Name -ErrorAction SilentlyContinue
    if ($command) { return $command.Source }
    foreach ($candidate in $Candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            return (Resolve-Path -LiteralPath $candidate).Path
        }
    }
    throw "Missing $Name. Supply its path explicitly; see docs/packaging.md."
}

function Invoke-Checked([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Program failed ($LASTEXITCODE)" }
}

function Copy-Core([string]$Stage) {
    $shared = Get-Content -LiteralPath (Join-Path $Root 'crates/mirage-ipc/src/binary.rs') -Raw
    if (-not $shared.Contains($Pinned.MihomoExeSha256.ToLowerInvariant())) {
        throw 'Core pin differs from the application/service pin.'
    }
    $files = @(@{ Name = 'mihomo.exe'; Sha256 = $Pinned.MihomoExeSha256 }) + $Pinned.Geo
    foreach ($file in $files) {
        $source = Join-Path $Root "assets/core/$($file.Name)"
        if ((Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash -ne $file.Sha256) {
            throw "Invalid bundled asset: $($file.Name). Run scripts/fetch-core.ps1."
        }
        Copy-Item -LiteralPath $source -Destination (Join-Path $Stage 'core') -Force
    }
}

function Write-SlintNotices([string]$Stage) {
    $metadata = cargo metadata --locked --offline --filter-platform x86_64-pc-windows-msvc --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw 'License metadata failed' }
    $crates = $metadata.packages | Where-Object { $_.license -match 'LicenseRef-Slint-Royalty-free' }
    $lines = @('Slint 1.18.1 — Royalty-free License 2.0', 'Full text: Slint-Royalty-free-2.0.md', '')
    foreach ($crate in $crates | Sort-Object name) {
        $lines += "$($crate.name) $($crate.version) — $($crate.repository)"
    }
    $lines | Set-Content -LiteralPath "$Stage/licenses/Slint-components.txt" -Encoding utf8
}

function Write-PayloadHashes([string]$Stage) {
    $lines = Get-ChildItem -LiteralPath $Stage -File -Recurse | Sort-Object FullName | ForEach-Object {
        $relative = [IO.Path]::GetRelativePath($Stage, $_.FullName).Replace('\', '/')
        if ($relative -notin @('payload-sha256.txt', 'app.ico')) {
            '{0}  {1}' -f (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant(), $relative
        }
    }
    $lines | Set-Content -LiteralPath (Join-Path $Stage 'payload-sha256.txt') -Encoding utf8
}

function Initialize-LocalSigningKey([string]$Path) {
    if (Test-Path -LiteralPath $Path) { return }
    $folder = [IO.Path]::GetDirectoryName($Path)
    [IO.Directory]::CreateDirectory($folder) | Out-Null
    $temporary = Join-Path $folder ([IO.Path]::GetRandomFileName())
    $key = [Security.Cryptography.ECDsa]::Create([Security.Cryptography.ECCurve+NamedCurves]::nistP256)
    $der = $null
    try {
        $der = $key.ExportPkcs8PrivateKey()
        $protected = [Security.Cryptography.ProtectedData]::Protect(
            $der, $null, [Security.Cryptography.DataProtectionScope]::CurrentUser)
        [IO.File]::WriteAllBytes($temporary, $protected)
        # Publish once. Concurrent builds must both load the winning key.
        try { [IO.File]::Move($temporary, $Path) }
        catch [IO.IOException] { if (-not [IO.File]::Exists($Path)) { throw } }
    } finally {
        $key.Dispose()
        if ($der) { [Array]::Clear($der, 0, $der.Length) }
        [IO.File]::Delete($temporary)
    }
}

function Resolve-FileSigner([string]$Directory, [bool]$RequireReleaseKey) {
    $releaseKey = Join-Path $Directory 'tun-signing-key.dpapi'
    if (Test-Path -LiteralPath $releaseKey) {
        return @{ Path = $releaseKey; Local = $false }
    }
    if ($RequireReleaseKey) {
        throw "Release signing key missing: $releaseKey. Supply -SigningKeyFile or MIRAGE_TUN_SIGNING_KEY."
    }
    $localKey = Join-Path $Directory 'tun-local-signing-key.dpapi'
    Initialize-LocalSigningKey $localKey
    return @{ Path = $localKey; Local = $true }
}

function Open-UpdateSigningKey([string]$Encoded, [string]$KeyFile) {
    if ($KeyFile) {
        try {
            $der = [Security.Cryptography.ProtectedData]::Unprotect(
                [IO.File]::ReadAllBytes($KeyFile), $null, [Security.Cryptography.DataProtectionScope]::CurrentUser)
        } catch [Security.Cryptography.CryptographicException] {
            throw "Cannot decrypt $KeyFile. Use the Windows account and computer that protected this key."
        }
    } else {
        $der = [Convert]::FromBase64String($Encoded)
    }
    $key = [Security.Cryptography.ECDsa]::Create()
    try {
        $consumed = 0
        $key.ImportPkcs8PrivateKey($der, [ref]$consumed)
        $public = $key.ExportParameters($false)
        if ($consumed -ne $der.Length -or $public.Curve.Oid.Value -ne '1.2.840.10045.3.1.7') {
            throw 'The TUN signing key must be a P-256 PKCS#8 private key.'
        }
        $env:MIRAGE_TUN_PUBLIC_KEY = [Convert]::ToHexString([byte[]](@(4) + $public.Q.X + $public.Q.Y))
        return $key
    } catch {
        $key.Dispose()
        throw
    } finally {
        [Array]::Clear($der, 0, $der.Length)
    }
}

function Write-UpdateManifest([string]$Stage, [Security.Cryptography.ECDsa]$Key) {
    $helper = Join-Path $Stage 'mirage-svc.exe'
    $manifest = & $helper describe-update-bundle
    if ($LASTEXITCODE -ne 0 -or -not $manifest) { throw 'Could not describe TUN release files.' }
    $bytes = [Text.Encoding]::UTF8.GetBytes([string]$manifest)
    $signature = $Key.SignData($bytes, [Security.Cryptography.HashAlgorithmName]::SHA256,
        [Security.Cryptography.DSASignatureFormat]::IeeeP1363FixedFieldConcatenation)
    [IO.File]::WriteAllBytes((Join-Path $Stage 'tun-update.json'), $bytes)
    [IO.File]::WriteAllBytes((Join-Path $Stage 'tun-update.sig'), $signature)
    Invoke-Checked $helper @('verify-update-bundle')
}

function Initialize-Payload([string]$Stage, [string]$Release, [string]$CargoAbout, [Security.Cryptography.ECDsa]$Key) {
    New-Item -ItemType Directory -Force -Path $stage, "$stage/core", "$stage/licenses" | Out-Null
    foreach ($name in @('Mirage.exe', 'mirage-svc.exe')) {
        Copy-Item -LiteralPath (Join-Path $release $name) -Destination $stage -Force
    }
    $icon = Get-ChildItem -Path "$release/build/mirage-app-*/out/app.ico" | Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
    if (-not $icon) { throw 'Build-generated application icon missing.' }
    Copy-Item -LiteralPath $icon.FullName -Destination "$stage/app.ico" -Force
    Copy-Core $stage
    Write-UpdateManifest $stage $Key
    Copy-Item -Path 'packaging/licenses/*' -Destination "$stage/licenses" -Recurse -Force
    Copy-Item -LiteralPath 'LICENSE' -Destination "$stage/licenses/Mirage-MIT.txt" -Force
    Copy-Item -LiteralPath 'packaging/THIRD-PARTY-NOTICES.txt' -Destination $stage -Force
    Invoke-Checked $CargoAbout @('generate', '--workspace', '--locked', '--offline', '--fail', '--target', 'x86_64-pc-windows-msvc', '--config', 'packaging/about.toml', '--output-file', "$stage/licenses/rust-dependencies.html", 'packaging/licenses.hbs')
    $licenseList = Get-Content -LiteralPath "$stage/licenses/rust-dependencies.html" -Raw
    foreach ($crate in @('reqwest', 'rustls', 'tokio', 'serde', 'windows')) {
        if (-not $licenseList.Contains($crate)) { throw "Incomplete license report: $crate" }
    }
    Write-SlintNotices $stage
    Write-PayloadHashes $stage
    $required = @('Mirage-MIT.txt', 'Mihomo-GPL-3.0.txt', 'Slint-Royalty-free-2.0.md', 'CC-BY-SA-4.0.txt',
        'Lucide-LICENSE.txt', 'Inno-Setup.txt', 'geodata-notices.txt')
    foreach ($name in $required) {
        if ((Get-Item -LiteralPath "$stage/licenses/$name").Length -eq 0) {
            throw "Empty license text: $name"
        }
    }
}

function Write-ArtifactHash([string]$Path) {
    $hash = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    "$hash  $(Split-Path $Path -Leaf)" | Set-Content -LiteralPath "$Path.sha256" -Encoding ascii
}

function New-PortableArchive([string]$Stage, [string]$Output, [string]$Version) {
    $portable = Join-Path $Stage 'portable/Mirage'
    New-Item -ItemType Directory -Force -Path $portable | Out-Null
    foreach ($name in @('Mirage.exe', 'mirage-svc.exe', 'tun-update.json', 'tun-update.sig', 'core', 'licenses', 'THIRD-PARTY-NOTICES.txt')) {
        Copy-Item -LiteralPath (Join-Path $Stage $name) -Destination $portable -Recurse -Force
    }
    Copy-Item -LiteralPath (Join-Path $Root 'packaging/README-portable.txt') -Destination $portable -Force
    Write-PayloadHashes $portable
    $temporaryZip = Join-Path $Stage 'portable.zip'
    Compress-Archive -LiteralPath $portable -DestinationPath $temporaryZip -CompressionLevel Optimal
    $archive = Join-Path $Output "Mirage-$Version-windows-x64-portable.zip"
    Move-Item -LiteralPath $temporaryZip -Destination $archive -Force
    Write-ArtifactHash $archive
    Write-Host "Portable: $archive"
}

if ($SigningKeyFile) { $SigningKeyFile = (Resolve-Path -LiteralPath $SigningKeyFile).ProviderPath }
Push-Location $Root
$signer = $null
$encodedKey = $env:MIRAGE_TUN_SIGNING_KEY
$previousPublicKey = $env:MIRAGE_TUN_PUBLIC_KEY
try {
    # Child build processes only need the public verification key.
    $env:MIRAGE_TUN_SIGNING_KEY = $null
    $output = Join-Path $Root 'dist'
    if (-not $SigningKeyFile -and -not $encodedKey) {
        if ($env:GITHUB_ACTIONS -eq 'true') {
            throw 'Set MIRAGE_TUN_SIGNING_KEY in the GitHub release environment. See docs/packaging.md.'
        }
        $directory = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Mirage-Release'
        $fileSigner = Resolve-FileSigner $directory $RequireReleaseKey.IsPresent
        $SigningKeyFile = $fileSigner.Path
        if ($fileSigner.Local) {
            $output = Join-Path $output 'local'
            Write-Warning "Using local TUN signing key ($SigningKeyFile). Local distribution directory: $output"
        }
    }
    $signer = Open-UpdateSigningKey $encodedKey $SigningKeyFile
    $metadata = cargo metadata --locked --offline --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
    $app = $metadata.packages | Where-Object name -EQ mirage-app
    if ($app.version -notmatch '^\d+\.\d+\.\d+$') {
        throw 'The application version must be a numeric release version.'
    }
    $hostInfo = rustc -vV
    if ($LASTEXITCODE -ne 0 -or -not ($hostInfo -contains 'host: x86_64-pc-windows-msvc')) {
        throw 'Run packaging with the x86_64-pc-windows-msvc Rust toolchain.'
    }
    $version = $app.version
    $aboutCandidates = @(Get-ChildItem -Path (Join-Path $Root 'target/tools/cargo-about') -Filter cargo-about.exe -Recurse -ErrorAction SilentlyContinue | Select-Object -ExpandProperty FullName)
    $CargoAbout = Resolve-Tool $CargoAbout 'cargo-about.exe' $aboutCandidates
    if (-not $StageOnly) {
        $Iscc = Resolve-Tool $Iscc 'ISCC.exe' @(
            (Join-Path $Root 'target/tools/innosetup-6.4.3/ISCC.exe'),
            "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
            "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
        )
    }
    & (Join-Path $PSScriptRoot 'fetch-core.ps1')
    if (-not $SkipBuild) {
        Invoke-Checked 'cargo' @('build', '--workspace', '--release', '--locked', '-j', '1')
    }
    $release = Join-Path $metadata.target_directory 'release'
    $stage = Join-Path $Root ("target/package/$version-" + [Guid]::NewGuid().ToString('N'))
    Initialize-Payload $stage $release $CargoAbout $signer
    if ($StageOnly) { Write-Host "Staged: $stage"; return }
    New-Item -ItemType Directory -Force -Path $output | Out-Null
    Invoke-Checked $Iscc @("/DAppVersion=$version", "/DStageDir=$stage", "/DOutputDir=$output", 'packaging/Mirage.iss')
    $setup = Join-Path $output "Mirage-$version-windows-x64-setup.exe"
    Write-ArtifactHash $setup
    Write-Host "Installer: $setup"
    New-PortableArchive $stage $output $version
} finally {
    if ($signer) { $signer.Dispose() }
    $env:MIRAGE_TUN_SIGNING_KEY = $encodedKey
    $env:MIRAGE_TUN_PUBLIC_KEY = $previousPublicKey
    Pop-Location
}
