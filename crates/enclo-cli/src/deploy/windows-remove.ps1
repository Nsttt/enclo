# Takes off a Windows host what `enclo deploy` put there: the versions it
# installed, the junction when it points at one of them, the PATH entry
# when nothing is left, and the key. With --purge, the home too, but only
# when deploy is why it is there.
#
# enclo deploy fills in the values below.
$ErrorActionPreference = 'Stop'
$Name = @NAME@
$Purge = @PURGE@

function Say([string]$message) { Write-Output "    $message" }

function Invoke-Native([string]$program, [string[]]$arguments) {
    $ErrorActionPreference = 'Continue'
    $output = @(& $program @arguments 2>&1 | ForEach-Object { "$_" })
    $script:NativeCode = $LASTEXITCODE
    $output
}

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
$current = Join-Path $root 'current'
$bin = Join-Path $current 'bin'
$enclo = Join-Path $bin 'enclo.exe'
$madeHome = Join-Path $root '.deploy-made-home'
$homeDir = Join-Path $env:USERPROFILE '.enclo'

if ($Purge) {
    if ((Test-Path -LiteralPath $madeHome) -and (Test-Path -LiteralPath $enclo)) {
        # Stops every sandbox through the daemon, then takes the home.
        Invoke-Native $enclo @('uninstall', '--yes') | ForEach-Object { Say $_ }
        if ($script:NativeCode -ne 0) { throw "enclo uninstall failed, and $homeDir is still there" }
        Remove-Item -LiteralPath $madeHome -Force
    } elseif (Test-Path -LiteralPath $madeHome) {
        # An earlier --remove took the program that would empty it: what
        # still runs from the home goes first, its sandboxes among them.
        Stop-ProgramsIn @($homeDir, $current)
        if (Test-Path -LiteralPath $homeDir) {
            Remove-Item -LiteralPath $homeDir -Recurse -Force
            Say "removed $homeDir"
        }
        Remove-Item -LiteralPath $madeHome -Force
    } elseif (Test-Path -LiteralPath $homeDir) {
        Say "left $homeDir, which was there before enclo deploy"
    }
}

$versions = @(Get-ChildItem -LiteralPath $root -Force -Filter '.deploy-*' -ErrorAction SilentlyContinue |
    ForEach-Object { $_.Name.Substring('.deploy-'.Length) } |
    Where-Object { $_ -ne 'made-home' })
$dirs = @($current) + @($versions | ForEach-Object { Join-Path $root $_ })
Stop-ProgramsIn $dirs
foreach ($version in $versions) {
    $dir = Join-Path $root $version
    if (Test-Path -LiteralPath $dir) {
        Remove-Item -LiteralPath $dir -Recurse -Force
        Say "removed $dir"
    }
    Remove-Item -LiteralPath (Join-Path $root ".deploy-$version") -Force
}

# A junction to a version that is gone: back to the newest one left, or
# away, with its PATH entry.
$link = Get-Item -LiteralPath $current -Force -ErrorAction SilentlyContinue
if ($link -and ($link.Attributes -band [IO.FileAttributes]::ReparsePoint) -and
    -not (Test-Path -LiteralPath (Join-Path $current 'bin\enclo.exe'))) {
    [IO.Directory]::Delete($current, $false)
    $left = @(Get-ChildItem -LiteralPath $root -Directory -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match '^\d+\.\d+\.\d+$' -and (Test-Path -LiteralPath (Join-Path $_.FullName 'bin\enclo.exe')) } |
        Sort-Object { [version]$_.Name } -Descending)
    if ($left.Count -gt 0) {
        $null = New-Item -ItemType Junction -Path $current -Target $left[0].FullName
        Say "pointed $current at enclo $($left[0].Name), which was there before"
    } else {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        try {
            $raw = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $entries = @($raw -split ';' | Where-Object { $_ })
            if ($entries -contains $bin) {
                $key.SetValue('Path', (@($entries | Where-Object { $_ -ne $bin }) -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
                Say "took $bin off the user PATH"
            }
        } finally {
            $key.Close()
        }
        Say "removed $current"
    }
}
if ((Test-Path -LiteralPath $root) -and -not (Get-ChildItem -LiteralPath $root -Force)) {
    Remove-Item -LiteralPath $root -Force
}

foreach ($keys in @((Join-Path $env:ProgramData 'ssh\administrators_authorized_keys'), (Join-Path $env:USERPROFILE '.ssh\authorized_keys'))) {
    if (-not (Test-Path -LiteralPath $keys)) { continue }
    $lines = @(Get-Content -LiteralPath $keys -ErrorAction SilentlyContinue)
    $kept = @($lines | Where-Object { -not $_.EndsWith(" enclo-deploy:$Name") })
    if ($kept.Count -ne $lines.Count) {
        [IO.File]::WriteAllLines($keys, [string[]]$kept)
        Say "took the key for $Name out of $keys"
    }
}
