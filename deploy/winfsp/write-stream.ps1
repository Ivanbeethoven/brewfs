#requires -Version 7.0
# Write a small BrewFS named stream from already encoded bytes. Set-Content
# can split a value into multiple writes and ignore a failed final fragment.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$LiteralPath,
    [Parameter(Mandatory)][ValidatePattern('^[^:\\/\x00]{1,255}$')][string]$Stream,
    [Parameter(Mandatory)][AllowEmptyCollection()][byte[]]$Bytes
)
$ErrorActionPreference = 'Stop'
$file = Get-Item -LiteralPath $LiteralPath -Force
if ($file -isnot [IO.FileInfo] -or $file.FullName.Substring(2).Contains(':')) {
    throw 'Provide the existing base file separately from the stream name'
}
if ($Bytes.Length -gt 65536) { throw 'BrewFS named streams exceed 65536 bytes' }
$others = @(Get-Item -LiteralPath $file.FullName -Stream * -Force |
    Where-Object { $_.Stream -ne ':$DATA' -and $_.Stream -ne $Stream })
if ($others.Count -ge 16) { throw 'BrewFS allows at most 16 named streams' }
$total = $Bytes.Length
foreach ($entry in $others) { $total += $entry.Length }
if ($total -gt 65536) { throw 'BrewFS named streams exceed 65536 bytes' }

# Open without truncating. The Redis adapter also enforces the aggregate
# quota atomically if a peer changed another stream since enumeration.
$target = $file.FullName + ':' + $Stream
$handle = [IO.File]::Open($target, 'OpenOrCreate', 'Write', 'None')
try {
    $handle.Write($Bytes, 0, $Bytes.Length)
    $handle.SetLength($Bytes.Length)
    $handle.Flush($true)
} finally {
    $handle.Dispose()
}
$actual = [IO.File]::ReadAllBytes($target)
if ([Convert]::ToBase64String($actual) -cne [Convert]::ToBase64String($Bytes)) {
    throw 'Named stream readback mismatch'
}
