# Parse Cargo's uncolored --message-format=short output. Only known failures
# may be diagnostic during #244. Keep the full compiler logs alongside this list.
param(
    [Parameter(Mandatory)][string]$Log,
    [Parameter(Mandatory)][int]$Status,
    [switch]$RequireFullWorkspace
)
$ErrorActionPreference = 'Stop'
$report = "$Log.blockers.txt"
$lines = Get-Content -LiteralPath $Log
$unexpected = $false
$runtime = $false
$cli = $false
$blockers = foreach ($line in $lines) {
    $normalized = $line.Replace('\','/')
    if ($normalized -match '^crates/trout-runtime/src/(network|services)\.rs:\d+:\d+: error\[E(0432|0433|0599)\].*(::fd|\x60fd\x60|as_raw_fd|mio::unix)') {
        $runtime = $true
        "trout-runtime #249 | remove when socket and signal registration no longer require Unix descriptors | $line"
    } elseif ($line -match '^error: failed to run custom build command for `trout-cli ') {
        $cli = $true
        "trout-cli #251 | remove when the nested native archive builds and bundles on MSVC | $line"
    } elseif ($line -match '^error: could not compile `trout-runtime` ' -and $runtime) {
        continue
    } elseif ($line -match '^(error(\[\w+\])?:|\S.*:\d+:\d+: error(\[\w+\])?:)') {
        $unexpected = $true
        "Unclassified failure (blocking) | $line"
    }
}
if ($cli -and (!$runtime -or !($lines -match 'failed to build libtrout_rt\.a'))) {
    $unexpected = $true
    $blockers = @($blockers) + 'trout-cli failed independently of the known runtime build failure.'
}
if ($Status -ne 0 -and ($Status -ne 101 -or !$runtime)) {
    $unexpected = $true
    $blockers = @($blockers) + "Unrecognized cargo failure (exit $Status). Inspect $Log."
}
if (!$blockers) { $blockers = 'No workspace compilation blockers.' }
$blockers | Set-Content -LiteralPath $report
$blockers | ForEach-Object { Write-Host $_ }
if ($env:GITHUB_STEP_SUMMARY) {
    @("### Windows check — $([IO.Path]::GetFileName($Log)) (exit $Status)",'~~~') +
        $blockers + @('~~~') | Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY
}
if ($unexpected -or ($RequireFullWorkspace -and $Status)) {
    throw "Windows workspace check failed. See $report"
}
if ($Status) { Write-Warning "Known Windows portability blockers in $report" }
