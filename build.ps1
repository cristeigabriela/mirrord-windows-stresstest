<#
.SYNOPSIS
    Builds every probe into .\bin: the Rust probes with cargo, and the .NET Framework probes with
    the in-box csc.exe (no .NET SDK needed).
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

# Each .NET probe, with the framework assemblies it needs beyond csc's defaults.
$dotnetProbes = @(
    @{ Name = 'Spawn'; References = @() },
    @{ Name = 'HttpBurst'; References = @('System.Net.Http.dll') },
    @{ Name = 'TlsGet'; References = @('System.Net.Http.dll') }
)

$csc = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
if (Test-Path $csc) {
    foreach ($probe in $dotnetProbes) {
        $references = @($probe.References | ForEach-Object { "-r:$_" })
        & $csc -nologo -langversion:5 -optimize+ @references "-out:$(Join-Path $bin "$($probe.Name).exe")" (Join-Path $PSScriptRoot "probes\dotnet\$($probe.Name).cs")
        if ($LASTEXITCODE -ne 0) { throw "csc failed on $($probe.Name).cs with exit code $LASTEXITCODE" }
    }
} else {
    Write-Warning "csc.exe not found at $csc; the .NET probes' scenarios will be skipped"
}

Write-Host "probes built into $bin"
