#requires -Version 7.0
# Two independent Redis-backed mounts of the same disposable directory.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][string]$PeerRoot,
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$Mount
)
$ErrorActionPreference = 'Stop'
$name = "draft-$([guid]::NewGuid().ToString('N')).txt"
$a = Join-Path $Root $name
$b = Join-Path $PeerRoot $name
$tmp = "$a.tmp"
$copy = "$a.copy"

function Assert-BrewStaleSave([scriptblock]$Save) {
    try { & $Save } catch {
        $code = $_.Exception.GetBaseException().HResult -band 65535
        # ERROR_REVISION_MISMATCH, not an unrelated share or permission failure.
        if ($code -ne 1306) { throw }
        return
    }
    throw 'An old local draft overwrote a newer file'
}

[IO.File]::WriteAllText($b, 'old!')
$draft = [IO.File]::ReadAllText($a)
if ($draft -cne 'old!') { throw 'Wrong initial contents' }

# No change of length, no outstanding writer when the old editor saves.
$peer = [IO.File]::Open($b, 'Open', 'Write', 'ReadWrite')
try {
    $peer.Write([Text.Encoding]::UTF8.GetBytes('new!'))
    $peer.Flush($true)
} finally { $peer.Dispose() }

Assert-BrewStaleSave { [IO.File]::WriteAllText($a, $draft) }
# Retrying and looking at metadata must not authorize a stale save.
$null = [IO.File]::GetLastWriteTimeUtc($a)
Assert-BrewStaleSave { [IO.File]::WriteAllText($a, $draft) }
[IO.File]::WriteAllText($tmp, $draft)
Assert-BrewStaleSave { [IO.File]::Move($tmp, $a, $true) }
if ([IO.File]::ReadAllText($b) -cne 'new!' -or [IO.File]::ReadAllText($tmp) -cne $draft) {
    throw 'A blocked save lost the peer version or the temporary draft'
}
$status = & $Exe locks --mount $Mount --json | ConvertFrom-Json
if ($LASTEXITCODE -or !($status.entries | Where-Object {
    $_.state -eq 'version_conflict' -and $_.path.EndsWith("/$name")
})) { throw 'Missing filename or stale-save event in the tray feed' }

# File.Replace calls ReplaceFileW. A backup can change the Windows sequence
# of delete/rename operations. Each case must produce its own named event.
foreach ($variant in 'replace', 'backup') {
    $replace = "$a.$variant"
    $remote = "$b.$variant"
    [IO.File]::WriteAllText($remote, 'base')
    if ([IO.File]::ReadAllText($replace) -cne 'base') { throw 'Missing replacement source' }
    [IO.File]::WriteAllText($remote, 'newer')
    [IO.File]::WriteAllText("$replace.tmp", 'draft')
    $refused = $false
    try {
        if ($variant -eq 'backup') {
            [IO.File]::Replace("$replace.tmp", $replace, "$replace.bak")
        } else {
            [IO.File]::Replace("$replace.tmp", $replace, [NullString]::Value)
        }
    } catch {
        $refused = $true
    }
    $events = & $Exe locks --mount $Mount --json | ConvertFrom-Json
    if (!$refused -or $LASTEXITCODE -or !($events.entries | Where-Object {
        $_.state -eq 'version_conflict' -and $_.path.EndsWith("/$name.$variant")
    }) -or [IO.File]::ReadAllText($remote) -cne 'newer' -or
        [IO.File]::ReadAllText("$replace.tmp") -cne 'draft' -or
        [IO.File]::Exists("$replace.bak")) {
        throw "ReplaceFileW ($variant) did not preserve both versions and notify the user"
    }
    Assert-BrewStaleSave { [IO.File]::Delete($replace) }
    Assert-BrewStaleSave { [IO.File]::Move($replace, "$replace.bak") }
    if ([IO.File]::ReadAllText($replace) -cne 'newer') { throw 'Lost the peer update' }
    # One reload, then two consecutive native saves. ReplaceFileW may
    # move the original away before renaming the temporary file into place.
    foreach ($round in 1..2) {
        [IO.File]::WriteAllText("$replace.tmp", "own$round")
        if ($variant -eq 'backup') {
            [IO.File]::Replace("$replace.tmp", $replace, "$replace.$round.bak")
            [IO.File]::Delete("$replace.$round.bak")
        } else {
            [IO.File]::Replace("$replace.tmp", $replace, [NullString]::Value)
        }
        if ([IO.File]::ReadAllText($remote) -cne "own$round") { throw 'Lost local save' }
    }
    [IO.File]::WriteAllText($replace, 'direct')
    if ([IO.File]::ReadAllText($remote) -cne 'direct') { throw 'Write after ReplaceFileW failed' }
    [IO.File]::WriteAllText($remote, 'peer')
    Assert-BrewStaleSave { [IO.File]::WriteAllText($replace, 'draft') }
    if ([IO.File]::ReadAllText($remote) -cne 'peer') { throw 'Lost update after local saves' }
    [IO.File]::Delete($remote)
}

[IO.File]::WriteAllText($copy, $draft)
if ([IO.File]::ReadAllText($copy) -cne $draft) { throw 'Save As failed' }
if ([IO.File]::ReadAllText($a) -cne 'new!') { throw 'Reload failed' }
# An explicit flush publishes this editor's version before the last close.
$writer = [IO.File]::Open($a, 'Open', 'ReadWrite', 'ReadWrite')
try {
    $writer.Write([Text.Encoding]::UTF8.GetBytes('edit'))
    $writer.Flush($true)
    [IO.File]::Open($a, 'Open', 'ReadWrite', 'ReadWrite').Dispose()
} finally { $writer.Dispose() }
[IO.File]::WriteAllText($a, 'next')
if ([IO.File]::ReadAllText($b) -cne 'next') { throw 'Repeated own saves failed' }

# A peer atomically replaces the name, so the inode changes.
[IO.File]::WriteAllText("$b.tmp2", 'swap')
[IO.File]::Move("$b.tmp2", $b, $true)
Assert-BrewStaleSave { [IO.File]::Move($tmp, $a, $true) }
if ([IO.File]::ReadAllText($a) -cne 'swap') { throw 'Replaced inode was lost' }
[IO.File]::Move($tmp, $a, $true)
[IO.File]::WriteAllText($a, 'last')
if ([IO.File]::ReadAllText($b) -cne 'last') { throw 'Save after local replacement failed' }
[IO.File]::Delete($copy)
[IO.File]::Delete($a)
"PASS $name same-size change, retries, rename, ReplaceFileW with/without backup, tray, Save As, reload and own saves"
