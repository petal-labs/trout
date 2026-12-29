# Record Cargo's uncolored --message-format=short diagnostics. Every crate
# must compile now that the native host runtime and Win32 ABI are available.
param(
    [Parameter(Mandatory)][string]$Log,
    [Parameter(Mandatory)][int]$Status,
    [switch]$RequireFullWorkspace # Accepted for compatibility. All checks are strict.
)
$ErrorActionPreference = 'Stop'
$report = "$Log.blockers.txt"
$lines = Get-Content -LiteralPath $Log
$blockers = @($lines | Where-Object {
    $_ -match '^(error(\[\w+\])?:|\S.*:\d+:\d+: error(\[\w+\])?:)'
})
$failed = $Status -ne 0 -or $blockers.Count -gt 0
if (!$blockers) {
    $blockers = if ($failed) { "Cargo exited with status $Status. Inspect $Log." }
                else { 'No workspace compilation blockers.' }
}
$blockers | Set-Content -LiteralPath $report
$blockers | ForEach-Object { Write-Host $_ }
if ($env:GITHUB_STEP_SUMMARY) {
    @("### Windows check — $([IO.Path]::GetFileName($Log)) (exit $Status)",'~~~') +
        $blockers + @('~~~') | Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY
}
if ($failed) {
    throw "Windows workspace check failed. See $report"
}
