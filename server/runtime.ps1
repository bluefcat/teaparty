$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$runtime = Join-Path $root '.runtime\onnx-1.22.0'
$null = [IO.Directory]::CreateDirectory($runtime)
$mutexName = 'Local\TEAPARTY-ONNX-' + ([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($runtime))).Replace('\','').Replace('/','')
$mutex = [Threading.Mutex]::new($false, $mutexName)
try { $null = $mutex.WaitOne() } catch [Threading.AbandonedMutexException] {}
function Install-Dlls($url, $pattern, $digest) {
    $archive = [IO.Path]::GetTempFileName()
    try {
        & curl.exe --fail --silent --show-error --location --retry 2 --output $archive $url
        if ($LASTEXITCODE) { throw "Download failed: $url" }
        if ($digest -and (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $digest) { throw 'Package digest mismatch.' }
        $zip = [IO.Compression.ZipFile]::OpenRead($archive)
        try {
            $entries = @($zip.Entries | Where-Object { $_.FullName -match $pattern })
            if (!$entries.Count) { throw 'Package contains no native libraries.' }
            foreach ($entry in $entries) {
                $dest = Join-Path $runtime $entry.Name
                $temp = "$dest.partial"
                [IO.Compression.ZipFileExtensions]::ExtractToFile($entry,$temp,$true)
                Move-Item -LiteralPath $temp -Destination $dest -Force
            }
        } finally { $zip.Dispose() }
    } finally { Remove-Item -LiteralPath $archive -ErrorAction SilentlyContinue }
}
function Install-Nvidia($package, $version, $requiredDll) {
    if ((Test-Path -LiteralPath (Join-Path $runtime $requiredDll)) -or (Get-Command $requiredDll -ErrorAction SilentlyContinue)) { return }
    $metadata = Invoke-RestMethod "https://pypi.org/pypi/$package/$version/json"
    $archive = $metadata.urls | Where-Object { $_.filename -like '*win_amd64.whl' } | Select-Object -First 1
    if (!$archive) { throw "Windows DLLs missing for $package" }
    Install-Dlls $archive.url '(?i)/[^/]+\.dll$' $archive.digests.sha256
}
try {
    if ((Test-Path -LiteralPath (Join-Path $runtime 'ready')) -and (Test-Path -LiteralPath (Join-Path $runtime 'onnxruntime.dll'))) { return }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $gpu = $null -ne (Get-Command nvidia-smi.exe -ErrorAction SilentlyContinue)
    if ($gpu) {
        try {
            Install-Nvidia 'nvidia-cuda-runtime-cu12' '12.8.90' 'cudart64_12.dll'
            Install-Nvidia 'nvidia-cublas-cu12' '12.8.4.1' 'cublas64_12.dll'
            Install-Nvidia 'nvidia-cufft-cu12' '11.3.3.83' 'cufft64_11.dll'
            Install-Nvidia 'nvidia-curand-cu12' '10.3.9.90' 'curand64_10.dll'
            Install-Nvidia 'nvidia-nvjitlink-cu12' '12.8.93' 'nvJitLink_120_0.dll'
            Install-Nvidia 'nvidia-cudnn-cu12' '9.8.0.87' 'cudnn64_9.dll'
        } catch { Write-Warning "CUDA setup: $_"; $gpu = $false }
    }
    $package = if ($gpu) { 'microsoft.ml.onnxruntime.gpu.windows' } else { 'microsoft.ml.onnxruntime' }
    Install-Dlls "https://api.nuget.org/v3-flatcontainer/$package/1.22.0/$package.1.22.0.nupkg" '(?i)^runtimes/win-x64/native/[^/]+\.dll$' ''
    [IO.File]::WriteAllText((Join-Path $runtime 'ready'),$package)
} finally { $mutex.ReleaseMutex(); $mutex.Dispose() }
