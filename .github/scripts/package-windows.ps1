$ErrorActionPreference = 'Stop'
$root = (Get-Item -LiteralPath $PSScriptRoot).Parent.Parent.FullName
$dist = Join-Path $root 'target/dist'
$null = [IO.Directory]::CreateDirectory($dist)
$destination = Join-Path $dist 'TEA-PARTY-windows-x64.zip'
$temporary = Join-Path $dist ([IO.Path]::GetRandomFileName())

# Runtime downloads and the user's library belong to the installation, never the release.
$files = @(
    'teaparty.bat'
    'teaparty_tray.ps1'
    'teaparty.ico'
    'target/release/teaparty.exe'
    'server/runtime.ps1'
    'checkpoints/PLACE_CHECKPOINT_HERE.txt'
    'LICENSE'
    'image_library/inference/THIRD_PARTY_LICENSES.txt'
    'server/vendor/threatexchange/LICENSE'
    'README.md'
)

Add-Type -AssemblyName System.IO.Compression.FileSystem
try {
    $zip = [IO.Compression.ZipFile]::Open($temporary, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($name in $files) {
            $source = Join-Path $root $name
            $entry = $zip.CreateEntry($name, [IO.Compression.CompressionLevel]::Optimal)
            $entry.LastWriteTime = [DateTimeOffset]::new(2000, 1, 1, 0, 0, 0, [TimeSpan]::Zero)
            $inputFile = [IO.File]::OpenRead($source)
            try {
                $outputStream = $entry.Open()
                try { $inputFile.CopyTo($outputStream) } finally { $outputStream.Dispose() }
            } finally { $inputFile.Dispose() }
        }
    } finally {
        $zip.Dispose()
    }
    Move-Item -LiteralPath $temporary -Destination $destination -Force
    Write-Host "Packaged $destination"
} finally {
    if (Test-Path -LiteralPath $temporary) { Remove-Item -LiteralPath $temporary }
}
