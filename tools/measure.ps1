[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateRange(1, 2147483647)]
    [int]$ProcessId,
    [ValidateRange(2, 3600)]
    [int]$Seconds = 30,
    [string]$Csv
)

$ErrorActionPreference = 'Stop'
$taskProcess = Get-Process -Id $ProcessId
$taskProcess.Refresh()
$taskInitialCpu = $taskProcess.TotalProcessorTime.TotalSeconds
$taskClock = [System.Diagnostics.Stopwatch]::StartNew()
$taskSamples = [System.Collections.Generic.List[object]]::new()
$taskPrivateWorkingSetSamples = [System.Collections.Generic.List[double]]::new()

# Task Manager's Memory column is the private working set. The Process V2
# counter exposes the same value as "Working Set - Private".
$taskProcessInstance = $null
try {
    $taskProcessInstance = (Get-Counter -Counter '\Process V2(*)\Process ID' -ErrorAction Stop).CounterSamples |
        Where-Object { [int]$_.CookedValue -eq $ProcessId } |
        Select-Object -First 1 -ExpandProperty InstanceName
} catch {
    $taskProcessInstance = $null
}

for ($taskIndex = 0; $taskIndex -lt $Seconds; $taskIndex++) {
    Start-Sleep -Seconds 1
    $taskProcess.Refresh()
    if ($taskProcess.HasExited) { throw 'The measured process exited.' }
    $taskPrivateWorkingSetMiB = $null
    if ($taskProcessInstance) {
        # The performance counter provider occasionally drops a sample while a
        # process is resizing; retry once before recording a gap.
        for ($taskAttempt = 0; $taskAttempt -lt 2 -and $null -eq $taskPrivateWorkingSetMiB; $taskAttempt++) {
            try {
                $taskPrivateWorkingSetMiB = (Get-Counter -Counter "\Process V2($taskProcessInstance)\Working Set - Private" -ErrorAction Stop).CounterSamples[0].CookedValue / 1MB
            } catch {
                $taskPrivateWorkingSetMiB = $null
                Start-Sleep -Milliseconds 150
            }
        }
        if ($null -ne $taskPrivateWorkingSetMiB) {
            $taskPrivateWorkingSetSamples.Add($taskPrivateWorkingSetMiB)
        }
    }
    $taskSamples.Add([pscustomobject]@{
        ElapsedSeconds = [Math]::Round($taskClock.Elapsed.TotalSeconds, 3)
        WorkingSetMiB = $taskProcess.WorkingSet64 / 1MB
        WorkingSetPrivateMiB = $taskPrivateWorkingSetMiB
        PrivateMiB = $taskProcess.PrivateMemorySize64 / 1MB
        CpuSeconds = $taskProcess.TotalProcessorTime.TotalSeconds
        Threads = $taskProcess.Threads.Count
        Handles = $taskProcess.HandleCount
    })
}

$taskClock.Stop()
$taskCpuDelta = $taskProcess.TotalProcessorTime.TotalSeconds - $taskInitialCpu
$taskWorkingSet = $taskSamples | Measure-Object -Property WorkingSetMiB -Average -Maximum
$taskPrivate = $taskSamples | Measure-Object -Property PrivateMiB -Average -Maximum
$taskPrivateWorkingSet = if ($taskPrivateWorkingSetSamples.Count -gt 0) {
    $taskPrivateWorkingSetSamples | Measure-Object -Average -Maximum
} else {
    $null
}

if ($Csv) { $taskSamples | Export-Csv -LiteralPath $Csv -NoTypeInformation }

[pscustomobject]@{
    ProcessId = $ProcessId
    ElapsedSeconds = [Math]::Round($taskClock.Elapsed.TotalSeconds, 2)
    WorkingSetMeanMiB = [Math]::Round($taskWorkingSet.Average, 2)
    WorkingSetPeakMiB = [Math]::Round($taskWorkingSet.Maximum, 2)
    WorkingSetPrivateMeanMiB = if ($taskPrivateWorkingSet) { [Math]::Round($taskPrivateWorkingSet.Average, 2) } else { $null }
    WorkingSetPrivatePeakMiB = if ($taskPrivateWorkingSet) { [Math]::Round($taskPrivateWorkingSet.Maximum, 2) } else { $null }
    PrivateMeanMiB = [Math]::Round($taskPrivate.Average, 2)
    PrivatePeakMiB = [Math]::Round($taskPrivate.Maximum, 2)
    CpuSeconds = [Math]::Round($taskCpuDelta, 4)
    CpuPercentOfMachine = [Math]::Round(100 * $taskCpuDelta / $taskClock.Elapsed.TotalSeconds / [Environment]::ProcessorCount, 4)
    CpuPercentOfOneCore = [Math]::Round(100 * $taskCpuDelta / $taskClock.Elapsed.TotalSeconds, 4)
    ThreadsAtEnd = $taskProcess.Threads.Count
    HandlesAtEnd = $taskProcess.HandleCount
}
