#requires -Version 7.2
# Run in a fresh pwsh process. Only the diagnostic log directory survives this run.
param([switch]$RequireFullWorkspace)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$target = 'x86_64-pc-windows-msvc'
$env:RUSTUP_TOOLCHAIN = "stable-$target"
$env:CARGO_TERM_COLOR = 'never'
$env:VSLANG = '1033'
$vcHelp = 'Install Visual Studio Build Tools with Desktop development with C++, x64 tools and Windows SDK.'
$rustHelp = "Run rustup toolchain install stable-$target --profile minimal"

function Find-Tool($Name, $HelpText) {
    $tool = Get-Command $Name -CommandType Application -ErrorAction Ignore | Select-Object -First 1
    if (!$tool) { throw "Missing $Name. $HelpText" }
    Write-Host "$Name = $($tool.Source) $($tool.Version)"
}

function Invoke-Checked($Tool, [string[]]$Arguments) {
    Write-Host "> $Tool $Arguments"
    & $Tool @Arguments
    if ($LASTEXITCODE) { throw "$Tool exited with $LASTEXITCODE. See the tool inventory and output above." }
}

function Initialize-Toolchain {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
    if (!(Test-Path $vswhere)) { throw "Missing vswhere.exe. $vcHelp" }
    $vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (!$vs) { throw "No Visual C++ installation found. $vcHelp" }
    & (Join-Path $vs 'Common7/Tools/Launch-VsDevShell.ps1') -Arch amd64 -HostArch amd64 -SkipAutomaticLocation
    Write-Host "VS $vs $env:VisualStudioVersion, MSVC $env:VCToolsVersion ($env:VSCMD_ARG_HOST_ARCH -> $env:VSCMD_ARG_TGT_ARCH)"
    Write-Host "Windows SDK $env:WindowsSdkDir $env:WindowsSDKVersion"
    if (!$env:WindowsSDKVersion -or $env:VSCMD_ARG_TGT_ARCH -notin 'amd64','x64' -or
        $env:VSCMD_ARG_HOST_ARCH -notin 'amd64','x64') { throw "Expected native x64 developer shell. $vcHelp" }
    foreach ($name in 'cl.exe','link.exe','lib.exe','dumpbin.exe','rc.exe') { Find-Tool $name $vcHelp }
    foreach ($name in 'rustc.exe','cargo.exe') { Find-Tool $name $rustHelp }
    foreach ($name in 'clang.exe','lld-link.exe') { Find-Tool $name 'Install LLVM for Windows and add its bin directory to PATH.' }
    if (!(Get-Command nasm.exe -ErrorAction Ignore)) {
        $env:PATH = (Join-Path $env:ProgramFiles 'NASM'),$env:PATH -join [IO.Path]::PathSeparator
    }
    Find-Tool nasm.exe 'Install NASM for the locked aws-lc-sys build (choco install nasm).'
    Find-Tool cmake.exe 'Install CMake for native dependency builds and add its bin directory to PATH.'
    foreach ($tool in 'cargo.exe','clang.exe','lld-link.exe','nasm.exe','cmake.exe') {
        Invoke-Checked $tool @('--version')
    }
    $script:rust = Invoke-Checked rustc.exe @('-vV')
    Write-Host ($script:rust -join "`n")
    if ($script:rust -notcontains "host: $target") { throw "Expected rustc host $target. $rustHelp" }
}

function Test-NativeLink {
    @'
#![no_std]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! { loop {} }
#[unsafe(no_mangle)]
pub extern "C" fn rust_answer() -> i32 { 42 }
'@ | Set-Content 'rust probe.rs'
    @'
_Static_assert(sizeof(void*) == 8 && sizeof(long) == 4, "expected LLP64");
extern int rust_answer(void);
int clang_answer(void) { return rust_answer(); }
'@ | Set-Content 'clang probe.c'
    @'
#include <windows.h>
#include <stdio.h>
int clang_answer(void);
int main(void) {
    if (!GetCurrentProcessId() || clang_answer() != 42) return 1;
    puts("MSVC + SDK + Clang + Rust OK");
    return 0;
}
'@ | Set-Content 'host probe.c'
    Invoke-Checked rustc.exe @('--target',$target,'--crate-type=staticlib','--crate-name=probe','-Cpanic=abort','rust probe.rs','-o','rust probe.lib')
    Invoke-Checked clang.exe @("--target=$target",'-ffreestanding','-c','clang probe.c','-o','clang probe.obj')
    Invoke-Checked cl.exe @('/c','/MT','host probe.c','/Fohost probe.obj')
    Invoke-Checked lld-link.exe @('/machine:x64','/out:linked probe.exe','host probe.obj','clang probe.obj','rust probe.lib','kernel32.lib')
    foreach ($file in 'rust probe.lib','clang probe.obj','host probe.obj','linked probe.exe') {
        $machine = Invoke-Checked dumpbin.exe @('/headers',$file) | Select-String '8664 machine' | Sort-Object Line -Unique
        if (!$machine) { throw "$file is missing the x64 COFF machine type (0x8664)." }
        Write-Host "$file $machine"
    }
    Invoke-Checked (Join-Path $PWD 'linked probe.exe') @()
}

if (!$IsWindows -or [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'X64' -or
    [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture -ne 'X64') {
    throw 'Run with x64 PowerShell 7 on a native x64 Windows host.'
}
Push-Location (Split-Path $PSScriptRoot)
$logs = New-Item -ItemType Directory -Force -Path 'target/windows-diagnostics'
$scratch = New-Item -ItemType Directory -Path (Join-Path ([IO.Path]::GetTempPath()) ([IO.Path]::GetRandomFileName()))
Start-Transcript -Path (Join-Path $logs 'inventory.txt') | Out-Null
try {
    Write-Host "Image $env:ImageOS $env:ImageVersion, runner $env:RUNNER_OS $env:RUNNER_ARCH"
    Write-Host "$([Runtime.InteropServices.RuntimeInformation]::OSDescription) x64, PowerShell $($PSVersionTable.PSVersion)"
    foreach ($pass in 'first','warm') {
        $watch = [Diagnostics.Stopwatch]::StartNew()
        Initialize-Toolchain
        Write-Host "$pass initialization ms = $($watch.ElapsedMilliseconds)"
    }
    Push-Location (New-Item -ItemType Directory -Path (Join-Path $scratch 'Trout native probe'))
    try { Test-NativeLink } finally { Pop-Location }

    # Job-local only. Never restore compiled products from another target or checkout.
    $lock = (Get-FileHash Cargo.lock).Hash
    $identity = "$target $rust $lock"
    $digest = [Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($identity))
    $key = [Convert]::ToHexString($digest).Substring(0, 16)
    $env:CARGO_TARGET_DIR = Join-Path $scratch $key
    Write-Host "Build directory $env:CARGO_TARGET_DIR, key inputs $identity"
    $base = @('check','--locked','--target',$target)
    # After #247 lands, even a recurrence of the old ABI errors must fail.
    $strict = $RequireFullWorkspace -or (Test-Path 'crates/trout-rt-abi/src/console/windows.rs')
    foreach ($pass in 'first','warm') {
        $log = Join-Path $logs "$pass.log"
        $watch = [Diagnostics.Stopwatch]::StartNew()
        Write-Host "> cargo $base --workspace --keep-going --message-format=short"
        & cargo.exe @base --workspace --keep-going --message-format=short 2>&1 |
            ForEach-Object { "$_" } | Tee-Object -FilePath $log
        $status = $LASTEXITCODE
        Write-Host "$pass workspace check ms = $($watch.ElapsedMilliseconds), exit = $status"
        & (Join-Path $PSScriptRoot 'windows-blockers.ps1') -Log $log -Status $status -RequireFullWorkspace:$strict
    }

    # Require the host runtime independently of CLI bundling.
    Invoke-Checked cargo.exe ($base + @('-p','trout-syntax','-p','trout-core','-p','trout-kernel',
        '-p','trout-check','-p','trout-db','-p','trout-lir','-p','trout-verify','-p','trout-runtime'))
    # Keep a standalone native dependency check in the inventory.
    Invoke-Checked cargo.exe ($base + @('-p','aws-lc-sys'))
} finally {
    Stop-Transcript | Out-Null
    Remove-Item -LiteralPath $scratch -Force -Recurse
    Pop-Location
}
