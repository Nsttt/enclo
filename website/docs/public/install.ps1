# Installs enclo, microVM sandboxes for AI agent harnesses, on Windows x86-64.
# In PowerShell:
#
#   irm https://enclo.nstlopez.com/install.ps1 | iex
#
# $env:ENCLO_VERSION installs that release, not the latest, and
# $env:ENCLO_INSTALL_DIR installs under that directory, not
# %LOCALAPPDATA%\Programs\enclo.
#
# It downloads the release from GitHub, checks it against the release's
# SHA256SUMS, and lays it out the way the Linux release installs itself:
#
#   <dir>\<version>\       the release
#   <dir>\current          a junction to the version installed last
#   <dir>\current\bin      on your user PATH
#
# It needs no administrator. Installing again with another version puts it
# beside the old one and moves the junction, so a running enclo keeps its
# files. Sandboxes live in %USERPROFILE%\.enclo, which enclo makes on first
# use.
#
# Sandboxes need the Windows Hypervisor Platform, which an administrator
# turns on once; this says how if it is off. Apple silicon Macs and Linux
# x86-64 install with https://enclo.nstlopez.com/install.sh.

# Everything runs inside this function, which is called on the last line:
# `iex` runs the script in your session, and the function keeps its settings
# out of it, and an error ends the function and not your PowerShell window.
function Install-Enclo {
    $ErrorActionPreference = 'Stop'
    # The progress bar makes Windows PowerShell 5.1 download many times slower.
    $ProgressPreference = 'SilentlyContinue'

    $Releases = 'https://github.com/Nsttt/homebrew-enclo/releases'
    $Platform = 'windows-x86_64'

    if ($PSVersionTable.PSEdition -eq 'Core' -and -not $IsWindows) {
        throw 'This installer is for Windows. On macOS and Linux run: curl -fsSL https://enclo.nstlopez.com/install.sh | sh'
    }
    # A 32-bit PowerShell on 64-bit Windows reports x86 and the real
    # architecture in PROCESSOR_ARCHITEW6432.
    $arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    if ($arch -ne 'AMD64') {
        throw "enclo runs on Windows x86-64, and this machine is $arch. Windows on Arm has no release yet."
    }

    # Windows PowerShell 5.1 may not offer TLS 1.2 by default, and GitHub
    # requires it.
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    } catch {
        # PowerShell 7 has no such setting to change, and needs none.
    }

    $version = "$env:ENCLO_VERSION".Trim()
    if ($version.StartsWith('v')) { $version = $version.Substring(1) }
    if (-not $version) {
        # The version of the newest release, from where GitHub's "latest"
        # page redirects to. No API call, so no rate limit.
        $response = Invoke-WebRequest -UseBasicParsing -Method Head -Uri "$Releases/latest"
        $final = if ($response.BaseResponse.ResponseUri) {
            $response.BaseResponse.ResponseUri.AbsoluteUri                # Windows PowerShell 5.1
        } else {
            $response.BaseResponse.RequestMessage.RequestUri.AbsoluteUri  # PowerShell 7
        }
        if ($final -notmatch '/tag/v([^/]+)$') {
            throw "Could not work out the latest release from $Releases/latest"
        }
        $version = $Matches[1]
    }
    if ($version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+[0-9A-Za-z.-]*$') {
        throw "$version is not a release version, such as 0.5.1"
    }

    $root = if ($env:ENCLO_INSTALL_DIR) { $env:ENCLO_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\enclo' }
    if (-not [IO.Path]::IsPathRooted($root)) {
        throw "ENCLO_INSTALL_DIR must be an absolute path, got $root"
    }
    $dest = Join-Path $root $version
    $current = Join-Path $root 'current'
    $bin = Join-Path $current 'bin'

    $name = "enclo-$version-$Platform.zip"
    $null = New-Item -ItemType Directory -Force -Path $root
    # Unpacked on the same volume as the install, so it moves into place.
    $stage = Join-Path $root (".stage-" + [guid]::NewGuid().ToString('N'))
    $null = New-Item -ItemType Directory -Path $stage
    try {
        Write-Host "downloading enclo $version for $Platform"
        $zip = Join-Path $stage $name
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "$Releases/download/v$version/$name" -OutFile $zip
        } catch {
            throw "Could not download $Releases/download/v$version/$name. Is $version a release? ($($_.Exception.Message))"
        }
        $sums = Join-Path $stage 'SHA256SUMS'
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "$Releases/download/v$version/SHA256SUMS" -OutFile $sums
        } catch {
            throw "Release $version has no SHA256SUMS to check the download against"
        }
        $want = $null
        foreach ($line in Get-Content -LiteralPath $sums) {
            $fields = $line -split '\s+', 2
            if ($fields.Count -eq 2 -and $fields[1].TrimStart('*') -eq $name) { $want = $fields[0] }
        }
        if (-not $want) { throw "SHA256SUMS of release $version does not list $name" }
        $got = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip).Hash
        if ($got -ne $want) { throw "$name does not match SHA256SUMS: expected $want, got $got" }
        Write-Host "checked $name against SHA256SUMS"

        # The zip names its entries with backslashes, which .NET reads as
        # directories on Windows.
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $unpacked = Join-Path $stage 'unpacked'
        [IO.Compression.ZipFile]::ExtractToDirectory($zip, $unpacked)
        $tree = Join-Path $unpacked "enclo-$version-$Platform"
        if (-not (Test-Path -LiteralPath (Join-Path $tree 'bin\enclo.exe')) -or
            -not (Test-Path -LiteralPath (Join-Path $tree 'share\enclo\files.sha256'))) {
            throw "$name does not hold an enclo release"
        }

        if (Test-Path -LiteralPath $dest) {
            try {
                Remove-Item -LiteralPath $dest -Recurse -Force
            } catch {
                throw "enclo $version is already installed in $dest and is running. Close what runs enclo, or stop its daemon, and install again"
            }
        }
        Move-Item -LiteralPath $tree -Destination $dest
    } finally {
        Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
    }

    # Points the junction at this version. Deleting a junction removes the
    # link only, never what it points to.
    if (Test-Path -LiteralPath $current) {
        $item = Get-Item -LiteralPath $current -Force
        if (-not ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "$current is a directory, not the junction this installer makes. Move it away and install again"
        }
        [IO.Directory]::Delete($current, $false)
    }
    $null = New-Item -ItemType Junction -Path $current -Target $dest
    Write-Host "installed enclo $version in $dest"
    Write-Host "  $current -> $dest"

    # The user PATH, read and written unexpanded so entries such as
    # %USERPROFILE%\bin stay as they are.
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    try {
        $raw = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $entries = @($raw -split ';' | Where-Object { $_ })
        if ($entries -notcontains $bin) {
            $key.SetValue('Path', (($entries + $bin) -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
            # Tells open programs the environment changed, so new terminals
            # see the new PATH.
            [Environment]::SetEnvironmentVariable('ENCLO_INSTALLER', '1', 'User')
            [Environment]::SetEnvironmentVariable('ENCLO_INSTALLER', $null, 'User')
            Write-Host "added $bin to your user PATH"
        }
    } finally {
        $key.Close()
    }
    if (($env:Path -split ';') -notcontains $bin) { $env:Path = "$bin;$env:Path" }

    # What the release needs from Windows that this cannot install.
    $problems = @()
    if (-not (Test-Path -LiteralPath (Join-Path $env:SystemRoot 'System32\vcruntime140.dll'))) {
        $problems += @(
            'The Microsoft Visual C++ Redistributable is missing, and enclo needs it to start. Install it with:',
            '  winget install Microsoft.VCRedist.2015+.x64',
            'or from https://aka.ms/vs/17/release/vc_redist.x64.exe'
        )
    }
    try {
        $whp = Get-CimInstance -ClassName Win32_OptionalFeature -Filter "Name='HypervisorPlatform'"
        if ($whp -and $whp.InstallState -ne 1) {
            $problems += @(
                'The Windows Hypervisor Platform is off, and sandboxes need it. In an administrator''s PowerShell, then restart:',
                '  Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform'
            )
        }
    } catch {
        # Querying optional features can be refused. enclo doctor checks the
        # hypervisor anyway.
    }
    if ($problems) {
        Write-Host ''
        $problems | ForEach-Object { Write-Warning $_ }
    }

    Write-Host ''
    Write-Host 'Next, connect Claude Code and Codex, then start a new session of your harness:'
    Write-Host '  enclo setup'
    Write-Host 'enclo doctor checks that this machine can run sandboxes. The first sandbox downloads'
    Write-Host 'the image sandboxes boot, about 3 GB, once. Other terminals opened before this'
    Write-Host 'install need reopening to find enclo.'
}

Install-Enclo
