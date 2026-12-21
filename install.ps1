# Install script for omni (Windows x86_64).
#
# Usage:
#   irm https://raw.githubusercontent.com/WarrDoge/omni/main/install.ps1 | iex

param(
    [string]$Version = $env:OMNI_VERSION,
    [string]$InstallDir = $(if ($env:OMNI_INSTALL_DIR) { $env:OMNI_INSTALL_DIR } else { Join-Path $HOME ".local\bin" })
)

$ErrorActionPreference = "Stop"
$Repo = "WarrDoge/omni"
$Target = "x86_64-pc-windows-msvc"

if ([Environment]::Is64BitOperatingSystem -eq $false) {
    throw "Unsupported architecture: only 64-bit Windows ($Target) is supported."
}

if ([string]::IsNullOrWhiteSpace($Version)) {
    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ "User-Agent" = "omni-install" }
    $Tag = $release.tag_name
} elseif ($Version.StartsWith("v")) {
    $Tag = $Version
} else {
    $Tag = "v$Version"
}

$Asset = "omni-$Tag-$Target.zip"
$BaseUrl = "https://github.com/$Repo/releases/download/$Tag"
$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("omni-install-" + [System.Guid]::NewGuid().ToString("N"))

New-Item -ItemType Directory -Force -Path $TempDir | Out-Null

try {
    $ArchivePath = Join-Path $TempDir $Asset
    $ChecksumPath = Join-Path $TempDir "$Asset.sha256"

    Write-Host "omni-install: downloading $Asset ($Tag)..."
    Invoke-WebRequest -Uri "$BaseUrl/$Asset" -OutFile $ArchivePath -UseBasicParsing
    Invoke-WebRequest -Uri "$BaseUrl/$Asset.sha256" -OutFile $ChecksumPath -UseBasicParsing

    $Expected = ((Get-Content $ChecksumPath -Raw).Trim() -split '\s+')[0].ToLowerInvariant()
    $Actual = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($Expected -ne $Actual) {
        throw "SHA-256 mismatch (expected $Expected, got $Actual)"
    }

    Expand-Archive -Path $ArchivePath -DestinationPath $TempDir -Force
    $ExtractedBin = Join-Path $TempDir "omni-$Tag-$Target\omni.exe"
    if (-not (Test-Path $ExtractedBin)) {
        throw "Archive did not contain expected binary: $ExtractedBin"
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $Dest = Join-Path $InstallDir "omni.exe"
    Move-Item -Path $ExtractedBin -Destination $Dest -Force

    $InstalledVer = & $Dest --version
    Write-Host "omni-install: installed $InstalledVer to $Dest"

    if ($env:OMNI_NO_MODIFY_PATH -ne "1") {
        $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
        $Entries = @()
        if ($UserPath) { $Entries = $UserPath -split ";" }
        if ($Entries -notcontains $InstallDir) {
            $NewPath = if ($UserPath) { "$InstallDir;$UserPath" } else { $InstallDir }
            [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
            Write-Host "omni-install: added $InstallDir to user PATH (restart your terminal to use omni)"
        }
    }
}
finally {
    Remove-Item -Recurse -Force $TempDir -ErrorAction SilentlyContinue
}
