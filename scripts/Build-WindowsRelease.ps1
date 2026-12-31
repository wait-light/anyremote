<#
.SYNOPSIS
Builds a self-contained Windows release of AnyRemote Desktop bundled with all
required Windows Host binaries (service, input broker, and TSF text service).

.PARAMETER Arch
Target Windows architecture: 'x64' (default) or 'arm64'.

.PARAMETER SkipInstaller
Skip NSIS installer packaging and only produce `anyremote-desktop.exe` plus
staged host binaries in `apps/desktop/src-tauri/host-bundle/`.

.PARAMETER SkipFrontend
Reuse an already-built `apps/desktop/dist/` frontend bundle.

.PARAMETER OutputDir
Optional directory where normalized release assets
(`anyremote-windows-<arch>-setup.exe` and `anyremote-windows-<arch>-portable.zip`)
are collected.
#>
[CmdletBinding()]
param(
    [ValidateSet('x64', 'arm64')]
    [string]$Arch = 'x64',
    [switch]$SkipInstaller,
    [switch]$SkipFrontend,
    [string]$OutputDir = ''
)

$ErrorActionPreference = 'Stop'

function Get-FileSha256Hex([string]$Path) {
    $sha256 = [System.Security.Cryptography.SHA256]::Create()
    try {
        $stream = [System.IO.File]::OpenRead($Path)
        try {
            $hashBytes = $sha256.ComputeHash($stream)
        } finally {
            $stream.Dispose()
        }
        return ([System.BitConverter]::ToString($hashBytes)).Replace('-', '')
    } finally {
        $sha256.Dispose()
    }
}

function Assert-PeMachine([string]$Path, [int]$ExpectedMachine) {
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    $peOffset = [System.BitConverter]::ToInt32($bytes, 0x3C)
    $machine = [System.BitConverter]::ToUInt16($bytes, $peOffset + 4)
    $gotHex = ('0x{0:X4}' -f $machine)
    $expHex = ('0x{0:X4}' -f $ExpectedMachine)
    if ($machine -ne $ExpectedMachine) {
        throw "Unexpected PE architecture for ${Path}: got $gotHex, expected $expHex"
    }
    Write-Host "  Verified PE $gotHex : $Path ($($bytes.Length) bytes)"
}

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$desktopDir = Join-Path $repoRoot 'apps\desktop'
$tauriDir = Join-Path $desktopDir 'src-tauri'
$bundleStageDir = Join-Path $tauriDir 'host-bundle'

$rustTarget = if ($Arch -eq 'arm64') { 'aarch64-pc-windows-msvc' } else { 'x86_64-pc-windows-msvc' }
$expectedMachine = if ($Arch -eq 'arm64') { 0xAA64 } else { 0x8664 }
$archSlug = "windows-$Arch"

# Ensure CMake (for vendored libopus) and Clang (for ring ARM64 cross-compilation)
# are discoverable even in non-Developer PowerShell sessions, without shadowing
# newer tools already on PATH or older VS installations shadowing newer ones.
$extraToolDirs = [System.Collections.Generic.List[string]]::new()
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
if (Test-Path $vswhere -PathType Leaf) {
    $vsLatest = & $vswhere -latest -products * -property installationPath 2>$null | Select-Object -First 1
    if ($vsLatest) {
        $extraToolDirs.Add((Join-Path $vsLatest 'Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin'))
        $extraToolDirs.Add((Join-Path $vsLatest 'VC\Tools\Llvm\x64\bin'))
    }
}
$extraToolDirs.Add('C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin')
$extraToolDirs.Add('C:\Program Files\Microsoft Visual Studio\2022\Enterprise\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin')
$extraToolDirs.Add('C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin')
$extraToolDirs.Add('C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Tools\Llvm\x64\bin')
$extraToolDirs.Add('C:\Program Files\Microsoft Visual Studio\2022\Enterprise\VC\Tools\Llvm\x64\bin')
$extraToolDirs.Add('C:\Program Files\Microsoft Visual Studio\2022\Community\VC\Tools\Llvm\x64\bin')
$extraToolDirs.Add('C:\Program Files\LLVM\bin')
foreach ($toolDir in $extraToolDirs) {
    if ((Test-Path $toolDir) -and (-not ($env:PATH -split ';' | Where-Object { $_ -ieq $toolDir }))) {
        $env:PATH = "$env:PATH;$toolDir"
    }
}

$originalCargoTargetDir = $env:CARGO_TARGET_DIR
$hostTargetOverride = if ($env:ANYREMOTE_HOST_TARGET_DIR) { $env:ANYREMOTE_HOST_TARGET_DIR } else { $originalCargoTargetDir }
$desktopTargetOverride = if ($env:ANYREMOTE_DESKTOP_TARGET_DIR) { $env:ANYREMOTE_DESKTOP_TARGET_DIR } else { $originalCargoTargetDir }

$workspaceTargetBase = if ($hostTargetOverride) { $hostTargetOverride } else { Join-Path $repoRoot 'target' }
$desktopTargetBase = if ($desktopTargetOverride) { $desktopTargetOverride } else { Join-Path $tauriDir 'target' }

$workspaceTargetDir = Join-Path $workspaceTargetBase "$rustTarget\release"
$desktopReleaseDir = Join-Path $desktopTargetBase "$rustTarget\release"

Write-Host "==> Building Windows Host binaries ($Arch / $rustTarget)..." -ForegroundColor Cyan
$hostBuildArgs = @(
    'build', '--release', '--locked',
    '--target', $rustTarget,
    '-p', 'anyremote-windows-host',
    '-p', 'anyremote-windows-input-broker',
    '-p', 'anyremote-windows-text-service'
)
Push-Location $repoRoot
try {
    if ($hostTargetOverride) {
        $env:CARGO_TARGET_DIR = $hostTargetOverride
    } else {
        Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
    }
    & cargo @hostBuildArgs
    if ($LASTEXITCODE -ne 0) {
        throw "Failed to build Windows Host binaries (exit $LASTEXITCODE)."
    }
} finally {
    if ($null -ne $originalCargoTargetDir) {
        $env:CARGO_TARGET_DIR = $originalCargoTargetDir
    } else {
        Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
    }
    Pop-Location
}

$requiredHostFiles = @(
    'anyremote-windows-host.exe',
    'anyremote-windows-input-broker.exe',
    'anyremote-windows-text-service.exe',
    'anyremote_windows_text_tip.dll'
)

New-Item -ItemType Directory -Force -Path $bundleStageDir | Out-Null
Get-ChildItem -Path $bundleStageDir -Force -ErrorAction SilentlyContinue | Remove-Item -Force -Recurse
foreach ($file in $requiredHostFiles) {
    $src = Join-Path $workspaceTargetDir $file
    if (-not (Test-Path $src -PathType Leaf)) {
        throw "Expected host artifact missing: $src"
    }
    $dst = Join-Path $bundleStageDir $file
    Copy-Item -Path $src -Destination $dst -Force
    Assert-PeMachine $dst $expectedMachine
}
Write-Host "==> Staged 4 host binaries into $bundleStageDir" -ForegroundColor Green

Write-Host "==> Building AnyRemote Desktop ($Arch / $rustTarget)..." -ForegroundColor Cyan
$pnpmExe = $null
$pnpmPrefixArgs = @()
if (Get-Command pnpm -ErrorAction SilentlyContinue) {
    $pnpmExe = 'pnpm'
} elseif (Get-Command corepack -ErrorAction SilentlyContinue) {
    $pnpmExe = 'corepack'
    $pnpmPrefixArgs = @('pnpm')
} elseif (Get-Command npx -ErrorAction SilentlyContinue) {
    $pnpmExe = 'npx'
    $pnpmPrefixArgs = @('--yes', 'pnpm@10.29.3')
} else {
    throw "pnpm not found. Install Node.js (>=22.12) and run 'corepack enable' or 'npm install -g pnpm@10.29.3'."
}

$noFrontendConfig = $null
Push-Location $desktopDir
try {
    if (-not (Test-Path (Join-Path $desktopDir 'node_modules'))) {
        Write-Host "==> Installing desktop frontend dependencies (using: $pnpmExe $($pnpmPrefixArgs -join ' '))..." -ForegroundColor Cyan
        & $pnpmExe @pnpmPrefixArgs install --frozen-lockfile
        if ($LASTEXITCODE -ne 0) {
            throw "Frontend dependency install failed (exit $LASTEXITCODE)."
        }
    }
    if (-not $SkipFrontend) {
        Write-Host "==> Building desktop frontend..." -ForegroundColor Cyan
        & $pnpmExe @pnpmPrefixArgs run build
        if ($LASTEXITCODE -ne 0) {
            throw "Frontend build failed (exit $LASTEXITCODE)."
        }
    }
    if ($desktopTargetOverride) {
        $env:CARGO_TARGET_DIR = $desktopTargetOverride
    } else {
        Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
    }
    $tauriArgs = [System.Collections.Generic.List[string]]::new()
    foreach ($arg in $pnpmPrefixArgs) {
        $tauriArgs.Add($arg)
    }
    $tauriArgs.Add('exec')
    $tauriArgs.Add('tauri')
    $tauriArgs.Add('build')
    if ($SkipInstaller) {
        $tauriArgs.Add('--no-bundle')
    } else {
        $tauriArgs.Add('--config')
        $tauriArgs.Add('src-tauri/tauri.bundle.conf.json')
    }
    # Frontend was already built above (or skipped); disable tauri's bare `pnpm build` hook
    # so builds via `corepack pnpm` or `npx` do not fail when `pnpm` is not on PATH.
    $noFrontendConfig = Join-Path ([System.IO.Path]::GetTempPath()) ("anyremote-no-frontend-" + [guid]::NewGuid().ToString('N') + '.json')
    Set-Content -Path $noFrontendConfig -Value '{"build":{"beforeBuildCommand":""}}' -Encoding Ascii
    $tauriArgs.Add('--config')
    $tauriArgs.Add($noFrontendConfig)
    $tauriArgs.Add('--target')
    $tauriArgs.Add($rustTarget)
    $tauriArgs.Add('--')
    $tauriArgs.Add('--locked')
    & $pnpmExe @tauriArgs
    if ($LASTEXITCODE -ne 0) {
        throw "Desktop build failed (exit $LASTEXITCODE)."
    }
} finally {
    if ($noFrontendConfig -and (Test-Path $noFrontendConfig)) {
        Remove-Item -Force -ErrorAction SilentlyContinue $noFrontendConfig
    }
    if ($null -ne $originalCargoTargetDir) {
        $env:CARGO_TARGET_DIR = $originalCargoTargetDir
    } else {
        Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
    }
    Pop-Location
}

$desktopExe = Join-Path $desktopReleaseDir 'anyremote-desktop.exe'
if (-not (Test-Path $desktopExe -PathType Leaf)) {
    throw "Expected desktop binary missing: $desktopExe"
}
Assert-PeMachine $desktopExe $expectedMachine

$installerFile = $null
if (-not $SkipInstaller) {
    $nsisDir = Join-Path $desktopReleaseDir 'bundle\nsis'
    $installerFile = Get-ChildItem -Path $nsisDir -Filter '*-setup.exe' -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTimeUtc -Descending |
        Select-Object -First 1
    if (-not $installerFile) {
        throw "Expected NSIS installer missing under $nsisDir"
    }
}

if ($OutputDir) {
    $outAbs = if ([System.IO.Path]::IsPathRooted($OutputDir)) { $OutputDir } else { Join-Path $repoRoot $OutputDir }
    New-Item -ItemType Directory -Force -Path $outAbs | Out-Null

    if ($installerFile) {
        $setupOut = Join-Path $outAbs "anyremote-$archSlug-setup.exe"
        Copy-Item -Path $installerFile.FullName -Destination $setupOut -Force
        Write-Host "  Collected installer : $setupOut"
    }

    # Assemble portable archive matching installed layout (`anyremote-desktop.exe` + `LICENSE` + `host\*` + `licenses\opus.txt`).
    $portableStage = Join-Path ([System.IO.Path]::GetTempPath()) ("anyremote-portable-$archSlug-" + [guid]::NewGuid().ToString('N'))
    try {
        New-Item -ItemType Directory -Force -Path (Join-Path $portableStage 'host'), (Join-Path $portableStage 'licenses') | Out-Null
        Copy-Item -Path $desktopExe -Destination (Join-Path $portableStage 'anyremote-desktop.exe') -Force
        Copy-Item -Path (Join-Path $repoRoot 'LICENSE') -Destination (Join-Path $portableStage 'LICENSE') -Force
        Copy-Item -Path (Join-Path $bundleStageDir '*') -Destination (Join-Path $portableStage 'host') -Force
        Copy-Item -Path (Join-Path $repoRoot 'apps\windows-audio-render\THIRD-PARTY.txt') -Destination (Join-Path $portableStage 'licenses\opus.txt') -Force

        $zipOut = Join-Path $outAbs "anyremote-$archSlug-portable.zip"
        if (Test-Path $zipOut) { Remove-Item -Force $zipOut }
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        [System.IO.Compression.ZipFile]::CreateFromDirectory($portableStage, $zipOut, [System.IO.Compression.CompressionLevel]::Optimal, $false)
        Write-Host "  Collected portable  : $zipOut"
    } finally {
        Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $portableStage
    }
}

Write-Host ""
Write-Host "Build complete ($Arch):" -ForegroundColor Green
Write-Host "  Desktop EXE : $desktopExe"
if ($installerFile) {
    $hash = Get-FileSha256Hex $installerFile.FullName
    Write-Host "  Installer   : $($installerFile.FullName)"
    Write-Host "  SHA-256     : $hash"
}
