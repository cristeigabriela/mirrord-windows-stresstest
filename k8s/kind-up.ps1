<#
.SYNOPSIS
    Starts a one-node Kubernetes cluster inside WSL2, with no Docker, for the suite's cluster mode.

.DESCRIPTION
    The kindest/node image becomes a WSL2 distro named mwst-kind (through oci-to-wsl), boots
    systemd, and runs kubeadm (bootstrap-kind.sh). The kubeconfig goes to k8s\.kind\kubeconfig with
    the context kind-mwst; your own kubeconfig is never touched. `run.ps1 -Cluster kind` uses it.

    The same script brings up the cluster in CI. Remove everything with k8s\kind-down.ps1.

    Needs WSL2. Downloads about 500 MB the first time.
#>
[CmdletBinding()]
param(
    # Where the distro's virtual disk lives.
    [string] $InstallDir = (Join-Path $PSScriptRoot '.kind\wsl')
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$Distro = 'mwst-kind'
$Image = 'kindest/node:v1.32.2'
$OciToWslVersion = 'v0.0.2'
$state = Join-Path $PSScriptRoot '.kind'
New-Item -ItemType Directory -Force -Path $state | Out-Null
$watch = [System.Diagnostics.Stopwatch]::StartNew()

if ((wsl -l -q 2>$null) -replace "`0", '' | Where-Object { $_.Trim() -eq $Distro }) {
    throw "a WSL distro named $Distro already exists; run k8s\kind-down.ps1 first"
}

# oci-to-wsl, hash-checked against its release's checksums.txt.
$tool = Join-Path $state 'oci-to-wsl'
New-Item -ItemType Directory -Force -Path $tool | Out-Null
$base = "https://github.com/tg123/oci-to-wsl/releases/download/$OciToWslVersion"
$zipName = 'oci-to-wsl_windows_x86_64.zip'
$zip = Join-Path $tool $zipName
Invoke-WebRequest -UseBasicParsing -Uri "$base/$zipName" -OutFile $zip
Invoke-WebRequest -UseBasicParsing -Uri "$base/checksums.txt" -OutFile (Join-Path $tool 'checksums.txt')
$line = Get-Content (Join-Path $tool 'checksums.txt') | Where-Object { $_ -match [regex]::Escape($zipName) }
$expected = ($line -split '\s+')[0].ToLower()
$actual = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLower()
if (-not $expected -or $expected -ne $actual) { throw "oci-to-wsl hash mismatch: expected '$expected', got '$actual'" }
Expand-Archive -Force -Path $zip -DestinationPath $tool

# The profile names the distro, its disk folder, systemd on, and the bootstrap script to copy in.
Copy-Item -Force (Join-Path $PSScriptRoot 'kind-wsl\bootstrap-kind.sh') (Join-Path $state 'bootstrap-kind.sh')
$profilePath = Join-Path $state 'profile.yaml'
@"
name: $Distro
image: $Image
install_dir: $InstallDir
wsl_conf:
  mode: merge
  content: |
    [boot]
    systemd=true
files:
  - src: ./bootstrap-kind.sh
    dst: /usr/local/bin/bootstrap-kind.sh
    mode: "0755"
"@ | Set-Content -Encoding ascii $profilePath
& (Join-Path $tool 'oci-to-wsl.exe') --profile $profilePath
if ($LASTEXITCODE -ne 0) { throw "oci-to-wsl failed with exit code $LASTEXITCODE" }
Write-Host "imported $Image as $Distro in $([int]$watch.Elapsed.TotalSeconds) s"

# Restart the distro so systemd takes effect, then keep it alive: WSL stops a distro a few seconds
# after its last session ends. Start-Process (shell execute) detaches the keep-alive from this
# script, so it outlives the script and, in CI, the step that ran it. With a child started through
# UseShellExecute=false instead, the API server went away seconds after the CI step ended. The
# window is hidden, and the PID is saved for kind-down.ps1.
wsl --terminate $Distro | Out-Null
$process = Start-Process -FilePath 'wsl.exe' -ArgumentList '-d', $Distro, '-u', 'root', '--', 'sleep', 'infinity' `
    -WindowStyle Hidden -PassThru
$process.Id | Set-Content -Encoding ascii (Join-Path $state 'keepalive.pid')

wsl -d $Distro -u root -- bash /usr/local/bin/bootstrap-kind.sh
if ($LASTEXITCODE -ne 0) { throw "bootstrap failed with exit code $LASTEXITCODE" }

$ip = ((wsl -d $Distro -- hostname -I).Trim() -split '\s+' | Where-Object { $_ -match '^\d+\.\d+\.\d+\.\d+$' } | Select-Object -First 1)
if (-not $ip) { throw 'could not find the WSL VM address' }

# The API server certificate covers the WSL address, so TLS verification stays on.
$kubeconfig = Join-Path $state 'kubeconfig'
(wsl -d $Distro -u root -- cat /etc/kubernetes/admin.conf) -replace 'server: https://[^ ]+', "server: https://${ip}:6443" |
    Set-Content -Encoding ascii $kubeconfig
kubectl --kubeconfig $kubeconfig config rename-context 'kubernetes-admin@kubernetes' 'kind-mwst' | Out-Null

kubectl --kubeconfig $kubeconfig --context kind-mwst wait --for=condition=Ready nodes --all --timeout=300s
if ($LASTEXITCODE -ne 0) { throw 'the node never became Ready' }
kubectl --kubeconfig $kubeconfig --context kind-mwst -n kube-system rollout status deployment/coredns --timeout=300s
if ($LASTEXITCODE -ne 0) { throw 'CoreDNS never became ready' }

Write-Host "cluster ready in $([int]$watch.Elapsed.TotalSeconds) s: context kind-mwst, kubeconfig $kubeconfig"
