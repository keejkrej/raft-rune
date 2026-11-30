#Requires -Version 7.0
[CmdletBinding()]
param(
    [string] $OutputDirectory
)

$ErrorActionPreference = 'Stop'
if (-not $IsWindows) {
    throw 'Run this script on Windows with the Rust and MSVC build tools installed.'
}

$root = Split-Path -Parent $PSScriptRoot
if (-not $OutputDirectory) {
    $OutputDirectory = Join-Path $root 'target/artifacts'
}
$OutputDirectory = [System.IO.Path]::GetFullPath($OutputDirectory, (Get-Location).ProviderPath)

$executables = @{}
$previousRustflags = $env:RUSTFLAGS
$previousEncodedFlags = $env:CARGO_ENCODED_RUSTFLAGS
Push-Location -LiteralPath $root
try {
    # Link the MSVC runtime into the executables so they can run on a clean Windows seat.
    if ($previousEncodedFlags) {
        $env:CARGO_ENCODED_RUSTFLAGS = @($previousEncodedFlags, '-C', 'target-feature=+crt-static') -join [char]31
    } else {
        $env:CARGO_ENCODED_RUSTFLAGS = $null
        $env:RUSTFLAGS = "$previousRustflags -C target-feature=+crt-static".Trim()
    }
    $metadata = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) {
        throw 'Cargo could not read the workspace metadata.'
    }
    $package = $metadata.packages | Where-Object { $_.name -eq 'raft-rune' } | Select-Object -First 1
    if (-not $package) {
        throw 'Could not find the Raft package.'
    }
    cargo build --locked --release --bins --message-format=json-render-diagnostics | ForEach-Object {
        $event = $_ | ConvertFrom-Json
        if ($event.reason -eq 'compiler-artifact' -and $event.package_id -eq $package.id -and $event.executable) {
            $executables[$event.target.name] = $event.executable
        }
    }
    if ($LASTEXITCODE -ne 0) {
        throw 'The Raft release build failed.'
    }
} finally {
    $env:RUSTFLAGS = $previousRustflags
    $env:CARGO_ENCODED_RUSTFLAGS = $previousEncodedFlags
    Pop-Location
}

$files = @(
    foreach ($name in 'raft-rune', 'raft') {
        $path = $executables[$name]
        if (-not $path -or [System.IO.Path]::GetExtension($path) -ne '.exe' -or -not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "Cargo did not produce a Windows executable for $name."
        }
        $path
    }
    Join-Path $root 'README.md'
)

[void][System.IO.Directory]::CreateDirectory($OutputDirectory)
$archive = Join-Path $OutputDirectory "raft-rune-$($package.version)-windows.zip"
$temporary = Join-Path $OutputDirectory "raft-rune-$([guid]::NewGuid().ToString('N')).zip"
try {
    Compress-Archive -LiteralPath $files -DestinationPath $temporary -CompressionLevel Optimal
    [System.IO.File]::Move($temporary, $archive, $true)
} finally {
    if (Test-Path -LiteralPath $temporary -PathType Leaf) {
        Remove-Item -LiteralPath $temporary
    }
}

Write-Output $archive
