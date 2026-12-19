# Run against an isolated writable Redis test volume. The two mounts must
# see the same root. The link test needs Windows symlink creation privileges.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $Root,
    [Parameter(Mandatory)][string] $PeerRoot,
    [switch] $CheckLinks
)
$ErrorActionPreference = 'Stop'
$name = 'brewfs-inherit-' + [guid]::NewGuid().ToString('N')
$folder = Join-Path $Root $name
$peer = Join-Path $PeerRoot $name
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User
[void][IO.Directory]::CreateDirectory($folder)
try {
    $acl = Get-Acl -LiteralPath $folder
    $rule = [Security.AccessControl.FileSystemAccessRule]::new(
        $sid, 'FullControl', 'ObjectInherit,ContainerInherit', 'None', 'Allow')
    $acl.AddAccessRule($rule)
    Set-Acl -LiteralPath $folder -AclObject $acl
    $parent = Get-Acl -LiteralPath $peer
    if (!$parent.GetAccessRules($true, $false, [Security.Principal.SecurityIdentifier]).Where({
        $_.IdentityReference -eq $sid -and ($_.InheritanceFlags -band 3) -eq 3
    }).Count) { throw 'Peer did not see the new inheritable rule' }
    $nested = Join-Path $folder 'nested'
    [void][IO.Directory]::CreateDirectory($nested)
    $file = Join-Path $nested 'target'
    [IO.File]::WriteAllText($file, 'child data')
    foreach ($child in @('nested', 'nested\target')) {
        $childAcl = Get-Acl -LiteralPath (Join-Path $peer $child)
        $inherited = $childAcl.GetAccessRules($false, $true, [Security.Principal.SecurityIdentifier])
        if (!$inherited.Where({ $_.IdentityReference -eq $sid }).Count) {
            throw "Missing inherited ACE on $child"
        }
    }
    Write-Output 'PASS Set-Acl, peer readback, nested directory and file inheritance'
    if ($CheckLinks) {
        $link = Join-Path $nested 'relative'
        [void][IO.File]::CreateSymbolicLink($link, 'target')
        $other = Join-Path $peer 'nested\relative'
        if ([IO.File]::ReadAllText($other) -cne 'child data') { throw 'Link read failed' }
        [IO.File]::Delete($link)
        if ([IO.File]::ReadAllText($file) -cne 'child data') { throw 'Deleting link modified target' }
        Write-Output 'PASS relative link and target preservation'
        $alias = Join-Path $folder 'relative-dir'
        [void][IO.Directory]::CreateSymbolicLink($alias, 'nested')
        try {
            if ([IO.File]::ReadAllText((Join-Path $peer 'relative-dir\target')) -cne 'child data') {
                throw 'Directory link read failed'
            }
        } finally { [IO.Directory]::Delete($alias) }
        if ([IO.File]::ReadAllText($file) -cne 'child data') { throw 'Directory link changed target' }
        Write-Output 'PASS relative directory link and target preservation'
    }
} finally {
    # Only touch the names created by this probe. Never follow links recursively.
    if ([IO.Directory]::Exists((Join-Path $folder 'nested'))) {
        foreach ($child in @('nested\relative', 'nested\target')) {
            [IO.File]::Delete((Join-Path $folder $child))
        }
        [IO.Directory]::Delete((Join-Path $folder 'nested'))
    }
    [IO.Directory]::Delete($folder)
}
