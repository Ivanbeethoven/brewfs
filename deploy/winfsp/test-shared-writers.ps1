#requires -Version 7.0
# One role per independent Windows mount. Use a fresh GUID on a disposable
# volume. Coordination uses only immutable markers in that shared directory.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Root,
    [Parameter(Mandatory)][ValidateSet('A','B')][string]$Role,
    [Parameter(Mandatory)][guid]$RunId,
    [ValidateRange(1,1000)][int]$Rounds = 10,
    [ValidateRange(1,600)][int]$TimeoutSeconds = 60
)
$ErrorActionPreference = 'Stop'
$Role = $Role.ToUpperInvariant()
$peer = if ($Role -eq 'A') { 'B' } else { 'A' }
$share = [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete
$directory = Join-Path (Get-Item -LiteralPath $Root).FullName ("brewfs-writers-" + $RunId.ToString('N'))
$wins = 0

function Send-BrewSignal([string]$Name) {
    [IO.File]::Open("$prefix-$Role-$Name", 'CreateNew', 'Write', $share).Dispose()
}

function Wait-BrewSignal([string]$Name, [string]$Unexpected) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    while (![IO.File]::Exists("$prefix-$peer-$Name")) {
        if ($Unexpected -and [IO.File]::Exists("$prefix-$peer-$Unexpected")) {
            throw "Round $round both clients reported $Unexpected"
        }
        if ($timer.Elapsed.TotalSeconds -ge $TimeoutSeconds) {
            throw "Round $round timed out waiting for $peer-$Name in $directory"
        }
        Start-Sleep -Milliseconds 50
    }
}

function Open-BrewWriter {
    try {
        return [IO.File]::Open($file, 'Open', 'ReadWrite', $share)
    } catch {
        # Only ERROR_SHARING_VIOLATION counts. Missing data and a denied
        # permission must never be mistaken for a healthy exclusive writer.
        if ($_.Exception.GetBaseException().HResult -ne [int]0x80070020) { throw }
        return $null
    }
}

function Assert-BrewReadOnly([string]$Expected) {
    $other = Open-BrewWriter
    if ($other) {
        $other.Dispose()
        throw "Round $round admitted a second writer for $file"
    }
    $reader = [IO.File]::Open($file, 'Open', 'Read', $share)
    try {
        $text = [IO.StreamReader]::new($reader)
        try { $actual = $text.ReadToEnd() } finally { $text.Dispose() }
        if ($actual -cne $Expected) { throw "Round $round expected '$Expected', got '$actual'" }
    } finally { $reader.Dispose() }
    Send-BrewSignal 'read'
}

function Write-BrewWhileHeld([IO.FileStream]$Handle, [switch]$First) {
    try {
        if ($First) {
            Send-BrewSignal 'won'
            Wait-BrewSignal 'blocked' 'won'
        }
        $bytes = [Text.Encoding]::UTF8.GetBytes("$round-$Role")
        $Handle.Write($bytes, 0, $bytes.Length)
        $Handle.Flush($true)
        Send-BrewSignal 'saved'
        Wait-BrewSignal 'read'
    } finally { $Handle.Dispose() }
    Send-BrewSignal 'released'
}

if ($Role -eq 'A') {
    New-Item -ItemType Directory -Path $directory -ErrorAction Stop | Out-Null
}
for ($round = 1; $round -le $Rounds; $round++) {
    $prefix = Join-Path $directory "$Rounds-$round"
    $file = "$prefix.bin"
    if ($Role -eq 'A') {
        [IO.File]::Open($file, 'CreateNew', 'Write', $share).Dispose()
        Send-BrewSignal 'seed'
    } else {
        Wait-BrewSignal 'seed'
    }
    Send-BrewSignal 'ready'
    Wait-BrewSignal 'ready'
    $writer = Open-BrewWriter
    if ($writer) {
        $wins++
        Write-BrewWhileHeld $writer -First
        Wait-BrewSignal 'saved'
        Assert-BrewReadOnly "$round-$peer"
        Wait-BrewSignal 'released'
    } else {
        Send-BrewSignal 'blocked'
        Wait-BrewSignal 'won' 'blocked'
        Wait-BrewSignal 'saved'
        Assert-BrewReadOnly "$round-$peer"
        Wait-BrewSignal 'released'
        $next = Open-BrewWriter
        if (!$next) { throw "Round $round failed to hand off $file" }
        Write-BrewWhileHeld $next
    }
}
"PASS role=$Role rounds=$Rounds first_wins=$wins handoffs=$Rounds run=$RunId"
