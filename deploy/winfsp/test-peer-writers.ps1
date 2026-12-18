#requires -Version 7.0
# Two independent WinFsp mounts of the same disposable Redis-backed volume.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][string]$PeerRoot,
    [ValidateRange(1, 1000)][int]$Rounds = 10,
    [ValidateRange(1, 60000)][int]$DeleteTimeoutMs = 1500
)
$ErrorActionPreference = 'Stop'
$rootPath = (Get-Item -LiteralPath $Root).FullName
$peerPath = (Get-Item -LiteralPath $PeerRoot).FullName
if ($rootPath -eq $peerPath) { throw 'Use two separate mounts' }
$share = [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete

function Assert-BrewSharingConflict([scriptblock]$Operation) {
    try { & $Operation } catch {
        $err = $_.Exception.GetBaseException()
        if (($err.HResult -band 65535) -eq 32) { return }
        throw
    }
    throw "Peer unexpectedly succeeded in $Operation"
}

function Read-BrewSharedFile([string]$Path) {
    $reader = [IO.File]::Open($Path, 'Open', 'Read', $share)
    try {
        $bytes = [byte[]]::new($reader.Length)
        $reader.ReadExactly($bytes, 0, $bytes.Length)
        return [Text.Encoding]::UTF8.GetString($bytes)
    } finally { $reader.Dispose() }
}

$times = @()
for ($i = 1; $i -le $Rounds; $i++) {
    $name = 'brewfs-share-' + [guid]::NewGuid().ToString('N')
    $a = Join-Path $rootPath $name
    $b = Join-Path $peerPath $name
    $temp = "$b.tmp"
    try {
        [IO.File]::WriteAllText($a, 'initial')
        [IO.File]::WriteAllText($temp, 'replace')
        $writer = [IO.File]::Open($a, 'Open', 'ReadWrite', $share)
        try {
            $writer.Write([Text.Encoding]::UTF8.GetBytes('writer1'))
            $writer.Flush($true)
            if ((Read-BrewSharedFile $b) -cne 'writer1') { throw 'Peer cannot read committed contents' }
            # Closing a second local handle must leave the first reservation held.
            [IO.File]::Open($a, 'Open', 'ReadWrite', $share).Dispose()
            Assert-BrewSharingConflict { [IO.File]::Open($b, 'Open', 'Write', $share).Dispose() }
            Assert-BrewSharingConflict { [IO.File]::Open($b, 'Create', 'Write', $share).Dispose() }
            Assert-BrewSharingConflict { [IO.File]::Move($temp, $b, $true) }
            Assert-BrewSharingConflict { [IO.File]::Delete($b) }
            if ((Read-BrewSharedFile $b) -cne 'writer1' -or (Read-BrewSharedFile $temp) -cne 'replace') {
                throw 'Conflict must preserve both files'
            }
        } finally { $writer.Dispose() }

        $next = [IO.File]::Open($b, 'Open', 'Write', $share)
        try {
            $next.Write([Text.Encoding]::UTF8.GetBytes('writer2'))
            $next.Flush($true)
        } finally { $next.Dispose() }
        if ((Read-BrewSharedFile $a) -cne 'writer2') { throw 'Peer did not acquire the next write' }
        [IO.File]::Delete($b)
        $timer = [Diagnostics.Stopwatch]::StartNew()
        while ([IO.File]::Exists($a)) {
            if ($timer.ElapsedMilliseconds -gt $DeleteTimeoutMs) { throw 'Deleted name remained visible' }
            Start-Sleep -Milliseconds 10
        }
        # Exists() also returns false on permission or network errors.
        try {
            [IO.File]::Open($a, 'Open', 'Read', $share).Dispose()
            throw 'Deleted name could still be opened'
        } catch {
            if (($_.Exception.GetBaseException().HResult -band 65535) -ne 2) { throw }
        }
        $times += $timer.ElapsedMilliseconds
    } finally {
        [IO.File]::Delete($temp)
        [IO.File]::Delete($a)
    }
}
$sorted = $times | Sort-Object
"PASS $Rounds writer conflicts, peer reads, handoffs and deletes, median=$(@($sorted)[[int][math]::Floor($Rounds/2)])ms max=$(@($sorted)[-1])ms"
