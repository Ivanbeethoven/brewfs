#requires -Version 7.0
# Run against two disposable mounts of the same volume only. The caller
# supplies the lab-specific switch and confirmation, never production addresses.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][string]$PeerRoot,
    [Parameter(Mandatory)][scriptblock]$StopTestPrimary,
    [Parameter(Mandatory)][scriptblock]$ConfirmNewPrimary
)
$ErrorActionPreference = 'Stop'
$first = (Get-Item -LiteralPath $Root).FullName
$second = (Get-Item -LiteralPath $PeerRoot).FullName
if ($first -eq $second) { throw 'Use two separate test mounts' }
$name = 'brewfs-ha-' + [guid]::NewGuid().ToString('N') + '.bin'
$localFile = Join-Path $first $name
$peerFile = Join-Path $second $name
$share = [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete
$data = [byte[]]::new(2MB)
[Random]::new(119).NextBytes($data)

function Assert-BrewFileHash([string]$Path) {
    $expected = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($data))
    if ((Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash -ne $expected) {
        throw "Unexpected SHA-256 for $Path"
    }
}

function Assert-BrewExclusiveWriter {
    try {
        [IO.File]::Open($peerFile, 'Open', 'Write', $share).Dispose()
        throw "Second writer admitted for $peerFile"
    } catch {
        if (($_.Exception.GetBaseException().HResult -band 65535) -ne 32) { throw }
    }
}

$writer = [IO.File]::Open($localFile, 'CreateNew', 'ReadWrite', $share)
try {
    $writer.Write($data)
    $writer.Flush($true)
    Assert-BrewFileHash $peerFile
    Assert-BrewExclusiveWriter
    & $StopTestPrimary
    $elapsed = [Diagnostics.Stopwatch]::StartNew()
    Assert-BrewExclusiveWriter
    $elapsed.Stop()
    $confirmed = & $ConfirmNewPrimary
    if ($confirmed -isnot [bool] -or !$confirmed) { throw 'No confirmed promotion' }
    Assert-BrewFileHash $peerFile
    Assert-BrewExclusiveWriter
    $writer.Position = 0
    $writer.WriteByte(7)
    $writer.Flush($true)
    $data[0] = 7
    Assert-BrewFileHash $peerFile
} finally {
    $writer.Dispose()
}
$other = [IO.File]::Open($peerFile, 'Open', 'ReadWrite', $share)
try {
    $other.WriteByte(17)
    $other.Flush($true)
} finally {
    $other.Dispose()
}
$data[0] = 17
Assert-BrewFileHash $localFile
[IO.File]::Delete($localFile)
"PASS $name exclusive writer, original handle, handoff and SHA-256. Contending open took $($elapsed.ElapsedMilliseconds) ms."
