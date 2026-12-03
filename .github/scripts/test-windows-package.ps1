$ErrorActionPreference = 'Stop'
$root = (Get-Item -LiteralPath $PSScriptRoot).Parent.Parent.FullName
$zip = Join-Path $root 'target/dist/TEA-PARTY-windows-x64.zip'
$tempRoot = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$scratch = Join-Path $tempRoot ('teaparty-package-' + [Guid]::NewGuid().ToString('N'))
$install = Join-Path $scratch 'TEA PARTY'
$null = [IO.Directory]::CreateDirectory($scratch)
$server = $null

try {
    Expand-Archive -LiteralPath $zip -DestinationPath $install
    foreach ($name in 'teaparty.bat', 'teaparty_tray.ps1', 'teaparty.ico', 'server/runtime.ps1', 'checkpoints/PLACE_CHECKPOINT_HERE.txt') {
        if (!(Test-Path -LiteralPath (Join-Path $install $name) -PathType Leaf)) { throw "Missing from package: $name" }
    }
    if (Test-Path -LiteralPath (Join-Path $install 'data')) { throw 'Package contains local application data.' }
    if (Get-ChildItem -LiteralPath $install -Recurse -File -Filter '*.ckpt') { throw 'Package contains model weights.' }

    $start = [Diagnostics.ProcessStartInfo]::new()
    $start.FileName = Join-Path $install 'target/release/teaparty.exe'
    $start.Arguments = '--tray --port 0'
    # Start outside the installation to exercise discovery of packaged resources.
    $start.WorkingDirectory = $scratch
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardInput = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.EnvironmentVariables.Remove('TEAPARTY_ROOT')
    $start.EnvironmentVariables.Remove('OPENAI_API_KEY')
    $server = [Diagnostics.Process]::Start($start)
    $stderr = $server.StandardError.ReadToEndAsync()
    $ready = $server.StandardOutput.ReadLineAsync()
    if (!$ready.Wait(30000)) { throw 'Packaged server did not report readiness.' }
    $url = $ready.GetAwaiter().GetResult()
    if ($url -notmatch '^http://127\.0\.0\.1:[0-9]+/$') {
        if ($server.HasExited) { throw "Packaged server exited: $($stderr.GetAwaiter().GetResult())" }
        throw 'Packaged server returned an invalid readiness URL.'
    }
    $page = (Invoke-WebRequest -UseBasicParsing -Uri $url -TimeoutSec 15).Content
    $token = [regex]::Match($page, 'name="mori-token" content="([^"]+)"').Groups[1].Value
    if (!$token) { throw 'Packaged page is missing its API token.' }
    $state = Invoke-RestMethod -Uri ($url + 'api/state') -Headers @{'X-MORI-Token' = $token} -TimeoutSec 15
    if ($state.total -ne 0 -or !(Test-Path -LiteralPath (Join-Path $install 'data/library.sqlite3'))) {
        throw 'Packaged server did not initialize its own empty library.'
    }
    $server.StandardInput.Close()
    if (!$server.WaitForExit(15000)) { throw 'Packaged server did not shut down.' }
    if ($server.ExitCode -ne 0) { throw $stderr.GetAwaiter().GetResult() }
    Write-Host 'Verified packaged server startup, browser API and graceful shutdown.'
} finally {
    if ($null -ne $server) {
        if (!$server.HasExited) { $server.Kill(); $server.WaitForExit() }
        $server.Dispose()
    }
    $resolved = (Resolve-Path -LiteralPath $scratch).Path
    if ($resolved -ne $scratch -or [IO.Path]::GetDirectoryName($resolved) -ne $tempRoot.TrimEnd('\','/')) {
        throw "Unexpected temporary directory: $resolved"
    }
    Remove-Item -LiteralPath $resolved -Recurse -Force
}
