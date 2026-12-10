<#
.SYNOPSIS
    Downloads mirrord.exe for one release (or the latest) and checks its SHA-256. Prints the path.

.DESCRIPTION
    The binary goes to .\downloads\<version>\mirrord.exe. The hash must match the release's own
    mirrord.exe.sha256 asset; on a mismatch the file is deleted and the script fails.

.EXAMPLE
    $exe = .\get-mirrord.ps1 -Version latest
#>
[CmdletBinding()]
param(
    [string] $Version = 'latest'
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$repo = 'metalbear-co/mirrord'

if ($Version -eq 'latest') {
    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$repo/releases/latest" -Headers @{ 'User-Agent' = 'mirrord-windows-stresstest' }
    $Version = $release.tag_name
}

$dir = Join-Path $PSScriptRoot "downloads\$Version"
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$exe = Join-Path $dir 'mirrord.exe'
$base = "https://github.com/$repo/releases/download/$Version"

if (-not (Test-Path $exe)) {
    Invoke-WebRequest -UseBasicParsing -Uri "$base/mirrord.exe" -OutFile "$exe.partial"
    Move-Item -Force "$exe.partial" $exe
}
# Saved to a file first: release assets come back as bytes, not text.
Invoke-WebRequest -UseBasicParsing -Uri "$base/mirrord.exe.sha256" -OutFile "$exe.sha256"
$expected = ((Get-Content -Raw "$exe.sha256").Trim() -split '\s+')[0].ToLower()
$actual = (Get-FileHash -Algorithm SHA256 $exe).Hash.ToLower()
if ($expected -ne $actual) {
    Remove-Item -Force $exe
    throw "mirrord.exe $Version hash mismatch: expected $expected, got $actual (file deleted)"
}
Write-Host "mirrord $Version, sha256 $actual"
$exe
