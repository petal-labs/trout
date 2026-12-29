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
        'crates\trout-runtime\src\network.rs:10:5: error[E0432]: unresolved import `mio::unix`',
        'crates/trout-runtime/src/services.rs:30:36: error[E0433]: could not find `fd` in `os`',
        'crates/trout-runtime/src/network.rs:836:38: error[E0599]: no method named `as_raw_fd`',
        'error: could not compile `trout-runtime` (lib) due to 3 previous errors'
    )
    $cli = 'error: failed to run custom build command for `trout-cli v0.2.0`'
    Test-Report @('Finished') 0 $false $true
    Test-Report $known 101 $false
    Test-Report ($known + $cli + '  failed to build libtrout_rt.a') 101 $false
    Test-Report ($known + $cli) 101 $true
    Test-Report ($known + 'crates/trout-runtime/src/network.rs:11:3: error[E0308]: mismatched types') 101 $true
    Test-Report ($known + 'error: failed to run custom build command for `aws-lc-sys v0.48.0`') 101 $true
    Test-Report @('error: lockfile needs updating') 101 $true
    Test-Report $known 1 $true
    Test-Report $known 101 $true $true
} finally {
    Remove-Item -LiteralPath $log,"$log.blockers.txt" -ErrorAction SilentlyContinue
}
