$ErrorActionPreference = "Stop"

$Repo = "tamler/phontrol"
$InstallDir = if ($env:PHONTROL_INSTALL_DIR) { $env:PHONTROL_INSTALL_DIR } else { Join-Path $HOME ".phontrol\bin" }

if ($env:PHONTROL_VERSION) {
    $Tag = $env:PHONTROL_VERSION
} else {
    $Release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ "User-Agent" = "phontrol-installer" }
    $Tag = $Release.tag_name
}

if (-not $Tag) {
    throw "Could not resolve latest phontrol release tag."
}

$Archive = "phontrol-windows-x86_64.zip"
$BaseUrl = "https://github.com/$Repo/releases/download/$Tag"
$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("phontrol-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
    $ArchivePath = Join-Path $TmpDir $Archive
    $ShaPath = Join-Path $TmpDir "$Archive.sha256"
    Write-Host "Downloading phontrol $Tag ($Archive)..."
    Invoke-WebRequest -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath -UseBasicParsing
    Invoke-WebRequest -Uri "$BaseUrl/$Archive.sha256" -OutFile $ShaPath -UseBasicParsing

    $Expected = ((Get-Content $ShaPath -Raw).Trim() -split '\s+')[0].ToLower()
    $Actual = (Get-FileHash -Algorithm SHA256 $ArchivePath).Hash.ToLower()
    if ($Expected -ne $Actual) {
        throw "SHA-256 mismatch for $Archive (expected $Expected, got $Actual)"
    }

    Expand-Archive -Path $ArchivePath -DestinationPath $TmpDir -Force
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $TargetExe = Join-Path $InstallDir "phontrol.exe"
    Copy-Item -Path (Join-Path $TmpDir "phontrol.exe") -Destination $TargetExe -Force

    & $TargetExe --version
    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($UserPath -notlike "*$InstallDir*") {
        Write-Host ""
        Write-Host "Add phontrol to your PATH:"
        Write-Host "  `$env:Path += `";$InstallDir`""
        Write-Host "  [Environment]::SetEnvironmentVariable('Path', `$env:Path, 'User')"
    }
    Write-Host "Installed phontrol $Tag to $TargetExe"
} finally {
    Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
}
