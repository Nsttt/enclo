# Builds the Windows x86-64 release: one zip, the Windows counterpart of
# what scripts/release.sh makes on macOS and Linux.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\release-windows.ps1 -Linux <tree>
#
# <tree> is an unpacked Linux x86-64 release of the same commit, the
# enclo-<version>-linux-x86_64 directory. The guest is the same on both:
# its system image, the pin of its root image and its disk template are
# taken from there, so they are built once, on Linux, where their tools are.
# Everything that runs on the host is built here.
#
#   enclo-<version>-windows-x86_64\
#     LICENSE  VERSION
#     bin\enclo.exe
#     libexec\enclo-shim.exe               with krun.dll and libkrunfw.dll
#     libexec\krun.dll                     beside it, where Windows looks
#     libexec\libkrunfw.dll                for the DLLs a program loads
#     share\enclo\system.erofs             from the Linux release
#     share\enclo\rootfs.json              from the Linux release
#     share\enclo\sandbox-template.ext4.sparse
#     share\enclo\files.sha256             every file in the tree, signed
#     share\enclo\files.sha256.sig
#     share\licenses\
#
# The manifest is signed with the release key when ENCLO_RELEASE_SIGNING_KEY
# holds it, which only the release workflow has. Without it, this makes a
# key for this one build, in this process's environment only, compiles its
# public half into the binaries with ENCLO_RELEASE_PUBLIC_KEY, and signs
# with it, so a release built by hand works and trusts nothing but itself.
#
# The zip and its SHA-256 go to target\dist. Nothing is uploaded and
# nothing is tagged.

param(
    [Parameter(Mandatory = $true)][string]$Linux
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Die($message) {
    Write-Error "release-windows: $message"
    exit 1
}

# Native commands write warnings to stderr, which Windows PowerShell makes
# an error under 'Stop'. Their exit code is what is checked.
function Run([scriptblock]$command, [string]$what) {
    $ErrorActionPreference = 'Continue'
    & $command
    $code = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($code -ne 0) { Die "$what failed" }
}

$repo = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $repo
$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"$' | Select-Object -First 1).Matches[0].Groups[1].Value
$commit = (git rev-parse --short=12 HEAD).Trim()
$dirty = ''
if (git status --porcelain) {
    if ($env:ENCLO_RELEASE_DIRTY -ne '1') { Die 'the tree has changes. Commit them, or set ENCLO_RELEASE_DIRTY=1 to try this out' }
    $dirty = ' dirty'
}
$linuxShare = Join-Path $Linux 'share\enclo'
foreach ($file in 'system.erofs', 'rootfs.json', 'sandbox-template.ext4.sparse') {
    if (-not (Test-Path (Join-Path $linuxShare $file))) { Die "$Linux has no share\enclo\$file. Unpack the Linux release of this commit there" }
}
$linuxVersion = Get-Content (Join-Path $Linux 'VERSION') -TotalCount 1
if ($linuxVersion -ne "enclo $version") { Die "$Linux is $linuxVersion, not enclo $version" }

Write-Host '==> the signing key'
if (-not $env:ENCLO_RELEASE_SIGNING_KEY) {
    $seed = New-Object byte[] 32
    [System.Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($seed)
    $env:ENCLO_RELEASE_SIGNING_KEY = -join ($seed | ForEach-Object { $_.ToString('x2') })
    Run { cargo build --release --locked -q -p enclo-release } 'building enclo-release'
    $env:ENCLO_RELEASE_PUBLIC_KEY = (& target\release\enclo-release.exe key-of-env).Trim()
    Write-Host "    a key for this build only: $($env:ENCLO_RELEASE_PUBLIC_KEY.Substring(0, 16))..."
}

Write-Host '==> the VMM'
Run { powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-vmm.ps1 } 'scripts\build-vmm.ps1'
$vmm = Join-Path $repo 'guest\out\vmm\windows-x86_64'

Write-Host "==> building enclo $version at $commit$dirty"
Run { cargo build --release --locked -p enclo-cli -p enclo-shim -p enclo-release } 'the build'
$out = Join-Path $repo 'target\release'

$name = "enclo-$version-windows-x86_64"
$work = Join-Path $repo 'target\dist-build'
$stage = Join-Path $work $name
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
foreach ($dir in 'bin', 'libexec', 'share\enclo', 'share\licenses\libkrun', 'share\licenses\libkrunfw') {
    New-Item -ItemType Directory -Force (Join-Path $stage $dir) | Out-Null
}
Copy-Item LICENSE (Join-Path $stage 'LICENSE')
Set-Content -Path (Join-Path $stage 'VERSION') -Value @("enclo $version", "commit $commit$dirty")
Copy-Item (Join-Path $out 'enclo.exe') (Join-Path $stage 'bin\enclo.exe')
Copy-Item (Join-Path $out 'enclo-shim.exe') (Join-Path $stage 'libexec\enclo-shim.exe')
foreach ($dll in 'krun.dll', 'libkrunfw.dll') {
    Copy-Item (Join-Path $vmm "lib\$dll") (Join-Path $stage "libexec\$dll")
}
foreach ($file in 'system.erofs', 'rootfs.json', 'sandbox-template.ext4.sparse') {
    Copy-Item (Join-Path $linuxShare $file) (Join-Path $stage "share\enclo\$file")
}
$licenses = Join-Path $stage 'share\licenses'
Copy-Item (Join-Path $vmm 'LICENSE-libkrun') (Join-Path $licenses 'libkrun\LICENSE')
Copy-Item (Join-Path $vmm 'LICENSE-LGPL-2.1-only'), (Join-Path $vmm 'LICENSE-GPL-2.0-only') (Join-Path $licenses 'libkrunfw')
Copy-Item -Recurse (Join-Path $Linux 'share\licenses\wolfi') (Join-Path $licenses 'wolfi')
$versions = Get-Content (Join-Path $vmm 'VERSIONS')
Set-Content -Path (Join-Path $licenses 'libkrunfw\SOURCE') -Value @(
    "libkrunfw.dll in libexec\ is built here, by scripts\build-vmm.ps1, from the",
    "x86-64 kernel of the Linux library the libkrunfw project publishes:",
    "",
    "  $($versions[1])",
    "",
    "The kernel is Linux, under GPL-2.0. The source of the same libkrunfw",
    "version, which names the kernel's, is at",
    "",
    "  https://github.com/libkrun/libkrunfw/releases"
)

Write-Host '==> the manifest'
$tool = Join-Path $out 'enclo-release.exe'
$manifest = Join-Path $stage 'share\enclo\files.sha256'
Run { & $tool manifest $stage $manifest } 'writing the manifest'
Run { & $tool sign $manifest } 'signing the manifest'
Run { & $tool verify $manifest $stage } 'checking the manifest'

Write-Host '==> the zip'
$dist = Join-Path $repo 'target\dist'
New-Item -ItemType Directory -Force $dist | Out-Null
$zip = Join-Path $dist "$name.zip"
if (Test-Path $zip) { Remove-Item $zip }
Compress-Archive -Path $stage -DestinationPath $zip
$sha = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLower()
Write-Host "$zip"
Write-Host "sha256 $sha"
