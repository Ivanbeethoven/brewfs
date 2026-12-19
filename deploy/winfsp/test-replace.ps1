#requires -Version 5.1
# Exercise the editor save sequence on a writable BrewFS WinFsp mount.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Root,
    [string]$PeerRoot,
    [switch]$CheckPersistentAcl,
    [int]$VisibilityTimeoutMs = 5000
)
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
    public static int Protect(string path,byte[] dacl) {
        return SetFileSecurityW(path,0x80000004u,dacl)?0:Marshal.GetLastWin32Error();
    }
    public static int Replace(string path,string source,string backup) {
        // PowerShell converts $null to an empty string for a managed string parameter.
        if (String.IsNullOrEmpty(backup)) backup = null;
        return ReplaceFileW(path,source,backup,0,IntPtr.Zero,IntPtr.Zero)?0:Marshal.GetLastWin32Error();
    }
}
'@
}
function Test-BrewSameDacl([byte[]]$Left, [byte[]]$Right) {
    # ReplaceFileW can set SE_DACL_AUTO_INHERITED even when every ACE and
    # the protection state are unchanged. Ignore only this notification bit.
    $a = $Left.Clone()
    $b = $Right.Clone()
    $a[3] = $a[3] -band 0xfb
    $b[3] = $b[3] -band 0xfb
    return [Convert]::ToBase64String($a) -ceq [Convert]::ToBase64String($b)
}
$dir = Join-Path (Get-Item -LiteralPath $Root).FullName ('brewfs-replace-' + [Guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $dir
$dst = Join-Path $dir 'original.txt'
$tmp = Join-Path $dir 'save.tmp'
$backup = Join-Path $dir 'previous.bak'
try {
    [IO.File]::WriteAllText($dst, 'old contents')
    $expected = [BrewFSReplaceProbe]::Dacl($dst)
    if ($CheckPersistentAcl) {
        # Mark the target with a distinct explicit read ACE. Comparing two
        # identical default descriptors would miss loss of the persisted ACL.
        $user = [Security.Principal.WindowsIdentity]::GetCurrent().User
        $access = [Security.AccessControl.RawSecurityDescriptor]::new($expected, 0)
        $entry = [Security.AccessControl.CommonAce]::new(0, 0, 0x120089, $user, $false, $null)
        $access.DiscretionaryAcl.InsertAce($access.DiscretionaryAcl.Count, $entry)
        $expected = [byte[]]::new($access.BinaryLength)
        $access.GetBinaryForm($expected, 0)
        # BF-21. Supply protection via SECURITY_INFORMATION even when the
        # source descriptor itself is unprotected.
        $expected[3] = $expected[3] -band 0xef
        $rc = [BrewFSReplaceProbe]::Protect($dst, $expected)
        $expected[3] = $expected[3] -bor 0x10
        if ($rc -or -not (Test-BrewSameDacl ([BrewFSReplaceProbe]::Dacl($dst)) $expected)) {
            throw "Custom DACL not persisted (error $rc)"
        }
    }
    foreach ($withBackup in @($false,$true)) {
        $before = [IO.File]::ReadAllText($dst)
        $after = if ($withBackup) { 'final version' } else { 'edit' }
        [IO.File]::WriteAllText($tmp, $after)
        $rc = if ($CheckPersistentAcl) {
            [BrewFSReplaceProbe]::Protect($tmp, $expected)
        } else {
            [BrewFSReplaceProbe]::Copy($tmp, $expected)
        }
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
        if (-not (Test-BrewSameDacl ([BrewFSReplaceProbe]::Dacl($dst)) $expected)) {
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
    $rc = [BrewFSReplaceProbe]::Copy($dst, $bytes)
    if ($rc -ne 0) {
        if ($CheckPersistentAcl -or $rc -ne 50 -or
            -not (Test-BrewSameDacl ([BrewFSReplaceProbe]::Dacl($dst)) $expected)) {
            throw "SetFileSecurityW changed DACL failed with $rc"
        }
        Write-Output 'PASS backend without ACL persistence rejected a DACL change'
    } else {
        try {
            $paths = @($dst)
            if ($PeerRoot) {
                $paths += Join-Path (Join-Path $PeerRoot (Split-Path $dir -Leaf)) (Split-Path $dst -Leaf)
            }
            foreach ($path in $paths) {
                $timer = [Diagnostics.Stopwatch]::StartNew()
                while (-not [IO.File]::Exists($path) -and $timer.ElapsedMilliseconds -lt $VisibilityTimeoutMs) {
                    Start-Sleep -Milliseconds 25
                }
                $actual = [BrewFSReplaceProbe]::Dacl($path)
                if ([Convert]::ToBase64String($actual) -cne [Convert]::ToBase64String($bytes)) {
                    throw "Changed DACL missing on $path"
                }
                try {
                    $writer = [IO.File]::Open($path, 'Open', 'Write', 'ReadWrite')
                    $writer.Dispose()
                    throw "File still writable after revoking write data on $path"
                } catch [UnauthorizedAccessException] { }
            }
            Write-Output 'PASS changed DACL readback and denial of a new write handle'
        } finally {
            $rc = [BrewFSReplaceProbe]::Copy($dst, $expected)
            if ($rc) { throw "Cannot restore the original DACL (error $rc)" }
        }
        [IO.File]::WriteAllText($dst, 'writable again')
        if ([IO.File]::ReadAllText($dst) -cne 'writable again') { throw 'Write after restore failed' }
        Write-Output 'PASS restored original DACL and write access'
    }
} finally {
    foreach ($path in @($dst,$tmp,$backup)) {
        if ([IO.File]::Exists($path)) { [IO.File]::Delete($path) }
    }
    [IO.Directory]::Delete($dir)
}
