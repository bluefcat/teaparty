param(
    [ValidateSet('Launch', 'Tray', 'Logs')]
    [string]$Mode = 'Launch',
    [ValidateRange(1, 65535)]
    [int]$Port = 8000
)

$ErrorActionPreference = 'Stop'
$logFile = Join-Path $PSScriptRoot 'data\server.log'
$serviceUrl = "http://127.0.0.1:$Port/"
$windowsPowerShell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'

function Start-Window($WindowMode, $WindowStyle) {
    $command = '-NoProfile -STA -ExecutionPolicy Bypass -File "{0}" -Mode {1} -Port {2}' -f $PSCommandPath, $WindowMode, $Port
    Start-Process -FilePath $windowsPowerShell -ArgumentList $command -WorkingDirectory $PSScriptRoot -WindowStyle $WindowStyle
}

function Show-ServerLog {
    $Host.UI.RawUI.WindowTitle = 'TEA PARTY 로그'
    Write-Host "TEA PARTY · $serviceUrl"
    Write-Host '서버는 Windows 알림 영역의 TEA PARTY 아이콘에서 종료할 수 있습니다.'
    while (-not (Test-Path -LiteralPath $logFile -PathType Leaf)) {
        Start-Sleep -Milliseconds 150
    }
    Get-Content -LiteralPath $logFile -Encoding UTF8 -Tail 100 -Wait
}

if ($Mode -eq 'Launch') {
    Start-Window 'Tray' 'Hidden'
    Show-ServerLog
    return
}
if ($Mode -eq 'Logs') {
    Show-ServerLog
    return
}

$sha = [Security.Cryptography.SHA256]::Create()
try {
    $projectHash = [BitConverter]::ToString($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($PSScriptRoot.ToUpperInvariant())))
} finally {
    $sha.Dispose()
}
$instance = "Local\TEA-PARTY-$projectHash-$Port"
$activation = [Threading.EventWaitHandle]::new($false, [Threading.EventResetMode]::AutoReset, "$instance.Open")
$mutex = [Threading.Mutex]::new($false, $instance)
try {
    $isOwner = $mutex.WaitOne(0)
} catch [Threading.AbandonedMutexException] {
    $isOwner = $true
}
if (-not $isOwner) {
    $null = $activation.Set()
    $activation.Dispose()
    $mutex.Dispose()
    return
}

$script:worker = $null
$script:readyTask = $null
$script:ready = $false
$script:openWhenReady = $true
$script:nextAction = $null
$icon = $menu = $timer = $trayImage = $null

function Write-ServerLog($Message) {
    $line = '[{0}] {1}{2}' -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $Message, [Environment]::NewLine
    $stream = [IO.FileStream]::new($logFile, [IO.FileMode]::Append, [IO.FileAccess]::Write, [IO.FileShare]::ReadWrite)
    try {
        $bytes = [Text.Encoding]::UTF8.GetBytes($line)
        $stream.Write($bytes, 0, $bytes.Length)
    } finally {
        $stream.Dispose()
    }
}

function Set-TrayState($Message, $CanOpen, $CanRestart) {
    $icon.Text = "TEA PARTY · $Message"
    $pageItem.Enabled = $CanOpen
    $restartItem.Enabled = $CanRestart
}

function Open-ServicePage {
    if ($script:ready) {
        try {
            Start-Process $serviceUrl
        } catch {
            Write-ServerLog "브라우저를 열 수 없습니다. $_"
        }
    } elseif ($script:worker -and -not $script:nextAction) {
        $script:openWhenReady = $true
    }
}

function Start-Server {
    $script:nextAction = $null
    $script:ready = $false
    Set-TrayState '서버 시작 중' $false $false
    try {
        Write-ServerLog '서버를 시작합니다.'
        $start = [Diagnostics.ProcessStartInfo]::new()
        $start.FileName = Join-Path $PSScriptRoot 'target\release\teaparty.exe'
        $start.Arguments = '--tray --port {0} --log "{1}"' -f $Port, $logFile
        $start.WorkingDirectory = $PSScriptRoot
        $start.UseShellExecute = $false
        $start.CreateNoWindow = $true
        $start.RedirectStandardInput = $true
        $start.RedirectStandardOutput = $true
        $script:worker = [Diagnostics.Process]::Start($start)
        $script:readyTask = $script:worker.StandardOutput.ReadLineAsync()
    } catch {
        Write-ServerLog "서버를 시작할 수 없습니다. $_"
        Set-TrayState '서버 중지됨' $false $true
    }
}

function Stop-Server($Action) {
    if ($script:nextAction) { return }
    $script:nextAction = $Action
    $script:ready = $false
    $script:openWhenReady = $false
    $state = if ($Action -eq 'restart') { '서버 다시 시작 중' } else { '서버 종료 중' }
    Set-TrayState $state $false $false
    $exitItem.Enabled = $false
    if ($script:worker -and -not $script:worker.HasExited) {
        $script:worker.StandardInput.Close()
    } elseif (-not $script:worker) {
        if ($Action -eq 'restart') {
            $exitItem.Enabled = $true
            Start-Server
        } else {
            [Windows.Forms.Application]::ExitThread()
        }
    }
}

function Update-Tray {
    if ($script:worker -and $script:worker.HasExited) {
        Write-ServerLog "서버 종료 (코드 $($script:worker.ExitCode))"
        $script:worker.Dispose()
        $script:worker = $null
        $script:readyTask = $null
        $script:ready = $false
        if ($script:nextAction -eq 'exit') {
            [Windows.Forms.Application]::ExitThread()
            return
        }
        $exitItem.Enabled = $true
        if ($script:nextAction -eq 'restart') {
            Start-Server
        } else {
            Set-TrayState '서버 중지됨' $false $true
        }
    }
    if ($script:readyTask -and $script:readyTask.IsCompleted) {
        $url = $script:readyTask.GetAwaiter().GetResult()
        $script:readyTask = $null
        if ($url -eq $serviceUrl -and -not $script:nextAction) {
            $script:ready = $true
            Set-TrayState '서버 실행 중' $true $true
            if ($script:openWhenReady) {
                $script:openWhenReady = $false
                Open-ServicePage
            }
        }
    }
    if ($activation.WaitOne(0)) { Open-ServicePage }
}

try {
    [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($logFile)) | Out-Null
    Add-Type -AssemblyName System.Windows.Forms, System.Drawing
    [Windows.Forms.Application]::EnableVisualStyles()
    $menu = [Windows.Forms.ContextMenuStrip]::new()
    $pageItem = $menu.Items.Add('메인 페이지 열기')
    $logItem = $menu.Items.Add('로그 창 열기')
    $null = $menu.Items.Add([Windows.Forms.ToolStripSeparator]::new())
    $restartItem = $menu.Items.Add('서버 다시 시작')
    $exitItem = $menu.Items.Add('서버 종료')
    $pageItem.add_Click({ Open-ServicePage })
    $logItem.add_Click({ Start-Window 'Logs' 'Normal' })
    $restartItem.add_Click({ Stop-Server 'restart' })
    $exitItem.add_Click({ Stop-Server 'exit' })

    $trayImage = [Drawing.Icon]::new((Join-Path $PSScriptRoot 'teaparty.ico'))
    $icon = [Windows.Forms.NotifyIcon]::new()
    $icon.Icon = $trayImage
    $icon.ContextMenuStrip = $menu
    $icon.add_MouseClick({
        param($sender, $eventArgs)
        if ($eventArgs.Button -eq [Windows.Forms.MouseButtons]::Left) { Open-ServicePage }
    })
    Start-Server
    $icon.Visible = $true
    $timer = [Windows.Forms.Timer]::new()
    $timer.Interval = 150
    $timer.add_Tick({ Update-Tray })
    $timer.Start()
    [Windows.Forms.Application]::Run()
} catch {
    Write-ServerLog "알림 영역을 실행할 수 없습니다. $_"
    exit 1
} finally {
    if ($timer) { $timer.Dispose() }
    if ($icon) { $icon.Visible = $false; $icon.Dispose() }
    if ($menu) { $menu.Dispose() }
    if ($trayImage) { $trayImage.Dispose() }
    if ($script:worker) {
        $script:worker.StandardInput.Close()
        $script:worker.WaitForExit()
        $script:worker.Dispose()
    }
    $mutex.ReleaseMutex()
    $mutex.Dispose()
    $activation.Dispose()
}
