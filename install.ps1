param(
  [string]$Version = $env:VITNA_LOCAL_VERSION,
  [string]$InstallDir = $(if ($env:VITNA_LOCAL_DIR) { $env:VITNA_LOCAL_DIR } else { Join-Path $env:LOCALAPPDATA "vitna-local\bin" }),
  [string]$Repo = $(if ($env:VITNA_LOCAL_REPO) { $env:VITNA_LOCAL_REPO } else { "convexityos/vitna-local" }),
  [switch]$AddToPath
)

$ErrorActionPreference = "Stop"

# Installs a prebuilt, SHA-256 verified vitna-local.exe binary on Windows x86_64.
# Zero telemetry. Source: https://github.com/convexityos/vitna-local

$arch = $env:PROCESSOR_ARCHITECTURE
if ($arch -ne "AMD64") {
  throw "Unsupported Windows architecture: $arch (prebuilt binary targets x86_64-pc-windows-msvc; build from source with cargo build --release)."
}

$target = "x86_64-pc-windows-msvc"
$archive = "vitna-local-$target.zip"
if ($Version) {
  $baseUrl = "https://github.com/$Repo/releases/download/$Version"
  $label = $Version
} else {
  $baseUrl = "https://github.com/$Repo/releases/latest/download"
  $label = "latest"
}

$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("vitna-local-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null

try {
  $archivePath = Join-Path $tmpDir $archive
  $sumsPath = Join-Path $tmpDir "SHA256SUMS.txt"

  Write-Host "Downloading $archive ($label) from $Repo..."
  Invoke-WebRequest -Uri "$baseUrl/$archive" -OutFile $archivePath -UseBasicParsing
  Invoke-WebRequest -Uri "$baseUrl/SHA256SUMS.txt" -OutFile $sumsPath -UseBasicParsing

  $sumLine = Get-Content $sumsPath | Where-Object { $_ -match ("  " + [Regex]::Escape($archive) + "$") } | Select-Object -First 1
  if (-not $sumLine) {
    throw "Checksum entry for $archive not found in SHA256SUMS.txt"
  }
  $expected = ($sumLine -split "\s+")[0].ToLowerInvariant()
  $actual = (Get-FileHash -Path $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
  if ($actual -ne $expected) {
    throw "SHA-256 mismatch for ${archive}: expected $expected, got $actual"
  }

  $extractDir = Join-Path $tmpDir "extract"
  Expand-Archive -Path $archivePath -DestinationPath $extractDir -Force

  New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
  $dest = Join-Path $InstallDir "vitna-local.exe"
  Copy-Item -Path (Join-Path $extractDir "vitna-local.exe") -Destination $dest -Force

  if ($AddToPath) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $parts = @($userPath -split ";" | Where-Object { $_ })
    if ($parts -notcontains $InstallDir) {
      $newPath = if ($userPath) { "$userPath;$InstallDir" } else { $InstallDir }
      [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
      Write-Host "Added $InstallDir to user PATH (open a new shell to pick it up)."
    }
  }

  $ver = & $dest --version
  Write-Host "Installed $ver to $dest"
  Write-Host "Next steps:"
  Write-Host "  $dest bench --pages 100 --concurrency 8"
  Write-Host "  $dest init --dry-run"
  Write-Host "  $dest serve"
} finally {
  Remove-Item -Path $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
