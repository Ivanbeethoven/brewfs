#requires -Version 5.1
# Run on a writable Windows test volume. A peer must be the same volume on a second mount.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Root,
    [string]$PeerRoot,
    [ValidateRange(1,1000)][int]$Rounds = 10,
    [int]$VisibilityTimeoutMs = 5000
)
$ErrorActionPreference = 'Stop'
if (-not ('BrewRenameProbe' -as [type])) {
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class BrewRenameProbe {
  [DllImport("kernel32.dll",CharSet=CharSet.Unicode, SetLastError=true)]
  static extern bool MoveFileExW(string source,string dest,uint flags);
  [DllImport("kernel32.dll",CharSet=CharSet.Unicode, SetLastError=true)]
  static extern bool CreateDirectoryW(string path, IntPtr attributes);
  public static int CreateDirectory(string path) {
    return CreateDirectoryW(path,IntPtr.Zero)?0:Marshal.GetLastWin32Error();
  }
  public static int Move(string source,string dest,bool replace) {
    return MoveFileExW(source,dest,replace?1u:0u)?0:Marshal.GetLastWin32Error();
  }
    public static int[] Race(string left,string right,string targetA,string targetB) {
        using(var start = new System.Threading.ManualResetEventSlim(false)) {
            var a = System.Threading.Tasks.Task.Run(() => {start.Wait(); return Move(left,targetA,false);});
            var b = System.Threading.Tasks.Task.Run(() => {start.Wait(); return Move(right,targetB,false);});
            start.Set();
            return new int[] {a.Result, b.Result};
        }
    }
}
'@
}

function Wait-BrewContent([string]$Path, [string]$Expected) {
    $watch = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ([IO.File]::Exists($Path) -and [IO.File]::ReadAllText($Path) -ceq $Expected) { return }
        Start-Sleep -Milliseconds 25
    } while ($watch.ElapsedMilliseconds -lt $VisibilityTimeoutMs)
    throw "Timed out waiting for expected data at $Path"
}
$name = 'brewfs-rename-' + [Guid]::NewGuid().ToString('N')
$dir = Join-Path (Get-Item -LiteralPath $Root).FullName $name
$null = New-Item -ItemType Directory -Path $dir
$a = Join-Path $dir 'source.txt'
$b = Join-Path $dir 'sub\dest.txt'
$upper = Join-Path $dir 'sub\DEST.txt'
$sub = Join-Path $dir 'sub'
$files = [Collections.Generic.List[string]]::new()
foreach ($path in @($a,$b,$upper)) { $files.Add($path) }
try {
    $null = New-Item -ItemType Directory -Path $sub
    $duplicate = [BrewRenameProbe]::CreateDirectory($sub)
    if ($duplicate -ne 183) { throw "Repeated CreateDirectoryW returned $duplicate, expected ERROR_ALREADY_EXISTS" }
    Write-Output 'PASS duplicate CreateDirectoryW returns ERROR_ALREADY_EXISTS'
    [IO.File]::WriteAllText($a,'source-data')
    [IO.File]::WriteAllText($b,'old')
    $rc = [BrewRenameProbe]::Move($a,$b,$false)
    if ($rc -notin 80,183) { throw "Move without replacement returned $rc" }
    $locked = [IO.File]::Open($b,'Open','Read','Read')
    try {
        if ([BrewRenameProbe]::Move($a,$b,$true) -eq 0) { throw 'Replaced a locked target' }
    } finally { $locked.Dispose() }
    if ([IO.File]::ReadAllText($a) -cne 'source-data' -or [IO.File]::ReadAllText($b) -cne 'old') {
        throw 'Failed move changed source or destination'
    }
    Write-Output 'PASS collision and sharing failure preserve both files'
    $handle = [IO.File]::Open($a,'Open','ReadWrite','ReadWrite,Delete')
    try {
        $rc = [BrewRenameProbe]::Move($a,$b,$true)
        if ($rc) { throw "Cross-directory replacement failed with $rc" }
        [IO.File]::WriteAllText($a,'new source')
        $null = $handle.Seek(0,'End')
        $handle.WriteByte(65)
        $handle.Flush($true)
        if ($handle.Length -ne 12) { throw 'Old handle no longer tracks the moved file' }
    } finally { $handle.Dispose() }
    if ([IO.File]::ReadAllText($b) -cne 'source-dataA' -or [IO.File]::ReadAllText($a) -cne 'new source') {
        throw 'Open handle followed a reused path'
    }
    Write-Output 'PASS open-handle write and explicit Flush after cross-directory replacement and path reuse'
    $rc = [BrewRenameProbe]::Move($b,$upper,$false)
    if ($rc -or -not ([IO.Directory]::GetFiles($sub) -ccontains $upper)) {
        throw "Case-only move failed with $rc"
    }
    Write-Output 'PASS case-only rename'
    if ($PeerRoot) {
        $peer = Join-Path (Get-Item -LiteralPath $PeerRoot).FullName $name
        Wait-BrewContent (Join-Path $peer 'sub\DEST.txt') 'source-dataA'
        foreach ($i in 1..$Rounds) {
            $left = Join-Path $dir "left-$i"
            $right = Join-Path $peer "right-$i"
            $dest = Join-Path $dir "dest-$i"
            $other = Join-Path $peer "dest-$i"
            foreach ($path in @($left,$right,$dest)) { $files.Add($path) }
            [IO.File]::WriteAllText($left,'left')
            [IO.File]::WriteAllText($right,'right')
            $codes = [BrewRenameProbe]::Race($left,$right,$dest,$other)
            if ($codes[0] -eq 0 -and $codes[1] -in 80,183) {
                $winner = 'left'
                Wait-BrewContent $right 'right'
            } elseif ($codes[1] -eq 0 -and $codes[0] -in 80,183) {
                $winner = 'right'
                Wait-BrewContent $left 'left'
            } else { throw "Round $i expected one winner and one collision, got $codes" }
            Wait-BrewContent $dest $winner
            Wait-BrewContent $other $winner
        }
        Write-Output "PASS $Rounds two-client no-replace races"
    }
} finally {
    foreach ($path in $files) {
        if ([IO.File]::Exists($path)) { [IO.File]::Delete($path) }
    }
    if ([IO.Directory]::Exists($sub)) { [IO.Directory]::Delete($sub) }
    [IO.Directory]::Delete($dir)
}
