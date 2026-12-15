# Run only against a disposable test volume. The probe uses a new private
# directory and cleans up its own file and empty directory on exit.
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [string]$Root,
    [switch]$CheckCaseAliases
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
} finally {
    if (Test-Path -LiteralPath $path -PathType Leaf) {
        Remove-Item -LiteralPath $path
    }
    [IO.Directory]::Delete($dir, $false)
}
