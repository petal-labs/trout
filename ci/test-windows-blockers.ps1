$ErrorActionPreference = 'Stop'
$log = [IO.Path]::GetTempFileName()
$env:GITHUB_STEP_SUMMARY = $null
function Test-Report([string[]]$Lines, $Status, $ExpectFailure, $Strict = $false) {
    $Lines | Set-Content -LiteralPath $log
    $failed = $false
    try {
        & (Join-Path $PSScriptRoot 'windows-blockers.ps1') -Log $log -Status $Status -RequireFullWorkspace:$Strict
    } catch {
        if ($_.Exception.Message -notlike 'Windows workspace check failed*') { throw }
        $failed = $true
    }
    if ($failed -ne $ExpectFailure) { throw "Unexpected gate result for $Lines" }
}
try {
    $known = @(
        'crates\trout-rt-abi\src\console.rs:7:1: error: the console runtime needs a POSIX or wasi-libc C library',
        'crates/trout-rt-abi/src/memory.rs:45:60: error[E0425]: cannot find value `ANON` in this scope: not found in this scope',
        'crates/trout-rt-abi/src/console.rs:41:20: error[E0308]: mismatched types: expected `i32`, found `()`',
        'error: could not compile `trout-rt-abi` (lib) due to 3 previous errors'
    )
    Test-Report @('crates/trout-runtime/src/network.rs:10:5: error[E0432]: unresolved import `mio::unix`') 101 $true
    Test-Report $known[0..1] 101 $true
    Test-Report ($known + 'crates/trout-rt-abi/src/console.rs:43:20: error[E0308]: mismatched types') 101 $true
    $cli = 'error: failed to run custom build command for `trout-cli v0.2.0`'
    Test-Report @('Finished') 0 $false
    Test-Report @('Finished') 0 $false $true
    Test-Report @('No compiler diagnostics') 101 $true
    Test-Report $known 0 $true
    Test-Report $known 101 $true
    Test-Report ($known + $cli + '  failed to build trout_rt.lib') 101 $true
    Test-Report ($known + $cli) 101 $true
    Test-Report ($known + 'crates/trout-runtime/src/network.rs:11:3: error[E0308]: mismatched types') 101 $true
    Test-Report ($known + 'error: failed to run custom build command for `aws-lc-sys v0.48.0`') 101 $true
    Test-Report @('error: lockfile needs updating') 101 $true
    Test-Report $known 1 $true
    Test-Report $known 101 $true $true
} finally {
    Remove-Item -LiteralPath $log,"$log.blockers.txt" -ErrorAction SilentlyContinue
}
