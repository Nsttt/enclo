# Builds the VMM for Windows x86-64 from pinned sources: libkrun 2, which
# runs VMs on the Windows Hypervisor Platform, and libkrunfw.dll, which
# holds the guest kernel. The Windows counterpart of build-vmm.sh, with the
# same pins.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-vmm.ps1
#
# The result is guest\out\vmm\windows-x86_64\lib: krun.dll, its import
# library krun.lib, which enclo-vmm's build script finds there, and
# libkrunfw.dll. Both DLLs go beside the executables that use them.
#
# Needs Rust for x86_64-pc-windows-msvc, the Visual Studio Build Tools with
# the C++ workload, and LLVM's clang 19 or newer in C:\Program Files\LLVM or
# on PATH:
#
#   winget install Microsoft.VisualStudio.2022.BuildTools LLVM.LLVM
#
# libkrunfw publishes no Windows build and no x86-64 kernel bundle, so the
# guest kernel is taken out of its Linux library for x86-64, the one
# build-vmm.sh installs on Linux: the bytes of its KERNEL_BUNDLE, at the
# file offset below, checked against their SHA-256, and wrapped into a DLL
# by scripts\libkrunfw-windows.c. So Windows boots the kernel Linux x86-64
# sandboxes boot.
#
# libkrun is built with scripts\libkrun-windows-hangup.patch applied, which
# says why. It needs git on PATH to apply it.

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$LibkrunCommit = '737df7fd84b9d1cbdbe1be602969af478e80cc25'
$LibkrunSha256 = '98d2f56d38d52a77ce08678f0df1a60842a8f6761875468f7f4e676d30e51e1e'
$LibkrunfwVersion = '6.0.0'
$LibkrunfwSha256 = 'fdc1ff9ea506d20f1334af4fe64ba20f5a8dedeccbfacaf5fc8b030cb0465fe0'
$LibkrunfwSourceSha256 = '1844142c8f79beac0dd47ae700b8a3d756d4d5d2338f9f53967c419d1e7ff4c7'
# Where KERNEL_BUNDLE is in lib/x86_64-linux-gnu/libkrunfw.so.6.0.0, from
# its dynamic symbol table, and what krunfw_get_kernel says of it.
$KernelOffset = 131072
$KernelSize = 23986176
$KernelLoad = '0x1000000'
$KernelEntry = '0x24c9b70'
$KernelSha256 = '28ff93d43585ebb02f9df8521c02386c7c7c6faebbf7ee2e74dc4b2af0be59cf'

function Die($message) {
    Write-Error "build-vmm: $message"
    exit 1
}

function Fetch($url, $file, $expected) {
    if ((Test-Path $file) -and ((Get-FileHash -Algorithm SHA256 $file).Hash.ToLower() -eq $expected)) {
        return
    }
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile "$file.tmp"
    $actual = (Get-FileHash -Algorithm SHA256 "$file.tmp").Hash.ToLower()
    if ($actual -ne $expected) {
        Die "$(Split-Path -Leaf $file) has sha256 $actual, expected $expected"
    }
    Move-Item -Force "$file.tmp" $file
}

$repo = Resolve-Path (Join-Path $PSScriptRoot '..')
$cache = Join-Path $repo 'guest\out\cache'
$out = Join-Path $repo 'guest\out\vmm\windows-x86_64'
New-Item -ItemType Directory -Force $cache, (Join-Path $out 'lib') | Out-Null

foreach ($tool in 'cargo', 'tar', 'git') {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { Die "$tool not found" }
}
$clang = Get-Command clang -ErrorAction SilentlyContinue
if (-not $clang -and (Test-Path 'C:\Program Files\LLVM\bin\clang.exe')) {
    $env:Path = "C:\Program Files\LLVM\bin;$env:Path"
    $clang = Get-Command clang
}
if (-not $clang) { Die 'clang not found. Install LLVM: winget install LLVM.LLVM' }

Write-Host "==> libkrun 2.0.0 at $($LibkrunCommit.Substring(0, 12)), from source"
$source = Join-Path $cache "libkrun-$LibkrunCommit.tar.gz"
Fetch "https://github.com/libkrun/libkrun/archive/$LibkrunCommit.tar.gz" $source $LibkrunSha256
$build = Join-Path $cache "libkrun-$LibkrunCommit"
if (-not (Test-Path (Join-Path $build 'Cargo.toml'))) {
    tar -xzf $source -C $cache
    if ($LASTEXITCODE -ne 0) { Die "could not unpack $source" }
}
# Applied once: a source it is already in reverses cleanly. Windows
# PowerShell makes a native command's stderr an error under 'Stop', and the
# check that finds the patch missing says so on stderr.
# The source has no repository of its own and sits inside enclo's, which
# git would find and then skip every hunk outside it, so the search for a
# repository stops at the source's parent. The patched line is looked for
# afterwards all the same.
$patch = Join-Path $repo 'scripts\libkrun-windows-hangup.patch'
$env:GIT_CEILING_DIRECTORIES = $cache
$ErrorActionPreference = 'Continue'
git -C $build apply --check --reverse $patch 2>&1 | Out-Null
$applied = $LASTEXITCODE -eq 0
if (-not $applied) { git -C $build apply $patch }
$failed = $LASTEXITCODE -ne 0
$ErrorActionPreference = 'Stop'
Remove-Item Env:\GIT_CEILING_DIRECTORIES
if ($failed) { Die "could not apply $(Split-Path -Leaf $patch)" }
$epoll = Join-Path $build 'src\utils\src\windows\epoll.rs'
if (-not (Select-String -Quiet -SimpleMatch 'FD_CLOSE_BIT' $epoll)) {
    Die "$(Split-Path -Leaf $patch) is not in $epoll"
}
# Keeps this machine's paths out of the library's panic messages. Encoded,
# one flag per field, because Cargo splits RUSTFLAGS on spaces and a path
# can hold one.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
$env:CARGO_ENCODED_RUSTFLAGS = @(
    "--remap-path-prefix=$cargoHome\registry\src=/cargo",
    "--remap-path-prefix=$cargoHome\git\checkouts=/cargo-git",
    "--remap-path-prefix=$build=/libkrun"
) -join [char]0x1f
Push-Location $build
try {
    cargo build --release --locked -p libkrun --features ffi,blk,net
    if ($LASTEXITCODE -ne 0) { Die 'the libkrun build failed' }
} finally {
    Pop-Location
    Remove-Item Env:\CARGO_ENCODED_RUSTFLAGS
}
$release = Join-Path $build 'target\release'
Copy-Item -Force (Join-Path $release 'krun.dll') (Join-Path $out 'lib\krun.dll')
Copy-Item -Force (Join-Path $release 'krun.dll.lib') (Join-Path $out 'lib\krun.lib')
Copy-Item -Force (Join-Path $build 'LICENSE') (Join-Path $out 'LICENSE-libkrun')

Write-Host "==> libkrunfw $LibkrunfwVersion, the x86-64 kernel of its Linux library"
$fwTarball = Join-Path $cache "libkrunfw-$LibkrunfwVersion-x86_64.tgz"
Fetch "https://github.com/libkrun/libkrunfw/releases/download/v$LibkrunfwVersion/libkrunfw-x86_64.tgz" $fwTarball $LibkrunfwSha256
$fw = Join-Path $cache "libkrunfw-$LibkrunfwVersion-x86_64"
if (Test-Path $fw) { Remove-Item -Recurse -Force $fw }
New-Item -ItemType Directory $fw | Out-Null
tar -xzf $fwTarball -C $fw
if ($LASTEXITCODE -ne 0) { Die "could not unpack $fwTarball" }
$so = Join-Path $fw "lib\x86_64-linux-gnu\libkrunfw.so.$LibkrunfwVersion"
if (-not (Test-Path $so)) { Die "$(Split-Path -Leaf $fwTarball) does not hold the library where it is expected" }

$bytes = [IO.File]::ReadAllBytes($so)
if ($bytes.Length -lt $KernelOffset + $KernelSize) { Die "$so is smaller than the kernel it should hold" }
$kernel = New-Object byte[] $KernelSize
[Array]::Copy($bytes, $KernelOffset, $kernel, 0, $KernelSize)
$kernelFile = Join-Path $fw 'kernel.bin'
[IO.File]::WriteAllBytes($kernelFile, $kernel)
$actual = (Get-FileHash -Algorithm SHA256 $kernelFile).Hash.ToLower()
if ($actual -ne $KernelSha256) { Die "the kernel taken from $so has sha256 $actual, expected $KernelSha256" }

Copy-Item -Force (Join-Path $repo 'scripts\libkrunfw-windows.c') (Join-Path $fw 'libkrunfw.c')
Push-Location $fw
try {
    # No C runtime and no entry point: the library is data and two functions.
    & $clang.Source --target=x86_64-pc-windows-msvc -std=c23 -O2 -shared -nostdlib -fuse-ld=lld `
        '-Wl,/NOENTRY' "-DKERNEL_LOAD=$KernelLoad" "-DKERNEL_ENTRY=$KernelEntry" "-DKERNEL_SIZE=$KernelSize" `
        -o libkrunfw.dll libkrunfw.c
    if ($LASTEXITCODE -ne 0) { Die 'clang could not build libkrunfw.dll' }
} finally {
    Pop-Location
}
Copy-Item -Force (Join-Path $fw 'libkrunfw.dll') (Join-Path $out 'lib\libkrunfw.dll')

# The licences, which the Linux library comes without, are in the source
# of the same tag.
$fwSource = Join-Path $cache "libkrunfw-$LibkrunfwVersion-source.tar.gz"
Fetch "https://github.com/libkrun/libkrunfw/archive/refs/tags/v$LibkrunfwVersion.tar.gz" $fwSource $LibkrunfwSourceSha256
foreach ($licence in 'LICENSE-LGPL-2.1-only', 'LICENSE-GPL-2.0-only') {
    tar -xzf $fwSource -C $cache "libkrunfw-$LibkrunfwVersion/$licence"
    Copy-Item -Force (Join-Path $cache "libkrunfw-$LibkrunfwVersion\$licence") (Join-Path $out $licence)
}

Set-Content -Path (Join-Path $out 'VERSIONS') -Value @(
    "libkrun 2.0.0 ($LibkrunCommit, with libkrun-windows-hangup.patch)",
    "libkrunfw $LibkrunfwVersion (x86-64 kernel $KernelSha256)"
)
Write-Host "==> $out\lib"
Get-ChildItem (Join-Path $out 'lib') | ForEach-Object { Write-Host "    $($_.Name)" }
