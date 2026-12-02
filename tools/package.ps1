param(
    [string] $Binary = 'target/release/pacecast.exe',
    [string] $Target = '',
    [string] $Repository = 'shkbb/PaceCast'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$resolvedBinary = (Resolve-Path -LiteralPath $Binary).Path
$destination = Join-Path $root 'dist'
$work = Join-Path $root '.scratch'
$staging = Join-Path $work ('package-' + [guid]::NewGuid().ToString('N'))
$notices = Join-Path $staging 'Third-party licenses'

if (!$Target) {
    $Target = (rustc -vV | Where-Object { $_ -match '^host: ' }) -replace '^host: ', ''
}
New-Item -ItemType Directory -Force -Path $destination, $notices | Out-Null
try {
    Push-Location -LiteralPath $root
    try {
        $metadata = cargo metadata --locked --format-version 1 --filter-platform $Target | ConvertFrom-Json
        if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
    } finally {
        Pop-Location
    }
    foreach ($package in $metadata.packages) {
        if ($package.name -eq 'pacecast') { continue }
        $crate = Split-Path -Parent $package.manifest_path
        $files = Get-ChildItem -LiteralPath $crate -File | Where-Object Name -Match '^(LICENSE|COPYING|NOTICE)'
        foreach ($file in $files) {
            $notice = Join-Path $notices ($package.name + '-' + $package.version + '-' + $file.Name)
            Copy-Item -LiteralPath $file.FullName -Destination $notice
            (Get-Item -LiteralPath $notice).LastWriteTime = Get-Date
        }
        if ($package.name -eq 'opusic-sys') {
            Copy-Item -LiteralPath (Join-Path $crate 'opus/COPYING') -Destination (Join-Path $notices 'libopus-COPYING.txt')
        }
    }
    $exe = Join-Path $destination 'PaceCast.exe'
    if (![string]::Equals($resolvedBinary, $exe, [StringComparison]::OrdinalIgnoreCase)) {
        Copy-Item -LiteralPath $resolvedBinary -Destination $exe -Force
    }
    $channel = Join-Path $staging 'update-repo.txt'
    [IO.File]::WriteAllText($channel, "$Repository`n", [Text.UTF8Encoding]::new($false))
    $archive = Join-Path $destination 'PaceCast-win-x64.zip'
    Compress-Archive -LiteralPath $exe, (Join-Path $root 'README.md'), $channel, $notices -DestinationPath $archive -Force
    Get-Item -LiteralPath $exe, $archive | Select-Object Name, Length
} finally {
    $safePath = (Resolve-Path -LiteralPath $staging).Path
    $workPath = (Resolve-Path -LiteralPath $work).Path
    if ($safePath.StartsWith($workPath + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) {
        Remove-Item -LiteralPath $safePath -Recurse -Force
    }
}
