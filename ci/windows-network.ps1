#requires -Version 7.2
# Diagnostic samples only. The native runtime tests gate correctness.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$exe = (Resolve-Path 'target/debug/examples/network_replay.exe').Path
Get-FileHash $exe
netsh int ipv4 show dynamicport tcp

function Measure-Idle([int]$Pairs) {
    $log = New-TemporaryFile
    try {
        $process = Start-Process -FilePath $exe -ArgumentList "$Pairs", '3000' -PassThru -NoNewWindow -RedirectStandardOutput $log.FullName
        $samples = while (!$process.WaitForExit(100)) {
            $process.Refresh()
            if ($process.HasExited) { break }
            [pscustomobject]@{
                At = [DateTime]::Now
                Handles = $process.HandleCount
                CpuMs = $process.TotalProcessorTime.TotalMilliseconds
                PrivateBytes = $process.PrivateMemorySize64
            }
        }
        $process.WaitForExit()
        Get-Content $log.FullName | Write-Host
        if ($process.ExitCode) { throw "Idle workload exited with $($process.ExitCode)" }
        # The last operation is a three-second idle interval followed by teardown.
        # Exclude interpreter startup and the first/last part of that interval.
        $idle = @($samples | Where-Object {
            $remaining = ($process.ExitTime - $_.At).TotalSeconds
            $remaining -gt 0.75 -and $remaining -lt 2.25
        })
        if ($idle.Count -lt 2) { throw 'No usable idle samples' }
        $cpuMs = $idle[-1].CpuMs - $idle[0].CpuMs
        $wallMs = ($idle[-1].At - $idle[0].At).TotalMilliseconds
        $peak = ($samples | Measure-Object Handles -Maximum).Maximum
        $bytes = ($idle | Measure-Object PrivateBytes -Average).Average
        Write-Host "pairs=$Pairs sampled_peak_handles=$peak cpu_ms=$cpuMs wall_ms=$wallMs idle_private_bytes=$bytes"
        return $bytes
    } finally {
        Remove-Item $log.FullName
        if ($process) { $process.Dispose() }
    }
}

try {
    $env:TROUT_NETWORK_WORKLOAD = 'spawn_completions'
    & $exe 500
    $env:TROUT_NETWORK_WORKLOAD = 'channel_pingpong'
    & $exe cap1 500
    $env:TROUT_NETWORK_WORKLOAD = 'timers_loop'
    & $exe 100 1000000
    $env:TROUT_NETWORK_WORKLOAD = 'cancel_teardown'
    & $exe 100
    $env:TROUT_NETWORK_WORKLOAD = 'idle_sockets'
    $base = Measure-Idle 1
    $loaded = Measure-Idle 128
    Write-Host "estimated_private_bytes_per_additional_loopback_pair=$(($loaded - $base) / 127)"
} finally {
    Remove-Item Env:TROUT_NETWORK_WORKLOAD -ErrorAction Ignore
}
