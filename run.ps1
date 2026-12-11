<#
.SYNOPSIS
    Runs the stress suite against one mirrord.exe. See README.md.

.EXAMPLE
    .\run.ps1 -Mirrord C:\path\to\mirrord.exe                     # no cluster (trace-only)
    .\run.ps1 -Version latest -Cluster current                    # latest release, kubectl's current context too
    .\run.ps1 -Mirrord .\my-build\mirrord.exe -Cluster kind -Only child-tree,incoming-steal
#>
[CmdletBinding()]
param(
    # mirrord.exe to test: a release or a local build. Or use -Version.
    [string]   $Mirrord = '',
    # A release to download and hash-check instead (e.g. 3.296.0, or latest).
    [string]   $Version = '',
    # none: no cluster. current: kubectl's current context, as is. kind: the local kind cluster (k8s\kind-up.ps1).
    [ValidateSet('none', 'current', 'kind')]
    [string]   $Cluster = 'none',
    # A specific kube context (overrides -Cluster).
    [string]   $Context = '',
    [ValidateSet('auto', 'trace-only', 'cluster', 'both')]
    [string]   $Mode = 'auto',
    [string[]] $Methods = @('load-library', 'apc', 'iat'),
    [ValidateSet('unset', 'trace')]
    [string[]] $Logs = @('unset'),
    [string[]] $Only = @(),
    [string[]] $Skip = @(),
    [int]      $Repeat = 1,
    # core: the default scenarios. app: only the real-app tier (Redis, Postgres, Firestore emulator). all: both.
    [ValidateSet('core', 'app', 'all')]
    [string]   $Tier = 'core',
    [string]   $Label = '',
    [string]   $OutputDir = '',
    # A missing tool (node, PowerShell, csc) fails the run instead of skipping its scenarios.
    [switch]   $RequireAll,
    # Leave the cluster fixture in place for debugging; remove it later with .\cleanup.ps1.
    [switch]   $KeepCluster,
    # Rebuild the probes even if .\bin exists.
    [switch]   $Build
)

$ErrorActionPreference = 'Stop'

if (-not (Get-Command uv -ErrorAction SilentlyContinue)) {
    throw 'uv is required: https://docs.astral.sh/uv/getting-started/installation/'
}
$needApp = ($Tier -ne 'core') -and -not (Test-Path (Join-Path $PSScriptRoot 'bin\shop-api\shop-api.exe'))
if ($Build -or $needApp -or -not (Test-Path (Join-Path $PSScriptRoot 'bin\tree.exe'))) {
    & (Join-Path $PSScriptRoot 'build.ps1') -App:($Tier -ne 'core')
}
if (-not $Mirrord) {
    if (-not $Version) { throw 'pass -Mirrord <path to mirrord.exe> or -Version <release|latest>' }
    $Mirrord = & (Join-Path $PSScriptRoot 'get-mirrord.ps1') -Version $Version
}

# Comma-separated values arrive as one string when the script is called from another shell.
function Split-List([string[]] $Values) { @($Values | ForEach-Object { $_ -split ',' } | Where-Object { $_ }) }

$arguments = @('run', '--mirrord', $Mirrord, '--mode', $Mode, '--repeat', $Repeat, '--tier', $Tier)
$arguments += @('--methods') + (Split-List $Methods)
$arguments += @('--logs') + (Split-List $Logs)
if ($Context) {
    $arguments += @('--context', $Context)
} elseif ($Cluster -eq 'current') {
    $arguments += @('--cluster', 'current')
} elseif ($Cluster -eq 'kind') {
    # The kind cluster's kubeconfig is its own file (k8s\kind-up.ps1); yours stays untouched.
    $kindConfig = Join-Path $PSScriptRoot 'k8s\.kind\kubeconfig'
    if (-not (Test-Path $kindConfig)) { throw 'no kind cluster: run k8s\kind-up.ps1 first' }
    $env:KUBECONFIG = $kindConfig
    $arguments += @('--context', 'kind-mwst')
}
if ($Only)       { $arguments += @('--only') + (Split-List $Only) }
if ($Skip)       { $arguments += @('--skip') + (Split-List $Skip) }
if ($Label)      { $arguments += @('--label', $Label) }
if ($OutputDir)  { $arguments += @('--output-dir', $OutputDir) }
if ($RequireAll) { $arguments += '--require-all' }
if ($KeepCluster){ $arguments += '--keep-cluster' }

# Continue: with Stop, Windows PowerShell turns the first line the harness writes to stderr
# (a warning, a traceback) into an error that ends this script and cuts the run short.
$ErrorActionPreference = 'Continue'
uv run --project $PSScriptRoot --locked stresstest @arguments
exit $LASTEXITCODE
