<#
.SYNOPSIS
    Deletes cluster objects a run left behind (normally the run cleans up after itself).

.DESCRIPTION
    Only touches namespace gabriela-debug, and only objects labeled by this suite: one run's
    (mwst-run=<id>) with -Run, or every object labeled app.kubernetes.io/managed-by=mwst without it.

.EXAMPLE
    .\cleanup.ps1 -Cluster current -Run 3f6faf
#>
[CmdletBinding()]
param(
    [ValidateSet('current', 'kind')]
    [string] $Cluster = 'current',
    [string] $Context = '',
    [string] $Run = ''
)

$ErrorActionPreference = 'Stop'
$arguments = @('cleanup')
if ($Context) { $arguments += @('--context', $Context) }
elseif ($Cluster -eq 'kind') {
    # The kind cluster's kubeconfig is its own file (k8s\kind-up.ps1); yours stays untouched.
    $env:KUBECONFIG = Join-Path $PSScriptRoot 'k8s\.kind\kubeconfig'
    $arguments += @('--context', 'kind-mwst')
}
else { $arguments += @('--cluster', 'current') }
if ($Run) { $arguments += @('--run', $Run) }
# Continue: with Stop, Windows PowerShell turns the first line the harness writes to stderr
# (a warning, a traceback) into an error that ends this script and cuts the run short.
$ErrorActionPreference = 'Continue'
uv run --project $PSScriptRoot --locked stresstest @arguments
exit $LASTEXITCODE
