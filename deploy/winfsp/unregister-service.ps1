# Stop and remove the BrewFS WinFsp service registration and logon entry.
# Run from an elevated PowerShell prompt.
param(
    [string]$ServiceName = 'brewfs',
    [string]$InstanceName = 'default',
    [switch]$KeepAutoStart,
    [switch]$RemoveLogs
)
$ErrorActionPreference = 'Continue'
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'unregister-service.ps1 must be run from an elevated (Administrator) PowerShell.'
}
$launchctl = 'C:\Program Files (x86)\WinFsp\bin\launchctl-x64.exe'
if (Test-Path -LiteralPath $launchctl) {
    & $launchctl stop $ServiceName $InstanceName 2>&1 | Out-Host
    Start-Sleep -Milliseconds 800
}
if (-not $KeepAutoStart) {
    $startupEntry = Join-Path ([Environment]::GetFolderPath('Startup')) 'BrewFS WinFsp.cmd'
    if (Test-Path -LiteralPath $startupEntry) {
        Remove-Item -LiteralPath $startupEntry -Force
        Write-Host "Removed logon entry: $startupEntry"
    } else {
        Write-Host "Logon entry not present"
    }
    # Clean up legacy scheduled tasks created by older versions of the script.
    foreach ($task in @('BrewFS WinFsp')) {
        try {
            Unregister-ScheduledTask -TaskName $task -Confirm:$false -ErrorAction Stop
            Write-Host "Removed legacy scheduled task '$task'"
        } catch {}
    }
}
$key = "HKLM:\SOFTWARE\WOW6432Node\WinFsp\Services\$ServiceName"
if (Test-Path -LiteralPath $key) {
    Remove-Item -LiteralPath $key -Recurse -Force
    Write-Host "Removed WinFsp service class '$ServiceName'"
}
if ($RemoveLogs) {
    $logDir = Join-Path $env:LOCALAPPDATA 'brewfs\winfsp'
    if (Test-Path -LiteralPath $logDir) {
        Remove-Item -LiteralPath (Join-Path $logDir 'service.err.log') -Force -ErrorAction SilentlyContinue
        Write-Host "Removed $logDir\service.err.log"
    }
}
