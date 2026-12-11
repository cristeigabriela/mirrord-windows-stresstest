# Child processes from Windows PowerShell 5.1, in each way scripts start them.
#
# Presses on: mirrord's CreateProcess hook under powershell.exe: the call operator with output
# captured, a pipeline into a native exe, Start-Process, System.Diagnostics.Process with
# redirected output, and Start-Job, which starts a whole child powershell.exe.
#
# Pass: every child prints and exits exactly as told, $LASTEXITCODE follows each native exit
# code, captured stderr is empty, and the job returns its result. --tolerate-layer-banner drops
# the layer's logger banner lines from captured stderr first; nothing else.
#
# Run: powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File children.ps1
#        [--timeout-ms N] [--tolerate-layer-banner] [--root DIR]
#        [--steps call,pipeline,start-process,process,job]
#
# NOTE: the call operator, the pipeline and Start-Process -Wait block until their child exits,
# so the harness's timeout bounds those steps; the Process and job steps have their own deadline.

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2

$Probe = 'powershell-children'
$ExitCheckFailed = 1
$ExitSetupError = 2
$CallExitCode = 5
# The line mirrord 3.296.0's layer writes to every injected child's stderr, even with no MIRRORD_LOG.
$LayerBannerLine = '^mirrord-layer initializing file logger for process '

$TimeoutMs = 60000
$TolerateBanner = $false
$OnlySteps = @()
$index = 0
while ($index -lt $args.Count) {
    switch ($args[$index]) {
        '--timeout-ms' { $index++; $TimeoutMs = [int]$args[$index] }
        '--tolerate-layer-banner' { $TolerateBanner = $true }
        # Comma-separated step names (call, pipeline, start-process, process, job); default all.
        '--steps' { $index++; $OnlySteps = @($args[$index] -split ',') }
        # Accepted like every probe's; this one writes nothing.
        '--root' { $index++ }
        default {
            [Console]::Error.WriteLine("FAIL ${Probe}: setup: unknown argument $($args[$index])")
            exit $ExitSetupError
        }
    }
    $index++
}

$failures = New-Object System.Collections.Generic.List[string]
$script:bannerLines = 0

function Add-Failure([string]$message) {
    $failures.Add($message)
}

function Assert-Equal([string]$label, [string]$what, $expected, $seen) {
    if ("$expected" -cne "$seen") {
        Add-Failure "${label}: $what expected '$expected', saw '$seen'"
    }
}

# The stderr lines left to check: all of them, or all but the layer's banner when tolerated.
function Get-CheckedStderr([string[]]$lines) {
    $lines = @($lines | Where-Object { $_ -ne '' })
    if (-not $TolerateBanner) { return ,$lines }
    $rest = @($lines | Where-Object { $_ -notmatch $LayerBannerLine })
    $script:bannerLines += $lines.Count - $rest.Count
    return ,$rest
}

function Assert-EmptyStderr([string]$label, [string[]]$lines) {
    $rest = Get-CheckedStderr $lines
    if ($rest.Count -gt 0) {
        Add-Failure "${label}: stderr expected empty, saw $($rest.Count) lines: $($rest -join ' | ')"
    }
}

# Run a native command with stderr merged in, and split the two back apart.
function Invoke-Captured([scriptblock]$command) {
    # In 5.1, a native stderr line under 2>&1 is an ErrorRecord; 'Stop' would throw on the first.
    $ErrorActionPreference = 'Continue'
    $items = @(& $command 2>&1)
    $code = $LASTEXITCODE
    $stdout = @($items | Where-Object { $_ -isnot [System.Management.Automation.ErrorRecord] } | ForEach-Object { "$_" })
    $stderr = @($items | Where-Object { $_ -is [System.Management.Automation.ErrorRecord] } | ForEach-Object { $_.ToString() })
    return New-Object PSObject -Property @{ Stdout = $stdout; Stderr = $stderr; ExitCode = $code }
}

function Test-CallOperator {
    $label = 'call'
    $result = Invoke-Captured { & cmd /c echo ok }
    Assert-Equal $label 'stdout' 'ok' ($result.Stdout -join '|')
    Assert-EmptyStderr $label $result.Stderr
    Assert-Equal $label '$LASTEXITCODE' 0 $result.ExitCode

    $label = 'call exit code'
    $result = Invoke-Captured { & cmd /c exit $CallExitCode }
    Assert-Equal $label 'stdout' '' ($result.Stdout -join '|')
    Assert-EmptyStderr $label $result.Stderr
    Assert-Equal $label '$LASTEXITCODE' $CallExitCode $result.ExitCode
}

function Test-Pipeline {
    $label = 'pipeline'
    $result = Invoke-Captured { 'abc' | findstr abc }
    Assert-Equal $label 'stdout' 'abc' ($result.Stdout -join '|')
    Assert-EmptyStderr $label $result.Stderr
    Assert-Equal $label '$LASTEXITCODE' 0 $result.ExitCode

    # findstr exits 1 when nothing matches, so $LASTEXITCODE must follow a failing native exe too.
    $label = 'pipeline no match'
    $result = Invoke-Captured { 'abc' | findstr xyz }
    Assert-Equal $label 'stdout' '' ($result.Stdout -join '|')
    Assert-EmptyStderr $label $result.Stderr
    Assert-Equal $label '$LASTEXITCODE' 1 $result.ExitCode
}

function Test-StartProcess {
    $label = 'Start-Process'
    # The child proves it ran by writing a file. Its exit code isn't checked: Windows PowerShell's
    # Start-Process can hand back a Process with no handle when the child exits quickly, and then
    # ExitCode throws or reads empty, natively too. The call operator step checks exit codes.
    $marker = Join-Path $env:TEMP "start-process-$PID.txt"
    Remove-Item -Force $marker -ErrorAction SilentlyContinue
    Start-Process -FilePath cmd -ArgumentList '/c', "echo started-$PID>`"$marker`"" -NoNewWindow -Wait
    $seen = if (Test-Path $marker) { (Get-Content -Raw $marker).Trim() } else { '<no file>' }
    Remove-Item -Force $marker -ErrorAction SilentlyContinue
    Assert-Equal $label 'child output file' "started-$PID" $seen
}

function Test-DiagnosticsProcess {
    $label = 'Diagnostics.Process'
    $info = New-Object System.Diagnostics.ProcessStartInfo 'cmd.exe', '/c echo ok'
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $process = [System.Diagnostics.Process]::Start($info)
    # Both streams are read at once, so a full stderr pipe can't block the child.
    $stdout = $process.StandardOutput.ReadToEndAsync()
    $stderr = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit($TimeoutMs) -or -not $stdout.Wait($TimeoutMs) -or -not $stderr.Wait($TimeoutMs)) {
        Add-Failure "${label}: pid $($process.Id) still running after $TimeoutMs ms"
        $process.Kill()
        return
    }
    Assert-Equal $label 'stdout' "ok`r`n" $stdout.Result
    Assert-EmptyStderr $label ($stderr.Result -split "`r?`n")
    Assert-Equal $label 'exit code' 0 $process.ExitCode
}

function Test-Job {
    $label = 'Start-Job'
    $job = Start-Job -ScriptBlock { 6 * 7 }
    try {
        $finished = Wait-Job -Job $job -Timeout ([math]::Ceiling($TimeoutMs / 1000))
        if ($null -eq $finished) {
            Add-Failure "${label}: job still $($job.State) after $TimeoutMs ms"
            return
        }
        Assert-Equal $label 'state' 'Completed' $job.State
        Assert-Equal $label 'result' 42 ((Receive-Job -Job $job) -join '|')
    } finally {
        Remove-Job -Job $job -Force
    }
}

$watch = [System.Diagnostics.Stopwatch]::StartNew()
$steps = [ordered]@{
    'call' = { Test-CallOperator }
    'pipeline' = { Test-Pipeline }
    'start-process' = { Test-StartProcess }
    'process' = { Test-DiagnosticsProcess }
    'job' = { Test-Job }
}
if ($OnlySteps.Count -gt 0) {
    foreach ($name in @($steps.Keys)) {
        if ($OnlySteps -notcontains $name) { $steps.Remove($name) }
    }
    if ($steps.Count -ne $OnlySteps.Count) {
        [Console]::Error.WriteLine("FAIL ${Probe}: setup: unknown step in --steps $($OnlySteps -join ',')")
        exit $ExitSetupError
    }
}
foreach ($step in $steps.GetEnumerator()) {
    try {
        & $step.Value
    } catch {
        Add-Failure "$($step.Key): $($_.Exception.GetType().Name): $($_.Exception.Message)"
    }
}

[Console]::Out.WriteLine("metric elapsed_ms=$($watch.ElapsedMilliseconds)")
if ($TolerateBanner) {
    [Console]::Out.WriteLine("metric stderr_banner_lines=$script:bannerLines")
}
if ($failures.Count -gt 0) {
    foreach ($failure in $failures) {
        [Console]::Error.WriteLine("FAIL ${Probe}: $failure")
    }
    [Console]::Error.Flush()
    exit $ExitCheckFailed
}
[Console]::Out.WriteLine("ok $Probe steps=$($steps.Keys -join ',') lastexitcode=checked")
[Console]::Out.Flush()
exit 0
