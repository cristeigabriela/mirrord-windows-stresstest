<#
.SYNOPSIS
    Removes the cluster k8s\kind-up.ps1 made: its keep-alive process, the mwst-kind distro and k8s\.kind.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$Distro = 'mwst-kind'
$state = Join-Path $PSScriptRoot '.kind'

$pidFile = Join-Path $state 'keepalive.pid'
if (Test-Path $pidFile) {
    # Only the process kind-up.ps1 started, by its saved PID.
    $keepAlive = Get-Process -Id ([int](Get-Content $pidFile)) -ErrorAction SilentlyContinue
    if ($keepAlive -and $keepAlive.ProcessName -eq 'wsl') { Stop-Process -Id $keepAlive.Id -Force }
}
if ((wsl -l -q 2>$null) -replace "`0", '' | Where-Object { $_.Trim() -eq $Distro }) {
    wsl --unregister $Distro
}
if (Test-Path $state) { Remove-Item -Recurse -Force $state }
Write-Host "removed $Distro"
