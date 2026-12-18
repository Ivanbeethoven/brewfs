# Run only against a disposable test volume. The probe uses a new private
# directory and cleans up its own file and empty directory on exit.
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [string]$Root,
    [switch]$CheckCaseAliases,
    [switch]$CheckStreams,
    [switch]$CheckConcurrentWrites,
    # Only for two mounts with BREWFS_WINFSP_SINGLE_WRITER=0.
    [switch]$AllowPeerWriters,
    [string]$PeerRoot,
    [ValidateRange(1,60000)][int]$VisibilityTimeoutMs = 12000
)
$ErrorActionPreference = "Stop"
$parent = Get-Item -LiteralPath $Root
if (-not $parent.PSIsContainer -or $parent.PSProvider.Name -ne "FileSystem") {
    throw "Root must be a filesystem directory"
}
$dir = Join-Path $parent.FullName ("brewfs-smoke-" + [guid]::NewGuid().ToString("N"))
$path = Join-Path $dir "Case.txt"
$null = New-Item -ItemType Directory -Path $dir
try {
    $null = Get-Acl -LiteralPath $dir
    foreach ($pair in @(@(10000,1000), @(10000,4097), @(10000,5000), @(10000,9999),
                           @(5000,500), @(10000,0), @(4096,5000))) {
        $initial, $target = $pair
        $data = [Text.Encoding]::ASCII.GetBytes(("A" * $initial))
        [IO.File]::WriteAllBytes($path, $data)
        $handle = [IO.File]::Open($path, "Open", "ReadWrite", "None")
        try {
            $handle.SetLength($target)
            $handle.Flush()
        } finally {
            $handle.Dispose()
        }
        $actual = [IO.File]::ReadAllBytes($path)
        $size = (Get-Item -LiteralPath $path).Length
        if ($size -ne $target -or $actual.Length -ne $target) {
            throw "SetLength($target) from $initial returned size $size and read length $($actual.Length)"
        }
        for ($i = 0; $i -lt $target; $i++) {
            $expected = if ($i -lt $initial) { 65 } else { 0 }
            if ($actual[$i] -ne $expected) { throw "Wrong byte at offset $i after SetLength($target)" }
        }
        Write-Output "PASS SetLength $initial -> $target"
    }
    $null = Get-Acl -LiteralPath $path
    Write-Output "PASS directory and file Get-Acl"
    if ($CheckCaseAliases) {
        $aliasPath = Join-Path $dir "case.txt"
        # Open an existing alias only. Never create a second name.
        $aliasHandle = [IO.File]::Open($aliasPath, "Open", "ReadWrite", "None")
        try {
            $aliasHandle.SetLength(1)
            $aliasHandle.WriteByte(66)
        } finally {
            $aliasHandle.Dispose()
        }
        $upper = Join-Path $dir "CASE.TXT"
        if ([IO.File]::ReadAllText($upper) -ne "B" -or [IO.File]::ReadAllText($path) -ne "B" -or
            @(Get-ChildItem -LiteralPath $dir).Count -ne 1) { throw "Case aliases diverged" }
        Write-Output "PASS case-insensitive reopen and update"
    }
    foreach ($item in @($path, $dir)) {
        $original = [IO.File]::GetAttributes($item)
        $mask = [IO.FileAttributes]::Hidden -bor [IO.FileAttributes]::System
        try {
            [IO.File]::SetAttributes($item, ($original -bor $mask))
            $actual = [IO.File]::GetAttributes($item)
            $listed = Get-ChildItem -LiteralPath (Split-Path -Parent $item) -Force |
                Where-Object { $_.Name -ceq [IO.Path]::GetFileName($item) }
            if (($actual -band $mask) -ne $mask -or ($listed.Attributes -band $mask) -ne $mask) {
                throw "Hidden/system attributes missing on $item"
            }
        } finally {
            [IO.File]::SetAttributes($item, $original)
        }
        if ([IO.File]::GetAttributes($item) -band $mask) { throw "Attributes not cleared on $item" }
    }
    Write-Output "PASS hidden and system attributes on file and directory"

    if ($CheckStreams) {
        $before = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
        Set-Content -LiteralPath $path -Stream BrewProbe -Encoding Ascii -Value "stream data" -NoNewline
        if ((Get-Content -LiteralPath $path -Stream BrewProbe -Raw) -cne "stream data" -or
            (Get-Item -LiteralPath $path -Stream BrewProbe).Length -ne 11) { throw "Named stream mismatch" }
        if ($PSVersionTable.PSVersion.Major -ge 7) {
            $writeStream = Join-Path $PSScriptRoot 'write-stream.ps1'
            $limit = [byte[]]::new(65536)
            $limit[-1] = 73
            & $writeStream -LiteralPath $path -Stream BrewProbe -Bytes $limit
            foreach ($case in @(@('BrewProbe',70000),@('Second',1))) {
                try {
                    & $writeStream -LiteralPath $path -Stream $case[0] -Bytes ([byte[]]::new($case[1]))
                    throw "Oversize named stream accepted"
                } catch {
                    if ($_.Exception.Message -ne 'BrewFS named streams exceed 65536 bytes') { throw }
                }
            }
            if ([Convert]::ToBase64String([IO.File]::ReadAllBytes($path + ':BrewProbe')) -cne
                [Convert]::ToBase64String($limit)) { throw "Rejected write modified the stream" }
            & $writeStream -LiteralPath $path -Stream BrewProbe -Bytes ([byte[]]@(65,66))
            Write-Output "PASS named stream limit, rejected replacement, aggregate quota and shrink"
        }
        Remove-Item -LiteralPath $path -Stream BrewProbe
        if ((Get-Item -LiteralPath $path -Stream * | Where-Object Stream -eq "BrewProbe") -or
            $before -ne (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash) {
            throw "Deleting the stream changed the base file or did not remove the stream"
        }
        Write-Output "PASS named stream and unchanged primary file"
    }
    # Use ordinary writes past EOF. The WinFsp driver does not dispatch FSCTL_SET_SPARSE.
    $handle = [IO.File]::Open($path, "Create", "Write", "None")
    try {
        $handle.Position = 1048583
        $handle.WriteByte(90)
        $handle.Flush()
    } finally { $handle.Dispose() }
    $hole = [IO.File]::ReadAllBytes($path)
    if ($hole.Length -ne 1048584 -or $hole[-1] -ne 90 -or
        [Array]::LastIndexOf($hole,[byte]0) -ne 1048582) { throw "Sparse size or tail mismatch" }
    $hole[-1] = 0
    if ([Convert]::ToBase64String($hole) -cne [Convert]::ToBase64String([byte[]]::new($hole.Length))) {
        throw "Expected zero-filled sparse gap"
    }
    Write-Output "PASS seek past EOF, read hole and verify tail"

    # An explicit EOF extension used to persist a null block count. Redis
    # rejected the coalesced four-byte commit even though seeking alone worked.
    $sparse = Join-Path $dir 'extended.bin'
    try {
        $writer = [IO.File]::Open($sparse, 'CreateNew', 'ReadWrite', 'None')
        try {
            $writer.SetLength(64MB)
            $writer.Position = 64MB - 4
            $writer.Write([byte[]]@(1, 2, 3, 4), 0, 4)
            $writer.Flush($true)
        } finally { $writer.Dispose() }
        $other = if ($PeerRoot) { Join-Path (Join-Path $PeerRoot (Split-Path $dir -Leaf)) 'extended.bin' } else { $sparse }
        $reader = [IO.File]::OpenRead($other)
        try {
            $reader.Position = 64MB - 8
            $tail = [byte[]]::new(8)
            if ($reader.Length -ne 64MB -or $reader.Read($tail, 0, 8) -ne 8 -or
                ($tail -join ',') -ne '0,0,0,0,1,2,3,4') { throw 'Sparse extension mismatch' }
        } finally { $reader.Dispose() }
        Write-Output 'PASS SetLength, coalesced tail and sparse peer read'
    } finally { [IO.File]::Delete($sparse) }

    if ($CheckConcurrentWrites) {
        [IO.File]::WriteAllBytes($path,[byte[]]::new(0))
        $writers = @()
        $pending = @()
        $expected = [byte[]]::new(40*8192)
        try {
            for ($i = 39; $i -ge 0; $i--) {
                $w = [IO.FileStream]::new($path,"Open","Write","ReadWrite",4096,$true)
                $writers += $w
                $w.Position = $i * 8192
                $segment = [Text.Encoding]::ASCII.GetBytes(([string][char](65+$i)) * 8192)
                $segment.CopyTo($expected,$i*8192)
                $pending += $w.WriteAsync($segment,0,8192)
            }
            [Threading.Tasks.Task]::WaitAll([Threading.Tasks.Task[]]$pending)
            foreach ($w in $writers) { $w.Flush() }
        } finally {
            foreach ($w in $writers) { $w.Dispose() }
        }
        if ([Convert]::ToBase64String([IO.File]::ReadAllBytes($path)) -cne [Convert]::ToBase64String($expected)) {
            throw "Parallel writes changed or lost a range"
        }
        Write-Output "PASS 40 concurrent 8192-byte ranges"
    }

    if ($PeerRoot) {
        $remoteDir = Join-Path (Get-Item -LiteralPath $PeerRoot).FullName ([IO.Path]::GetFileName($dir))
        function Assert-BrewFsVisibility([string]$Name,[bool]$Exists) {
            $timer = [Diagnostics.Stopwatch]::StartNew()
            while ([IO.File]::Exists($Name) -ne $Exists) {
                if ($timer.ElapsedMilliseconds -gt $VisibilityTimeoutMs) {throw "Visibility timeout for $Name, expected $Exists"}
                Start-Sleep -Milliseconds 20
            }
            Write-Output "PASS visibility $Exists in $($timer.ElapsedMilliseconds) ms"
        }
        Assert-BrewFsVisibility (Join-Path $remoteDir "Case.txt") $true
        $null = Get-ChildItem -LiteralPath $remoteDir
        for ($round = 1; $round -le 10; $round++) {
            $name = "remote-$round.txt"
            $remote = Join-Path $remoteDir $name
            $probe = Join-Path $dir $name
            Assert-BrewFsVisibility $remote $false
            try {
                [IO.File]::WriteAllText($probe,"peer")
                $sinceClose = [Diagnostics.Stopwatch]::StartNew()
                Assert-BrewFsVisibility $remote $true
                # Read exactly once. Waiting for correct contents would hide a stale EOF.
                $first = [IO.File]::ReadAllText($remote)
                if ($first -cne "peer") {
                    throw "Wrong contents on peer, round $round, first length $($first.Length), $($sinceClose.ElapsedMilliseconds) ms after close"
                }
                [IO.File]::Delete($probe)
                Assert-BrewFsVisibility $remote $false
            } finally {
                if ([IO.File]::Exists($probe)) { [IO.File]::Delete($probe) }
            }
        }
        Write-Output "PASS all 10 peer first reads"
        # Keep the previous reader alive. Cleanup and Close are separate on
        # WinFsp, and a second open must not inherit the earlier, larger EOF.
        $local = Join-Path $dir 'reopen.bin'
        $remote = Join-Path $remoteDir 'reopen.bin'
        $writer = [IO.File]::Open($local, 'CreateNew', 'ReadWrite', 'ReadWrite')
        try {
            $writer.SetLength(3867085)
            $writer.Position = 481863
            $writer.WriteByte(71)
            $writer.Flush($true)
            $held = [IO.File]::Open($remote, 'Open', 'Read', 'ReadWrite')
            try {
                if ($held.Length -ne 3867085) { throw 'Initial EOF mismatch' }
                $held.Position = 481863
                if ($held.ReadByte() -ne 71) { throw 'Initial data mismatch' }
                $writer.SetLength(4096)
                $writer.Position = 1271803
                $writer.WriteByte(90)
                $writer.Flush($true)
                foreach ($iteration in 1..3) {
                    $bytes = [IO.File]::ReadAllBytes($remote)
                    if ($bytes.Length -ne 1271804 -or $bytes[481863] -ne 0 -or $bytes[-1] -ne 90) {
                        throw "Wrong peer EOF or stale data after shrink, iteration $iteration, length $($bytes.Length)"
                    }
                }
                Write-Output 'PASS peer shrink, fresh EOF on reopen with an older reader still open'
            } finally { $held.Dispose() }
        } finally {
            $writer.Dispose()
            [IO.File]::Delete($local)
        }


        # Hold a handle with a cached EOF of zero while another mount commits
        # the data. Shrinking and extending must never expose the deleted tail.
        foreach ($offset in @(14884,0)) {
            $name = "truncate-$offset.bin"
            $local = Join-Path $dir $name
            $remote = Join-Path $remoteDir $name
            $owner = [IO.File]::Open($local,"CreateNew","ReadWrite","ReadWrite")
            if (!$AllowPeerWriters) {
                $owner.Dispose()
                $owner = [IO.File]::Open($local,"Open","Read","ReadWrite")
                if ($owner.Length -ne 0) { throw 'Initial peer truncate EOF mismatch' }
            }
            try {
                try {
                    Assert-BrewFsVisibility $remote $true
                    $peer = [IO.File]::Open($remote,"Open","ReadWrite","ReadWrite")
                    try {
                        $peer.Position = $offset
                        $data = [Text.Encoding]::ASCII.GetBytes("H" * (17080 - $offset))
                        $peer.Write($data,0,$data.Length)
                        $peer.Flush($true)
                    } finally { $peer.Dispose() }
                    if (!$AllowPeerWriters) {
                        # Reopen for write after the peer hands off its reservation.
                        $reader = $owner
                        try { $owner = [IO.File]::Open($local,"Open","ReadWrite","ReadWrite") }
                        finally { $reader.Dispose() }
                    }
                    $owner.SetLength(4096)
                    $owner.SetLength(17080)
                    $owner.Flush($true)
                } finally { $owner.Dispose() }
                $actual = [IO.File]::ReadAllBytes($local)
                $expected = [byte[]]::new(17080)
                if ($offset -eq 0) { [Array]::Copy($data,$expected,4096) }
                if ([Convert]::ToBase64String($actual) -cne [Convert]::ToBase64String($expected)) {
                    throw "Peer write at $offset followed by shrink and regrow changed the prefix or exposed old bytes"
                }
                Write-Output "PASS peer write at $offset, truncate to 4096 and extend to 17080"
            } finally {
                [IO.File]::Delete($local)
            }
        }
    }
} finally {
    if (Test-Path -LiteralPath $path -PathType Leaf) {
        Remove-Item -LiteralPath $path
    }
    [IO.Directory]::Delete($dir, $false)
}
