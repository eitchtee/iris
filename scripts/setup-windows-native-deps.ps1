<#
.SYNOPSIS
Installs the native libraries that iris-voxl's optional features need on Windows.

.DESCRIPTION
The default build needs none of this. Run it once, from any directory, before:

    cargo build -p iris-voxl --features x264,opus-audio

It installs LLVM with winget (bindgen needs libclang.dll), clones vcpkg if it is missing, and
builds x264, libyuv and Opus with it. The first run takes a while. Requires git and the Visual
Studio "Desktop development with C++" workload.

It then saves VCPKG_ROOT, VCPKGRS_TRIPLET and LIBCLANG_PATH to your user environment. Open a
new terminal afterwards so cargo sees them.

.PARAMETER VcpkgRoot
Where vcpkg is, or where to clone it. Defaults to VCPKG_ROOT, then %USERPROFILE%\vcpkg.

.PARAMETER LibClangPath
A folder that already has libclang.dll; skips installing LLVM.

.PARAMETER NoPersist
Set the variables for this PowerShell session only.
#>
[CmdletBinding()]
param(
    [string]$VcpkgRoot = $(if ($env:VCPKG_ROOT) { $env:VCPKG_ROOT } else { "$env:USERPROFILE\vcpkg" }),
    [string]$LibClangPath,
    [switch]$NoPersist
)

$ErrorActionPreference = 'Stop'
# Static libraries on the dynamic C runtime, which is what Rust's MSVC target uses.
$triplet = 'x64-windows-static-md'

function Assert-ExitCode([string]$What) {
    if ($LASTEXITCODE -ne 0) { throw "$What failed with exit code $LASTEXITCODE" }
}

if (-not $LibClangPath) {
    $LibClangPath = "$env:ProgramFiles\LLVM\bin"
    if (-not (Test-Path "$LibClangPath\libclang.dll")) {
        winget install --exact --id LLVM.LLVM --accept-package-agreements --accept-source-agreements
        Assert-ExitCode 'Installing LLVM'
    }
}
if (-not (Test-Path "$LibClangPath\libclang.dll")) { throw "No libclang.dll in $LibClangPath" }

if (-not (Test-Path "$VcpkgRoot\bootstrap-vcpkg.bat")) {
    git clone https://github.com/microsoft/vcpkg $VcpkgRoot
    Assert-ExitCode 'Cloning vcpkg'
}
if (-not (Test-Path "$VcpkgRoot\vcpkg.exe")) {
    & "$VcpkgRoot\bootstrap-vcpkg.bat" -disableMetrics
    Assert-ExitCode 'Bootstrapping vcpkg'
}
# --vcpkg-root wins over a VCPKG_ROOT that Visual Studio's developer prompt may have set.
& "$VcpkgRoot\vcpkg.exe" install x264 libyuv opus --triplet $triplet --vcpkg-root $VcpkgRoot
Assert-ExitCode 'vcpkg install'

$vars = @{ VCPKG_ROOT = $VcpkgRoot; VCPKGRS_TRIPLET = $triplet; LIBCLANG_PATH = $LibClangPath }
foreach ($name in $vars.Keys) {
    Set-Item "env:$name" $vars[$name]
    if (-not $NoPersist) { [Environment]::SetEnvironmentVariable($name, $vars[$name], 'User') }
    Write-Host "$name=$($vars[$name])"
}
Write-Host 'Ready: cargo test -p iris-voxl --features x264,opus-audio'
