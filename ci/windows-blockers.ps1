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
# #248 removes the Unix descriptor blocker. Only the exact diagnostics of
# the unported ABI can be reported until the parallel #247 branch lands.
$expected = @(
    'crates/trout-rt-abi/src/console.rs:7:1: error: the console runtime needs a POSIX or wasi-libc C library',
    'crates/trout-rt-abi/src/memory.rs:45:60: error[E0425]: cannot find value `ANON` in this scope: not found in this scope',
    'crates/trout-rt-abi/src/console.rs:41:20: error[E0308]: mismatched types: expected `i32`, found `()`'
)
$seen = @()
$cli = $false
$blockers = foreach ($line in $lines) {
    $normalized = $line.Replace('\','/')
    if ($normalized -cin $expected) {
        $seen += $normalized
        "trout-rt-abi #247 | Win32 console and guarded mappings | $line"
    } elseif ($line -match '^error: failed to run custom build command for `trout-cli ') {
        $cli = $true
        "trout-cli #251 | remove when the nested native archive builds and bundles on MSVC | $line"
    } elseif ($line -match '^error: could not compile `trout-rt-abi` \(lib\) due to 3 previous errors') {
        continue
    } elseif ($line -match '^(error(\[\w+\])?:|\S.*:\d+:\d+: error(\[\w+\])?:)') {
        $unexpected = $true
        "Unclassified failure (blocking) | $line"
    }
}
$abi = ($seen.Count -eq $expected.Count -and !($expected | Where-Object { $_ -cnotin $seen }))
if ($cli -and (!$abi -or !($lines -match 'failed to build trout_rt\.lib'))) {
    $unexpected = $true
    $blockers = @($blockers) + 'trout-cli failed independently of the known ABI build failure.'
}
if ($Status -ne 0 -and ($Status -ne 101 -or !$abi)) {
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
