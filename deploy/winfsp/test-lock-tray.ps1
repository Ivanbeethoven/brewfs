#requires -Version 7.0
# Use only two separate, idle WinFsp test mounts of the same Redis volume.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][string]$PeerRoot,
    [string]$ClientPath = (Join-Path $PSScriptRoot 'brewfs-winfsp.exe'),
    [string]$ExpectedLabel
)
$ErrorActionPreference = 'Stop'
$ClientPath = (Get-Item -LiteralPath $ClientPath).FullName
$local = (Get-Item -LiteralPath $Root).FullName
$peer = (Get-Item -LiteralPath $PeerRoot).FullName
if ($local -eq $peer) { throw 'Select separate mounts' }
$name = 'brewfs-lock-' + [guid]::NewGuid().ToString('N') + '.txt'
$a = Join-Path $local $name
$b = Join-Path $peer $name
$share = [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete
$log = [IO.Path]::GetTempFileName()
$watcher = $null

function Read-BrewLockLine {
    $task = $watcher.StandardOutput.ReadLineAsync()
    if (!$task.Wait(9000)) { throw 'Lock watcher timed out' }
    $line = $task.GetAwaiter().GetResult()
    if (!$line) { throw 'Lock watcher exited' }
    $snapshot = $line | ConvertFrom-Json
    if (!$snapshot.enabled) { throw 'Writer reservations are disabled' }
    $snapshot.entries = @($snapshot.entries | Where-Object path -eq "/$name")
    $snapshot | ConvertTo-Json -Depth 8 -Compress | Add-Content -LiteralPath $log -Encoding utf8
    return $snapshot.entries
}

function Wait-BrewLockState([string]$State) {
    foreach ($i in 1..5) {
        $rows = @(Read-BrewLockLine)
        if ($rows.Count -eq 1 -and $rows[0].state -eq $State) { return $rows[0] }
    }
    throw "Did not reach $State"
}

try {
    $owner = [IO.File]::Open($a,'CreateNew','ReadWrite',$share)
    try {
        $owner.WriteByte(81)
        $owner.Flush($true)
        $here = & $ClientPath locks --mount $local --json | ConvertFrom-Json
        if ($LASTEXITCODE -or !($here.entries | Where-Object { $_.state -eq 'mine' -and $_.path -eq "/$name" })) {
            throw 'Local writer is missing'
        }
        $reader = [IO.File]::Open($b,'Open','Read',$share)
        try { if ($reader.ReadByte() -ne 81) { throw 'Unexpected peer contents' } }
        finally { $reader.Dispose() }
        $psi = [Diagnostics.ProcessStartInfo]::new($ClientPath)
        $psi.UseShellExecute = $false
        $psi.CreateNoWindow = $true
        $psi.RedirectStandardOutput = $true
        $psi.StandardOutputEncoding = [Text.Encoding]::UTF8
        foreach ($arg in 'locks','--mount',$peer,'--watch','--json') { $psi.ArgumentList.Add($arg) }
        $watcher = [Diagnostics.Process]::Start($psi)
        if (@(Read-BrewLockLine).Count) { throw 'Read-only open caused an alert' }
        foreach ($i in 1..3) {
            try {
                [IO.File]::Open($b,'Open','Write',$share).Dispose()
                throw 'Second writer succeeded'
            } catch {
                if (($_.Exception.GetBaseException().HResult -band 65535) -ne 32) { throw }
            }
        }
        $blocked = Wait-BrewLockState 'blocked'
        if (!$blocked.owner -or ($ExpectedLabel -and !$blocked.owner.Contains($ExpectedLabel))) {
            throw 'Missing peer identity'
        }
        $again = Wait-BrewLockState 'blocked'
        if ($again.event -ne $blocked.event) { throw 'Duplicate alert' }
    } finally { $owner.Dispose() }
    $released = Wait-BrewLockState 'released'
    if ($released.event -ne $blocked.event) { throw 'Unexpected release' }
    [IO.File]::Open($b,'Open','Write',$share).Dispose()
    & pwsh.exe -NoProfile -STA -File "$PSScriptRoot\brewfs-tray.ps1" -SelfTest -Replay $log
    if ($LASTEXITCODE) { throw 'WinForms replay failed' }
    'PASS writer status, silent read, label, conflict coalescing, release and handoff'
} finally {
    if ($watcher) {
        if (!$watcher.HasExited) { $watcher.Kill() }
        $watcher.Dispose()
    }
    [IO.File]::Delete($log)
    [IO.File]::Delete($a)
}
