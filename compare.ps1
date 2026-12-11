<#
.SYNOPSIS
    Compares two runs' summary.json files and names what changed. Exits 1 on any regression.

.EXAMPLE
    .\compare.ps1 runs\20261210-120000-3.296.0\summary.json runs\20261210-130000-my-build\summary.json
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0)] [string] $Old,
    [Parameter(Mandatory = $true, Position = 1)] [string] $New,
    # Also write the comparison as Markdown here.
    [string] $Markdown = ''
)

$ErrorActionPreference = 'Stop'
$arguments = @('compare', $Old, $New)
if ($Markdown) { $arguments += @('--markdown', $Markdown) }
# Continue: with Stop, Windows PowerShell turns the first line the harness writes to stderr
# (a warning, a traceback) into an error that ends this script and cuts the run short.
$ErrorActionPreference = 'Continue'
uv run --project $PSScriptRoot --locked stresstest @arguments
exit $LASTEXITCODE
