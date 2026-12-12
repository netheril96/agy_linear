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
$pluginSrc = [System.IO.Path]::GetFullPath((Join-Path $repoRoot 'plugin'))
if (-not (Test-Path -LiteralPath $pluginSrc -PathType Container)) {
    throw "Plugin source directory not found: $pluginSrc"
}

if ($normalizedDest -eq $repoRoot.TrimEnd('\', '/')) {
    throw "Refusing to install over repository root: $resolvedDest"
}

if ($normalizedDest -eq $pluginSrc.TrimEnd('\', '/')) {
    throw "Refusing to install over plugin source directory: $resolvedDest"
}

$cargoArgs = @('build', '--release')
if ($Offline) {
    $cargoArgs += '--offline'
}

Write-Host "Building rsy-linear (release)..."
Push-Location $repoRoot
try {
    & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release failed with exit code $LASTEXITCODE"
    }
} finally {
    Pop-Location
}

$builtBinary = Join-Path $repoRoot 'target\release\rsy-linear.exe'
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
