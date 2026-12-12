[CmdletBinding()]
param(
    [string]$Destination = (Join-Path $HOME '.gemini\config\plugins\rsy-linear'),
    [switch]$Offline
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ([string]::IsNullOrWhiteSpace($Destination)) {
    throw 'Destination path must not be empty.'
}

$resolvedDest = [System.IO.Path]::GetFullPath(
    $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Destination)
)
$normalizedDest = $resolvedDest.TrimEnd('\', '/')
$destRoot = [System.IO.Path]::GetPathRoot($resolvedDest)
if ($normalizedDest -eq $destRoot.TrimEnd('\', '/')) {
    throw "Refusing to install into filesystem root: $resolvedDest"
}

$resolvedHome = [System.IO.Path]::GetFullPath($HOME).TrimEnd('\', '/')
if ($normalizedDest -eq $resolvedHome) {
    throw "Refusing to install directly into home directory: $resolvedDest"
}

$repoRoot = [System.IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot))
$normalizedRepo = $repoRoot.TrimEnd('\', '/')
$pluginSrc = [System.IO.Path]::GetFullPath((Join-Path $repoRoot 'plugin'))
$normalizedPlugin = $pluginSrc.TrimEnd('\', '/')
if (-not (Test-Path -LiteralPath $pluginSrc -PathType Container)) {
    throw "Plugin source directory not found: $pluginSrc"
}

if ($normalizedDest -eq $normalizedRepo -or
    $normalizedRepo.StartsWith($normalizedDest + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "Refusing to install into repository root or an ancestor of the repository: $resolvedDest"
}

if ($normalizedDest -eq $normalizedPlugin -or
    $normalizedDest.StartsWith($normalizedPlugin + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "Refusing to install inside plugin source directory: $resolvedDest"
}

$cargoArgs = @('build', '--release')
$metaArgs = @('metadata', '--format-version', '1', '--no-deps')
if ($Offline) {
    $cargoArgs += '--offline'
    $metaArgs += '--offline'
}

Write-Host 'Building rsy-linear (release)...'
$targetDir = $null
Push-Location $repoRoot
try {
    & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release failed with exit code $LASTEXITCODE"
    }

    $metadataRaw = (& cargo @metaArgs) -join "`n"
    if ($LASTEXITCODE -eq 0 -and -not [string]::IsNullOrWhiteSpace($metadataRaw)) {
        $metadata = $metadataRaw | ConvertFrom-Json
        if ($metadata.PSObject.Properties['target_directory'] -and
            -not [string]::IsNullOrWhiteSpace($metadata.target_directory)) {
            $targetDir = [System.IO.Path]::GetFullPath($metadata.target_directory)
        }
    }
} finally {
    Pop-Location
}

if ([string]::IsNullOrWhiteSpace($targetDir)) {
    if (-not [string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
        if ([System.IO.Path]::IsPathRooted($env:CARGO_TARGET_DIR)) {
            $targetDir = [System.IO.Path]::GetFullPath($env:CARGO_TARGET_DIR)
        } else {
            $targetDir = [System.IO.Path]::GetFullPath((Join-Path $repoRoot $env:CARGO_TARGET_DIR))
        }
    } else {
        $targetDir = Join-Path $repoRoot 'target'
    }
}

$builtBinary = Join-Path (Join-Path $targetDir 'release') 'rsy-linear.exe'
if (-not (Test-Path -LiteralPath $builtBinary -PathType Leaf)) {
    throw "Expected compiled binary at: $builtBinary"
}

if (Test-Path -LiteralPath $resolvedDest) {
    Remove-Item -LiteralPath $resolvedDest -Recurse -Force
}
New-Item -ItemType Directory -Path $resolvedDest -Force | Out-Null

Get-ChildItem -LiteralPath $pluginSrc -Force | ForEach-Object {
    Copy-Item -LiteralPath $_.FullName -Destination $resolvedDest -Recurse -Force
}

$destBinDir = Join-Path $resolvedDest 'bin'
New-Item -ItemType Directory -Path $destBinDir -Force | Out-Null

$gitkeep = Join-Path $destBinDir '.gitkeep'
if (Test-Path -LiteralPath $gitkeep -PathType Leaf) {
    Remove-Item -LiteralPath $gitkeep -Force
}

$installedBinary = Join-Path $destBinDir 'rsy-linear.exe'
Copy-Item -LiteralPath $builtBinary -Destination $installedBinary -Force

if (-not (Test-Path -LiteralPath $installedBinary -PathType Leaf)) {
    throw "Installed binary verification failed: $installedBinary"
}

Write-Host "Installed rsy-linear plugin to: $resolvedDest"
Write-Host "Installed CLI binary to: $installedBinary"
