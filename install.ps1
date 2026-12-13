# X-Code installer for Windows: downloads `x-code.exe` and `xc.exe` from GitHub Releases.
#
#   irm https://raw.githubusercontent.com/buitrongtrinh/X-Code/main/install.ps1 | iex
#
# Environment variables:
#   XC_VERSION      release tag to install, e.g. v0.1.1 (default: latest)
#   XC_INSTALL_DIR  install directory (default: %LOCALAPPDATA%\x-code\bin)
#   XC_BASE_URL     override the download base URL (mirrors, testing)

$ErrorActionPreference = 'Stop'

$Repo = 'buitrongtrinh/X-Code'
$Version = if ($env:XC_VERSION) { $env:XC_VERSION } else { 'latest' }
$InstallDir = if ($env:XC_INSTALL_DIR) { $env:XC_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'x-code\bin' }

$Arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
if ($Arch -ne [System.Runtime.InteropServices.Architecture]::X64) {
    throw "x-code-install: unsupported Windows architecture: $Arch (only x86_64 is currently published)"
}

$Target = 'x86_64-pc-windows-msvc'
$Asset = "x-code-$Target.zip"
if ($env:XC_BASE_URL) {
    $Base = $env:XC_BASE_URL.TrimEnd('/')
} elseif ($Version -eq 'latest') {
    $Base = "https://github.com/$Repo/releases/latest/download"
} else {
    $Base = "https://github.com/$Repo/releases/download/$Version"
}

$Tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("x-code-install-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $Tmp | Out-Null

try {
    $ZipPath = Join-Path $Tmp $Asset
    $ShaPath = Join-Path $Tmp "$Asset.sha256"

    Write-Host "x-code-install: downloading $Asset ($Version)"
    Invoke-WebRequest -Uri "$Base/$Asset" -OutFile $ZipPath
    Invoke-WebRequest -Uri "$Base/$Asset.sha256" -OutFile $ShaPath

    $Expected = ((Get-Content -Path $ShaPath -Raw).Trim() -split '\s+')[0].ToLowerInvariant()
    $Actual = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($Expected -ne $Actual) {
        throw "x-code-install: checksum mismatch for $Asset"
    }

    Expand-Archive -Path $ZipPath -DestinationPath $Tmp -Force
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

    foreach ($Bin in @('x-code.exe', 'xc.exe')) {
        $Src = Join-Path $Tmp "x-code-$Target\$Bin"
        $Dst = Join-Path $InstallDir $Bin
        Copy-Item -Path $Src -Destination $Dst -Force
    }

    $VerOut = & (Join-Path $InstallDir 'x-code.exe') --version
    Write-Host "x-code-install: installed $VerOut to $InstallDir"

    $PathParts = ($env:PATH -split ';') | ForEach-Object { $_.TrimEnd('\') }
    if ($PathParts -notcontains $InstallDir.TrimEnd('\')) {
        Write-Host "x-code-install: note: $InstallDir is not on your PATH; add it with:"
        Write-Host "  [Environment]::SetEnvironmentVariable('Path', `$env:Path + ';$InstallDir', 'User')"
    }
} finally {
    Remove-Item -Path $Tmp -Recurse -Force -ErrorAction SilentlyContinue
}
