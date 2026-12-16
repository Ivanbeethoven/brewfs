#requires -Version 5.1
# Exercise the editor save sequence on a writable BrewFS WinFsp mount.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Root)
$ErrorActionPreference = 'Stop'
if (-not ('BrewFSReplaceProbe' -as [type])) {
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class BrewFSReplaceProbe {
    [DllImport("advapi32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    public static extern bool GetFileSecurityW(string path, uint info, byte[] descriptor, uint size, out uint needed);
    [DllImport("advapi32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    public static extern bool SetFileSecurityW(string path, uint info, byte[] descriptor);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    public static extern bool ReplaceFileW(string target, string source, string backup, uint flags, IntPtr exclude, IntPtr reserved);
    public static byte[] Dacl(string path) {
        uint n;
        GetFileSecurityW(path,4,null,0,out n);
        var buffer = new byte[n];
        if (!GetFileSecurityW(path,4,buffer,n,out n)) throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        return buffer;
    }
    public static int Copy(string path,byte[] dacl) {
        return SetFileSecurityW(path,4,dacl)?0:Marshal.GetLastWin32Error();
    }
    public static int Replace(string path,string source,string backup) {
        // PowerShell converts $null to an empty string for a managed string parameter.
        if (String.IsNullOrEmpty(backup)) backup = null;
        return ReplaceFileW(path,source,backup,0,IntPtr.Zero,IntPtr.Zero)?0:Marshal.GetLastWin32Error();
    }
}
'@
}
$dir = Join-Path (Get-Item -LiteralPath $Root).FullName ('brewfs-replace-' + [Guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $dir
$dst = Join-Path $dir 'original.txt'
$tmp = Join-Path $dir 'save.tmp'
$backup = Join-Path $dir 'previous.bak'
try {
    [IO.File]::WriteAllText($dst, 'old contents')
    $expected = [BrewFSReplaceProbe]::Dacl($dst)
    foreach ($withBackup in @($false,$true)) {
        $before = [IO.File]::ReadAllText($dst)
        $after = if ($withBackup) { 'final version' } else { 'edit' }
        [IO.File]::WriteAllText($tmp, $after)
        $rc = [BrewFSReplaceProbe]::Copy($tmp, $expected)
        if ($rc) { throw "SetFileSecurityW(DACL) failed with $rc" }
        # Also test a sharing violation. No delete-and-copy fallback is allowed.
        $lock = [IO.File]::Open($dst,'Open','Read','Read')
        try {
            if ([BrewFSReplaceProbe]::Replace($dst, $tmp, $null) -eq 0) {
                throw 'Replaced a file held without delete sharing'
            }
        } finally { $lock.Dispose() }
        if ([IO.File]::ReadAllText($dst) -cne $before -or [IO.File]::ReadAllText($tmp) -cne $after) {
            throw 'Failed replace changed a file'
        }
        if ($withBackup) {
            $rc = [BrewFSReplaceProbe]::Replace($dst, $tmp, $backup)
        } else {
            $rc = [BrewFSReplaceProbe]::Replace($dst, $tmp, $null)
        }
        if ($rc) { throw "ReplaceFileW failed with $rc (backup=$withBackup)" }
        if ([IO.File]::Exists($tmp) -or [IO.File]::ReadAllText($dst) -cne $after -or
            ($withBackup -and [IO.File]::ReadAllText($backup) -cne $before)) {
            throw 'Wrong replacement, temporary file or backup contents'
        }
        if ([Convert]::ToBase64String([BrewFSReplaceProbe]::Dacl($dst)) -cne [Convert]::ToBase64String($expected)) {
            throw 'DACL changed after replacement'
        }
        Write-Output "PASS DACL copy, sharing violation and ReplaceFileW (backup=$withBackup)"
    }

    # A real DACL modification must never be acknowledged without persistence.
    $changed = [Security.AccessControl.RawSecurityDescriptor]::new($expected, 0)
    $ace = $changed.DiscretionaryAcl[0]
    $ace.AccessMask = $ace.AccessMask -band (-bnot 2)
    $bytes = [byte[]]::new($changed.BinaryLength)
    $changed.GetBinaryForm($bytes, 0)
    if ([BrewFSReplaceProbe]::Copy($dst, $bytes) -eq 0 -or
        [Convert]::ToBase64String([BrewFSReplaceProbe]::Dacl($dst)) -cne [Convert]::ToBase64String($expected)) {
        throw 'Changed DACL accepted or applied'
    }
    Write-Output 'PASS rejected modified DACL'
} finally {
    foreach ($path in @($dst,$tmp,$backup)) {
        if ([IO.File]::Exists($path)) { [IO.File]::Delete($path) }
    }
    [IO.Directory]::Delete($dir)
}
