#requires -Version 7.0
# Legacy client only. Current desktop mounts already include a native tray.
# Do not start a second watcher alongside the built-in tray.
[CmdletBinding()]
param(
    [string]$ClientPath = (Join-Path $PSScriptRoot 'brewfs-winfsp.exe'),
    [string]$Mount,
    [int]$MountPid,
    [switch]$Mock,
    [switch]$SelfTest,
    [string]$Replay
)
$ErrorActionPreference = 'Stop'
if (!$IsWindows -or [Threading.Thread]::CurrentThread.ApartmentState -ne 'STA') {
    throw 'Use pwsh.exe -STA on Windows.'
}
if ($Mount -and $MountPid) { throw 'Select one mount or PID.' }
if ($Replay -and !$SelfTest) { throw 'Replay requires -SelfTest.' }
if (!$Mock -and !$SelfTest) {
    $ClientPath = (Get-Item -LiteralPath $ClientPath).FullName
    if ([IO.Path]::GetExtension($ClientPath) -ne '.exe') { throw 'Specify the BrewFS client executable.' }
}
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[Windows.Forms.Application]::EnableVisualStyles()

$form = [Windows.Forms.Form]::new()
$form.Text = 'BrewFS  ·  文件占用'
$form.Font = [Drawing.Font]::new('Microsoft YaHei UI', 10)
$form.ClientSize = [Drawing.Size]::new(830,385)
$form.MinimumSize = [Drawing.Size]::new(640,340)
$form.StartPosition = 'CenterScreen'
$form.BackColor = [Drawing.Color]::White
$form.Icon = [Drawing.SystemIcons]::Information
$heading = [Windows.Forms.Label]::new()
$heading.SetBounds(18,15,790,34)
$heading.Font = [Drawing.Font]::new($form.Font.FontFamily,14,[Drawing.FontStyle]::Bold)
$heading.Text = '正在连接 BrewFS…'
$heading.Anchor = 'Top, Left, Right'
$list = [Windows.Forms.ListView]::new()
$list.SetBounds(18,56,794,235)
$list.Anchor = 'Top, Bottom, Left, Right'
$list.View = 'Details'
$list.FullRowSelect = $true
$list.MultiSelect = $false
$list.HideSelection = $false
foreach ($column in @(@('文件',310),@('状态',125),@('占用端',225),@('开始 / 首次冲突',126))) {
    [void]$list.Columns.Add($column[0], $column[1])
}
$note = [Windows.Forms.Label]::new()
$note.SetBounds(18,305,790,30)
$note.Anchor = 'Bottom, Left, Right'
$note.ForeColor = [Drawing.Color]::FromArgb(64,76,93)
$copy = [Windows.Forms.Button]::new()
$copy.Text = '复制路径'
$copy.SetBounds(18,338,112,34)
$copy.Anchor = 'Bottom, Left'
$copy.Add_Click({
    if ($list.SelectedItems.Count) {
        try { [Windows.Forms.Clipboard]::SetText($list.SelectedItems[0].Text) }
        catch { $note.Text = '无法访问剪贴板，请稍后重试。' }
    }
})
$folder = [Windows.Forms.Button]::new()
$folder.Text = '打开所在目录'
$folder.SetBounds(140,338,145,34)
$folder.Anchor = 'Bottom, Left'
$folder.Add_Click({
    if (!$list.SelectedItems.Count -or $Mock) { return }
    try {
        $item = $list.SelectedItems[0]
        $root = ([string]$item.Tag).TrimEnd('\') + '\'
        $path = [IO.Path]::GetFullPath($item.Text)
        if ($root -notmatch '^[A-Za-z]:\\' -or !$path.StartsWith($root,[StringComparison]::OrdinalIgnoreCase)) {
            throw 'Outside the mount'
        }
        $psi = [Diagnostics.ProcessStartInfo]::new((Join-Path $env:WINDIR 'explorer.exe'))
        $psi.UseShellExecute = $false
        $psi.ArgumentList.Add([IO.Path]::GetDirectoryName($path))
        [void][Diagnostics.Process]::Start($psi)
    } catch { $note.Text = '无法定位所在目录，请检查挂载。' }
})
$hide = [Windows.Forms.Button]::new()
$hide.Text = '收起到托盘'
$hide.SetBounds(679,338,133,34)
$hide.Anchor = 'Bottom, Right'
$hide.Add_Click({ $form.Hide() })
$form.Controls.AddRange(@($heading,$list,$note,$copy,$folder,$hide))
$form.Add_FormClosing({
    param($sender,$ev)
    if ($ev.CloseReason -eq 'UserClosing') { $ev.Cancel = $true; $sender.Hide() }
})
$menu = [Windows.Forms.ContextMenuStrip]::new()
$show = $menu.Items.Add('查看文件占用')
$mute = $menu.Items.Add('暂停通知')
$mute.CheckOnClick = $true
[void]$menu.Items.Add([Windows.Forms.ToolStripSeparator]::new())
$quit = $menu.Items.Add('退出托盘（保留挂载）')
$tray = [Windows.Forms.NotifyIcon]::new()
$tray.Icon = $form.Icon
$tray.Text = 'BrewFS'
$tray.ContextMenuStrip = $menu
function Show-BrewLocks {
    $form.Show()
    $form.WindowState = 'Normal'
    $form.Activate()
}
$show.Add_Click({ Show-BrewLocks })
$tray.Add_DoubleClick({ Show-BrewLocks })
$tray.Add_BalloonTipClicked({ Show-BrewLocks })
$quit.Add_Click({ [Windows.Forms.Application]::ExitThread() })

$script:seen = @{}
$script:events = [Collections.Generic.List[string]]::new()
$script:worker = $null
$script:nextLine = $null
$script:lastRead = [DateTime]::MinValue
$script:retryAt = [DateTime]::MinValue
$script:frame = 0

function Set-BrewUnavailable {
    $list.Items.Clear()
    $heading.Text = '连接中断，状态未知'
    $note.Text = '正在重连。请检查挂载、客户端版本和当前用户。'
    $tray.Text = 'BrewFS · 状态未知'
    $tray.Icon = [Drawing.SystemIcons]::Warning
}

function Update-BrewLocks($Snapshot) {
    if ($null -eq $Snapshot.enabled -or !$Snapshot.pid -or !$Snapshot.started_at_ms) {
        throw 'Incomplete lock status.'
    }
    $title = [string]$Snapshot.mount_point
    $prefix = if ($Mock) { '演示 · ' } else { '' }
    $active = @{}
    $alerts = @()
    $busy = 0
    $unknown = 0
    $list.BeginUpdate()
    try {
        $selected = if ($list.SelectedItems.Count) { $list.SelectedItems[0].Name } else { '' }
        $list.Items.Clear()
        foreach ($row in $Snapshot.entries) {
            $key = "$($Snapshot.pid)/$($Snapshot.started_at_ms)/$($row.ino)/$($row.event)"
            $state = $row.state
            $status = switch ($state) {
                'mine'     { '本机正在写' }
                'blocked'  { $busy++; '其他端占用' }
                'unknown'  { $unknown++; '状态未知' }
                'released' { '已释放' }
                default { throw 'Unknown lock state' }
            }
            $owner = if ($state -eq 'mine') { '当前挂载' }
                elseif ($state -eq 'released') { '—' }
                elseif ($row.owner) { [string]$row.owner }
                else { '未获取到名称' }
            $name = ([string]$row.path).Replace('/','\')
            if ($name.StartsWith('\')) { $name = $title.TrimEnd('\') + $name }
            $since = [DateTimeOffset]::FromUnixTimeMilliseconds($row.since_ms).LocalDateTime.ToString('MM-dd HH:mm:ss')
            $item = [Windows.Forms.ListViewItem]::new([string[]]@($name,$status,$owner,$since))
            $item.Name = $key
            $item.Tag = $title
            $item.ForeColor = switch ($state) {
                'blocked' { [Drawing.Color]::SaddleBrown }
                'unknown' { [Drawing.Color]::DimGray }
                'released' { [Drawing.Color]::SeaGreen }
                default { [Drawing.Color]::MidnightBlue }
            }
            [void]$list.Items.Add($item)
            if ($selected -eq $key) { $item.Selected = $true }
            if ($state -eq 'mine') { continue }
            $previous = $script:seen[$key]
            $active[$key] = $state
            $leaf = [IO.Path]::GetFileName($name)
            if (!$previous -and $state -in 'blocked','unknown') {
                $message = if ($state -eq 'blocked') { "占用端 $owner。可尝试只读打开或另存副本。" }
                    else { '发生写入冲突，当前状态未知。请保留本地副本。' }
                $alerts += ,@('文件写入受阻',"$leaf  $message",'busy')
            } elseif ($state -eq 'released' -and $previous -in 'blocked','unknown') {
                $alerts += ,@('文件占用已解除',"$leaf  请重新打开最新版本，确认后再编辑。",'free')
            } elseif (!$previous -and $state -eq 'released' -and
                ([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() - $row.since_ms) -lt 5000) {
                $alerts += ,@('刚才的写入冲突已解除',"$leaf  请核对最新版本后重试。",'recent')
            }
        }
    } finally { $list.EndUpdate() }
    $script:seen = $active
    $heading.Text = "$prefix$title   ·   $busy 个占用冲突，$unknown 个状态未知"
    $note.Text = '仅显示本机写入和本机遇到的冲突。释放后请重新打开最新版本。'
    if (!$Snapshot.enabled) {
        $heading.Text = "$prefix$title   ·   未启用跨挂载写锁"
        $note.Text = '请检查 Redis 和单写者配置。'
    } elseif ($Snapshot.partial) { $note.Text = '部分本机写锁正在更新或数量超过显示上限。' }
    $tray.Text = if ($Snapshot.enabled) { "BrewFS · $busy 个冲突 · $unknown 个未知" } else { 'BrewFS · 未启用写锁' }
    $tray.Icon = if ($busy -or $unknown) { [Drawing.SystemIcons]::Warning } else { $form.Icon }
    if ($SelfTest) { foreach ($alert in $alerts) { $script:events.Add($alert[2]) } }
    if ($alerts.Count -and !$mute.Checked -and !$SelfTest) {
        $caption = $prefix + $alerts[0][0]
        $message = $alerts[0][1]
        if ($alerts.Count -gt 1) {
            $caption = "$prefix$($alerts.Count) 个文件占用状态变化"
            $message = '点击通知查看文件列表和占用端。'
        }
        $tray.ShowBalloonTip(7000,$caption,$message,[Windows.Forms.ToolTipIcon]::Info)
    }
}

function Get-BrewMock([string]$State,[int]$Event = 1) {
    $time = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    $rows = @([pscustomobject]@{ino=6;event=0;state='mine';path='/项目/说明.md';since_ms=$time-90000})
    if ($State) {
        $rows += [pscustomobject]@{ino=8;event=$Event;state=$State;path='/项目/预算.xlsx';owner='小林 · PC-02';since_ms=$time-12000}
    }
    [pscustomobject]@{pid=99;started_at_ms=1;mount_point='Z:';enabled=$true;partial=$false;entries=$rows}
}

function Stop-BrewWatcher {
    if ($script:worker) {
        try { if (!$script:worker.HasExited) { $script:worker.Kill() } } catch [InvalidOperationException] {}
        $script:worker.Dispose()
        $script:worker = $null
    }
    $script:nextLine = $null
}

function Read-BrewSnapshot {
    if (!$script:worker) {
        if ([DateTime]::UtcNow -lt $script:retryAt) { return }
        $psi = [Diagnostics.ProcessStartInfo]::new($ClientPath)
        $psi.UseShellExecute = $false
        $psi.CreateNoWindow = $true
        $psi.RedirectStandardOutput = $true
        $psi.StandardOutputEncoding = [Text.Encoding]::UTF8
        foreach ($arg in 'locks','--watch','--json') { $psi.ArgumentList.Add($arg) }
        if ($Mount) { $psi.ArgumentList.Add('--mount'); $psi.ArgumentList.Add($Mount) }
        if ($MountPid) { $psi.ArgumentList.Add('--pid'); $psi.ArgumentList.Add([string]$MountPid) }
        $script:worker = [Diagnostics.Process]::Start($psi)
        $script:lastRead = [DateTime]::UtcNow
        $script:nextLine = $script:worker.StandardOutput.ReadLineAsync()
    }
    if ($script:nextLine.IsCompleted) {
        $line = $script:nextLine.GetAwaiter().GetResult()
        if (!$line) { throw 'Watcher exited.' }
        Update-BrewLocks ($line | ConvertFrom-Json -Depth 10)
        $script:lastRead = [DateTime]::UtcNow
        $script:nextLine = $script:worker.StandardOutput.ReadLineAsync()
    } elseif (([DateTime]::UtcNow - $script:lastRead).TotalSeconds -gt 9) {
        throw 'No recent status.'
    }
}

$timer = [Windows.Forms.Timer]::new()
$timer.Interval = if ($Mock) { 3000 } else { 400 }
$timer.Add_Tick({
    try {
        if ($Mock) {
            $script:frame++
            $phase = @('blocked','blocked','released','')[$script:frame % 4]
            Update-BrewLocks (Get-BrewMock $phase (1 + [math]::Floor($script:frame / 4)))
        } else { Read-BrewSnapshot }
    } catch {
        Set-BrewUnavailable
        Stop-BrewWatcher
        $script:retryAt = [DateTime]::UtcNow.AddSeconds(5)
    }
})
try {
    if ($SelfTest) {
        if ($Replay) {
            foreach ($line in Get-Content -LiteralPath $Replay -Encoding utf8) {
                Update-BrewLocks ($line | ConvertFrom-Json -Depth 10)
            }
        } else {
            Update-BrewLocks (Get-BrewMock 'blocked')
            if ($list.Items.Count -ne 2 -or $list.Items[1].SubItems[2].Text -ne '小林 · PC-02') { throw 'Missing owner' }
            Update-BrewLocks (Get-BrewMock 'blocked')
            Set-BrewUnavailable
            Update-BrewLocks (Get-BrewMock 'unknown')
            Update-BrewLocks (Get-BrewMock 'blocked')
            Update-BrewLocks (Get-BrewMock 'released')
            Update-BrewLocks (Get-BrewMock 'released')
        }
        if (($script:events -join ',') -ne 'busy,free') { throw "Unexpected events $script:events" }
        if (!$Replay) {
            Update-BrewLocks (Get-BrewMock 'released' 2)
            if ($script:events.Count -ne 2) { throw 'Replayed old release' }
            $short = Get-BrewMock 'released' 3
            $short.entries[1].since_ms = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
            Update-BrewLocks $short
            if (($script:events -join ',') -ne 'busy,free,recent') { throw 'Missed short conflict' }
        }
        'PASS WinForms lock rows and one conflict/release pair'
    } else {
        $tray.Visible = $true
        if ($Mock) { Update-BrewLocks (Get-BrewMock 'blocked'); Show-BrewLocks }
        $timer.Start()
        [Windows.Forms.Application]::Run()
    }
} finally {
    $timer.Stop()
    Stop-BrewWatcher
    $tray.Visible = $false
    $tray.Dispose()
    $menu.Dispose()
    $form.Dispose()
    $timer.Dispose()
}
