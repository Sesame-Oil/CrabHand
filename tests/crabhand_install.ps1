# Run against the actual native archive, with no network requests or changes to the user's installation.
param([Parameter(Mandatory)][string]$Archive)
$ErrorActionPreference = 'Stop'
$archivePath = (Resolve-Path -LiteralPath $Archive).Path
$hash = (Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
$asset = 'crabhand-windows-x86_64.zip'
$install = Join-Path (Split-Path $PSScriptRoot) 'install-crabhand.ps1'
$root = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString('N'))
$env:CRABHAND_INSTALL_DIR = Join-Path $root 'my bin'
$exe = Join-Path $env:CRABHAND_INSTALL_DIR 'crabhand.exe'
$env:CRABHAND_VERSION = '0.1.0'
$mockBase = 'https://github.com/Sesame-Oil/CrabHand/releases/download/crabhand-v0.1.0'
$corrupt = $false
function Invoke-WebRequest {
    param([switch]$UseBasicParsing, $Uri, $OutFile)
    if ($Uri -eq "$mockBase/$asset") {
        Copy-Item -LiteralPath $archivePath -Destination $OutFile
        if ($corrupt) { Add-Content -LiteralPath $OutFile -Value 'corrupted' }
    } elseif ($Uri -eq "$mockBase/SHA256SUMS") {
        Set-Content -LiteralPath $OutFile -Encoding ascii -Value "$hash  $asset"
    } else { throw "Unexpected request: $Uri" }
}
try {
    & $install
    $original = (Get-FileHash -LiteralPath $exe).Hash
    $env:CRABHAND_VERSION = ''
    $mockBase = 'https://github.com/Sesame-Oil/CrabHand/releases/latest/download'
    $corrupt = $true
    try {
        & $install
        throw 'Accepted corrupted ZIP'
    } catch {
        if ($_.Exception.Message -notlike 'SHA256 verification failed*') { throw }
    }
    if ((Get-FileHash -LiteralPath $exe).Hash -ne $original) { throw 'Existing binary changed' }
    $corrupt = $false
    & $install
    if (@(Get-ChildItem $env:CRABHAND_INSTALL_DIR).Count -ne 1) { throw 'Unexpected installation leftovers' }
} finally {
    Remove-Item -LiteralPath $root -Force -Recurse -ErrorAction SilentlyContinue
}
