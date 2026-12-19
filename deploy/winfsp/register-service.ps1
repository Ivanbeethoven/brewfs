# Register BrewFS as a WinFsp Launcher service and (optionally) a logon
# auto-start entry. Run from an elevated PowerShell prompt.
#
#   .\register-service.ps1 -Executable C:\Program Files\BrewFS\brewfs-winfsp.exe `
#       -MountPoint C:\Users\alice\Desktop\BrewFS -ConfigPath D:\brewfs-cache.yaml `
#       -S3Bucket brewfs-volume -S3Endpoint http://127.0.0.1:9002 -MetaUrl redis://127.0.0.1:16379/8 `
#       -AwsAccessKey ... -AwsSecretKey ... -AwsRegion us-east-1
#
# What it does:
#   * writes HKLM\SOFTWARE\WOW6432Node\WinFsp\Services\<ServiceName>
#     (Executable, CommandLine, RunAs, Security, Stderr, JobControl=1, Recovery=1)
#   * creates a Startup-folder entry that runs `launchctl start <ServiceName> <Instance>`
#     at logon as the normal (non-elevated) desktop user. The WinFsp Launcher
#     has no boot enumeration, and directory mounts need no elevation.
#     NOTE: a Task Scheduler logon task is deliberately NOT used: in testing,
#     processes launched by Task Scheduler failed WinFsp mount with
#     STATUS_ACCESS_DENIED (0xD0000022), even elevated or as SYSTEM, whereas
#     the same mount started from a normal user process succeeds.
#   * optionally stores AWS credentials in the current user's environment (the
#     WinFsp Launcher starts the service with the caller's user environment)
#   * starts the instance once and waits for the mount point
param(
    [Parameter(Mandatory = $true)][string]$Executable,
    [Parameter(Mandatory = $true)][string]$MountPoint,
    [string]$ConfigPath = '',
    [ValidateSet('s3', 'localfs')][string]$DataBackend = 's3',
    [string]$DataDir = '',
    [string]$S3Bucket = '',
    [string]$S3Endpoint = '',
    [string]$S3Region = 'us-east-1',
    [string]$MetaBackend = 'redis',
    [string]$MetaUrl = '',
    [string]$ServiceName = 'brewfs',
    [string]$InstanceName = 'default',
    [string]$RunAs = '.',
    # Default lets the normal desktop user (Startup entry) start/stop the
    # instance. Pass 'D:P(A;;RPWPLC;;;SY)(A;;RPWPLC;;;BA)' to restrict to admins
    # (then the instance can only be started from an elevated shell).
    [string]$Security = 'D:P(A;;RPWPLC;;;WD)',
    [string]$Stderr = '%P\AppData\Local\brewfs\winfsp\service.err.log',
    [string]$AwsAccessKey = '',
    [string]$AwsSecretKey = '',
    [string]$AwsRegion = 'us-east-1',
    [string]$ExtraArgs = '',
    [switch]$NoAutoStart,
    [switch]$NoStart
)

$ErrorActionPreference = 'Stop'
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'register-service.ps1 must be run from an elevated (Administrator) PowerShell.'
}
$launchctl = 'C:\Program Files (x86)\WinFsp\bin\launchctl-x64.exe'
if (-not (Test-Path -LiteralPath $launchctl)) {
    throw "WinFsp launchctl not found at $launchctl (install WinFsp first)."
}
$Executable = (Resolve-Path -LiteralPath $Executable).Path
if (-not (Test-Path -LiteralPath $Executable -PathType Leaf)) {
    throw "Executable not found: $Executable"
}

# Build the service command line (the Launcher prepends "%0 ").
$argsList = @('service', "`"$MountPoint`"")
if ($ConfigPath) { $argsList += @('--config', "`"$ConfigPath`"") }
if ($DataBackend -eq 's3') {
    if (-not $S3Bucket) { throw '-S3Bucket is required for -DataBackend s3' }
    $argsList += @('--data-backend', 's3', '--s3-bucket', "`"$S3Bucket`"")
    if ($S3Endpoint) { $argsList += @('--s3-endpoint', "`"$S3Endpoint`"") }
    $argsList += @('--s3-region', $S3Region, '--s3-force-path-style', 'true', '--s3-disable-payload-checksum', 'true')
} else {
    if (-not $DataDir) { throw '-DataDir is required for -DataBackend localfs' }
    $argsList += @('--data-backend', 'localfs', '--data-dir', "`"$DataDir`"")
}
$argsList += @('--meta-backend', $MetaBackend, '--meta-url', "`"$MetaUrl`"")
if ($ExtraArgs) { $argsList += $ExtraArgs }
$commandLine = $argsList -join ' '
if ($commandLine.Length -gt 480) {
    Write-Warning "CommandLine is $($commandLine.Length) chars; the WinFsp Launcher truncates CommandLine at 512 chars."
}

# Log directory for launcher-redirected stderr (%P = caller profile dir).
$logDir = Join-Path $env:LOCALAPPDATA 'brewfs\winfsp'
New-Item -ItemType Directory -Force -Path $logDir | Out-Null

# S3 credentials: the service inherits the calling user's environment.
if ($AwsAccessKey) { [Environment]::SetEnvironmentVariable('AWS_ACCESS_KEY_ID', $AwsAccessKey, 'User') }
if ($AwsSecretKey) { [Environment]::SetEnvironmentVariable('AWS_SECRET_ACCESS_KEY', $AwsSecretKey, 'User') }
if ($AwsRegion) { [Environment]::SetEnvironmentVariable('AWS_REGION', $AwsRegion, 'User') }
[Environment]::SetEnvironmentVariable('AWS_EC2_METADATA_DISABLED', 'true', 'User')

# WinFsp Launcher registry record.
$key = "HKLM:\SOFTWARE\WOW6432Node\WinFsp\Services\$ServiceName"
New-Item -Path $key -Force | Out-Null
foreach ($pair in @(
        @('Executable', $Executable),
        @('CommandLine', $commandLine),
        @('RunAs', $RunAs),
        @('Stderr', $Stderr),
        @('WorkDirectory', (Split-Path -Parent $Executable))
    )) {
    New-ItemProperty -Path $key -Name $pair[0] -Value $pair[1] -PropertyType String -Force | Out-Null
}
if ($Security) {
    New-ItemProperty -Path $key -Name 'Security' -Value $Security -PropertyType String -Force | Out-Null
} else {
    Remove-ItemProperty -Path $key -Name 'Security' -ErrorAction SilentlyContinue
}
foreach ($pair in @(@('JobControl', 1), @('Recovery', 1), @('Credentials', 0))) {
    New-ItemProperty -Path $key -Name $pair[0] -Value $pair[1] -PropertyType DWord -Force | Out-Null
}
Write-Host "Registered WinFsp service class '$ServiceName' at $key"
Write-Host "  Executable   : $Executable"
Write-Host "  CommandLine  : $commandLine"
Write-Host "  RunAs        : $RunAs"
Write-Host "  Recovery     : 1 (restart on crash, not on explicit stop)"
Write-Host "  Stderr       : $Stderr"

# Logon auto-start: the Launcher does not enumerate services at boot. Use a
# Startup-folder entry, which explorer runs as the normal desktop user.
# (A Task Scheduler logon task was tested and failed WinFsp mount with
# STATUS_ACCESS_DENIED even when elevated or run as SYSTEM; do not use one.)
$startupEntry = Join-Path ([Environment]::GetFolderPath('Startup')) 'BrewFS WinFsp.cmd'
if (-not $NoAutoStart) {
    $startupDir = Split-Path -Parent $startupEntry
    New-Item -ItemType Directory -Force -Path $startupDir | Out-Null
    # A non-interactive service cannot draw on the signed-in user's desktop.
    # The native companion checks for an existing in-process tray first.
    $trayExe = $Executable.Replace('%','%%')
    $trayMount = $MountPoint.TrimEnd('\').Replace('%','%%')
    $lines = @(
        '@echo off',
        'rem Start the BrewFS WinFsp service instance at logon (normal user token).',
        "`"$launchctl`" start $ServiceName $InstanceName >nul 2>&1",
        "start `"`" `"$trayExe`" tray --mount `"$trayMount`"",
        'exit /b 0'
    )
    Set-Content -LiteralPath $startupEntry -Value $lines -Encoding ASCII
    Write-Host "Created logon entry: $startupEntry"
    Write-Host "  runs: `"$launchctl`" start $ServiceName $InstanceName"
} else {
    if (Test-Path -LiteralPath $startupEntry) {
        Remove-Item -LiteralPath $startupEntry -Force
        Write-Host "Removed logon entry: $startupEntry"
    }
}

if ($NoStart) {
    Write-Host "Not starting the instance (-NoStart). Start with: `"$launchctl`" start $ServiceName $InstanceName"
    exit 0
}

Write-Host "Starting '$ServiceName\$InstanceName' ..."
& $launchctl start $ServiceName $InstanceName
$rc = $LASTEXITCODE
Write-Host "launchctl start exit=$rc"
# Wait for the mount point (WinFsp creates the directory itself).
$deadline = (Get-Date).AddSeconds(30)
while ((Get-Date) -lt $deadline) {
    if (Test-Path -LiteralPath $MountPoint) { break }
    Start-Sleep -Milliseconds 250
}
if (Test-Path -LiteralPath $MountPoint) {
    Write-Host "Mounted: $MountPoint"
    Start-Process -FilePath $Executable -ArgumentList @('tray','--mount',('"' + $MountPoint.TrimEnd('\') + '"')) -WindowStyle Hidden
    $exe = $Executable
    & $exe status 2>&1 | Out-String | Write-Host
} else {
    Write-Warning "Mount point $MountPoint did not appear; check $Stderr and 'launchctl-x64.exe info $ServiceName $InstanceName'."
    if ($rc -ne 0) { exit $rc }
}
