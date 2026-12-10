<#
.SYNOPSIS
    Builds every probe into .\bin: the Rust probes with cargo, and the .NET Framework probe with the
    in-box csc.exe (no .NET SDK needed).
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$bin = Join-Path $PSScriptRoot 'bin'
New-Item -ItemType Directory -Force -Path $bin | Out-Null

$rust = Join-Path $PSScriptRoot 'probes\rust'
Push-Location $rust
try {
    cargo build --release --locked
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }
} finally {
    Pop-Location
}
Get-ChildItem (Join-Path $rust 'target\release\*.exe') | Copy-Item -Destination $bin -Force

$csc = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
if (Test-Path $csc) {
    & $csc -nologo -langversion:5 -optimize+ "-out:$(Join-Path $bin 'Spawn.exe')" (Join-Path $PSScriptRoot 'probes\dotnet\Spawn.cs')
    if ($LASTEXITCODE -ne 0) { throw "csc failed with exit code $LASTEXITCODE" }
} else {
    Write-Warning "csc.exe not found at $csc; the dotnet-spawn scenario will be skipped"
}

Write-Host "probes built into $bin"
