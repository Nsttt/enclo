# Installs the release `enclo deploy` sent to a Windows host, for the user
# it logged in as, the way install.ps1 does: no administrator, the release
# under %LOCALAPPDATA%\Programs\enclo\<version>, the junction `current` to
# it, and `current\bin` on the user PATH. Then it authorizes the key that
# can only reach the daemon, and runs `enclo doctor`.
#
# enclo deploy fills in the values below.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$Version = @VERSION@
$Name = @NAME@
$PubKey = @PUBKEY@
$Upload = @UPLOAD@
$Sha256 = @SHA256@
$AdminKeys = @ADMINKEYS@

function Say([string]$message) { Write-Output "    $message" }

# A program's output and exit code, its standard error included. Windows
# PowerShell makes a line on standard error a terminating error under
# 'Stop', so it is run under 'Continue'.
function Invoke-Native([string]$program, [string[]]$arguments) {
    $ErrorActionPreference = 'Continue'
    $output = @(& $program @arguments 2>&1 | ForEach-Object { "$_" })
    $script:NativeCode = $LASTEXITCODE
    $output
}

# Ends the processes that run a program from one of `dirs`, which Windows
# will not delete while they run. A daemon ended this way leaves its
# sandboxes running, and the next one adopts them.
function Stop-ProgramsIn([string[]]$dirs) {
    $running = @(Get-Process | Where-Object {
        $path = $_.Path
        $path -and @($dirs | Where-Object { $path.StartsWith($_ + '\', [StringComparison]::OrdinalIgnoreCase) }).Count -gt 0
    })
    if ($running.Count -gt 0) {
        $running | Stop-Process -Force
        $running | ForEach-Object { $_.WaitForExit(10000) | Out-Null }
    }
}

$root = Join-Path $env:LOCALAPPDATA 'Programs\enclo'
$dest = Join-Path $root $Version
$current = Join-Path $root 'current'
$bin = Join-Path $current 'bin'
$enclo = Join-Path $bin 'enclo.exe'
# Where `tar -xf -` put the release deploy sent: the login's home.
$zip = Join-Path $env:USERPROFILE $Upload

try {
    $got = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip).Hash.ToLowerInvariant()
    if ($got -ne $Sha256) { throw "the release arrived as $got, not $Sha256" }
    $null = New-Item -ItemType Directory -Force -Path $root
    # Whether deploy will be why the home is there, for --purge. Said only
    # once everything below has worked.
    $homeWasThere = Test-Path -LiteralPath (Join-Path $env:USERPROFILE '.enclo')
    # Whether this version is deploy's to remove: not when another
    # installer put it here first.
    $ours = (-not (Test-Path -LiteralPath $dest)) -or (Test-Path -LiteralPath (Join-Path $root ".deploy-$Version"))
    # Unpacked on the volume of the install, so it moves into place.
    $stage = Join-Path $root ('.stage-' + [guid]::NewGuid().ToString('N'))
    $null = New-Item -ItemType Directory -Path $stage
    try {
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        [IO.Compression.ZipFile]::ExtractToDirectory($zip, $stage)
        $tree = Join-Path $stage "enclo-$Version-windows-x86_64"
        if (-not (Test-Path -LiteralPath (Join-Path $tree 'bin\enclo.exe'))) { throw 'the release has no bin\enclo.exe' }
        if (Test-Path -LiteralPath $dest) {
            Stop-ProgramsIn @($dest, $current)
            Remove-Item -LiteralPath $dest -Recurse -Force
        }
        Move-Item -LiteralPath $tree -Destination $dest
    } finally {
        Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
    }
} finally {
    Remove-Item -LiteralPath $zip -Force -ErrorAction SilentlyContinue
}
# Which versions deploy put here, for --remove. Beside the releases, not
# in them, whose every file the signed manifest names. A version another
# installer put here first stays its own: --remove leaves it.
if ($ours) {
    $null = New-Item -ItemType File -Force -Path (Join-Path $root ".deploy-$Version")
} else {
    Say "enclo $Version was installed here before, so --remove will leave it"
}

# The junction, as install.ps1 makes it. Deleting a junction removes the
# link only, never what it points to.
$link = Get-Item -LiteralPath $current -Force -ErrorAction SilentlyContinue
if ($link) {
    if (-not ($link.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "$current is a directory, not the junction install.ps1 makes. Move it away and deploy again"
    }
    [IO.Directory]::Delete($current, $false)
}
$null = New-Item -ItemType Junction -Path $current -Target $dest
Say "installed enclo $Version in $dest, as $current"

# The user PATH, read and written unexpanded, as install.ps1 does.
$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
try {
    $raw = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    $entries = @($raw -split ';' | Where-Object { $_ })
    if ($entries -notcontains $bin) {
        $key.SetValue('Path', (($entries + $bin) -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
        Say "added $bin to the user PATH"
    }
} finally {
    $key.Close()
}

if ($PubKey) {
    # sshd runs a forced command with its DefaultShell, cmd unless set.
    $shell = (Get-ItemProperty -Path 'HKLM:\SOFTWARE\OpenSSH' -Name DefaultShell -ErrorAction SilentlyContinue).DefaultShell
    # sshd reads the keys of every member of Administrators from one file,
    # so this key would let in any of them: the daemon it reaches refuses
    # to run as anyone but this login.
    $login = "$env:USERDOMAIN\$env:USERNAME"
    if ($shell -match '(powershell|pwsh)(\.exe)?$') {
        $command = "& '" + $enclo.Replace("'", "''") + "' dial-stdio --user '" + $login.Replace("'", "''") + "'"
    } elseif ($enclo.Contains(' ')) {
        $command = '"' + $enclo + '" dial-stdio --user "' + $login + '"'
    } else {
        $command = "$enclo dial-stdio --user `"$login`""
    }
    $line = 'restrict,command="' + $command.Replace('"', '\"') + '" ' + $PubKey
    if ($AdminKeys) {
        $keys = Join-Path $env:ProgramData 'ssh\administrators_authorized_keys'
    } else {
        $dir = Join-Path $env:USERPROFILE '.ssh'
        $null = New-Item -ItemType Directory -Force -Path $dir
        $keys = Join-Path $dir 'authorized_keys'
    }
    $existed = Test-Path -LiteralPath $keys
    $lines = @()
    if ($existed) {
        $lines = @(Get-Content -LiteralPath $keys | Where-Object { -not $_.EndsWith(" enclo-deploy:$Name") })
    }
    $lines += $line
    # UTF-8 without a byte order mark, which sshd reads. Written in place,
    # so the file keeps the permissions sshd insists on.
    [IO.File]::WriteAllLines($keys, [string[]]$lines)
    if (-not $existed) {
        # sshd ignores a key file others can write to.
        if ($AdminKeys) {
            $null = Invoke-Native 'icacls.exe' @($keys, '/inheritance:r', '/grant', '*S-1-5-32-544:F', '/grant', '*S-1-5-18:F')
        } else {
            $null = Invoke-Native 'icacls.exe' @($keys, '/inheritance:r', '/grant', "$($env:USERNAME):F", '/grant', '*S-1-5-18:F')
        }
        if ($script:NativeCode -ne 0) { throw "icacls could not restrict $keys" }
    }
    Say "authorized a key for $env:USERNAME in $keys that can only reach the daemon"
}

$report = Invoke-Native $enclo @('doctor')
if ($script:NativeCode -ne 0) {
    $report | ForEach-Object { Say $_ }
    throw 'enclo doctor failed on the host'
}
$report | ForEach-Object { Say "doctor: $_" }
if (-not $homeWasThere -and (Test-Path -LiteralPath (Join-Path $env:USERPROFILE '.enclo'))) {
    $null = New-Item -ItemType File -Force -Path (Join-Path $root '.deploy-made-home')
}
