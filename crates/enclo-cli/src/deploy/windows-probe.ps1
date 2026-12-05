# The preflight of a Windows host, read-only: what `enclo deploy` needs to
# know before it sends anything, one key=value per line.
$ErrorActionPreference = 'SilentlyContinue'
$arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
$id = [Security.Principal.WindowsIdentity]::GetCurrent()
# A member of Administrators, whether or not this session holds the
# elevated token: sshd's `Match Group administrators` matches either.
$admins = [bool]($id.Groups | Where-Object { $_.Value -eq 'S-1-5-32-544' })
$elevated = (New-Object Security.Principal.WindowsPrincipal($id)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
# The Windows Hypervisor Platform: its library is there once the feature is
# on, and the hypervisor runs after the restart that turns it on.
$whp = 'missing'
if (Test-Path -LiteralPath (Join-Path $env:SystemRoot 'System32\WinHvPlatform.dll')) {
    $whp = 'off'
    if ((Get-CimInstance -ClassName Win32_ComputerSystem).HypervisorPresent) { $whp = 'usable' }
}
$shell = (Get-ItemProperty -Path 'HKLM:\SOFTWARE\OpenSSH' -Name DefaultShell).DefaultShell
if (-not $shell) { $shell = 'cmd' }
# Where sshd reads an administrator's keys: the stock sshd_config sends
# members of Administrators to one file for the whole machine.
$config = Join-Path $env:ProgramData 'ssh\sshd_config'
$adminKeys = $admins -and [bool](Select-String -LiteralPath $config -Pattern '^\s*Match\s+Group\s+administrators\s*$' -Quiet)
"os=Windows"
"arch=$arch"
"hv=$whp"
"user=$env:USERNAME"
"home=$env:USERPROFILE"
"programs=$(Join-Path $env:LOCALAPPDATA 'Programs')"
"adminkeys=$(if ($adminKeys) { 'yes' } else { 'no' })"
"elevated=$(if ($elevated) { 'yes' } else { 'no' })"
"shell=$shell"
"release=$([Environment]::OSVersion.Version.Build)"
