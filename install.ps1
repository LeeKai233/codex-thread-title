[CmdletBinding()]
param(
    [string]$Version = $(if ($env:CODEX_THREAD_TITLE_VERSION) { $env:CODEX_THREAD_TITLE_VERSION } else { $null }),
    [string]$Repository = $(if ($env:CODEX_THREAD_TITLE_REPOSITORY) { $env:CODEX_THREAD_TITLE_REPOSITORY } else { 'LeeKai233/codex-thread-title' }),
    [string]$InstallDirectory = $(if ($env:CODEX_THREAD_TITLE_INSTALL_DIR) { $env:CODEX_THREAD_TITLE_INSTALL_DIR } else { Join-Path $HOME '.local\bin' })
)

$ErrorActionPreference = 'Stop'
if (-not $Version) { $Version = 'latest' }
$target = 'x86_64-pc-windows-msvc'
$asset = "codex-thread-title-$target.exe"
if ($Version -eq 'latest') {
    $base = "https://github.com/$Repository/releases/latest/download"
} else {
    $base = "https://github.com/$Repository/releases/download/v$Version"
}

$temp = Join-Path ([System.IO.Path]::GetTempPath()) ("codex-thread-title-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $temp | Out-Null
try {
    $binary = Join-Path $temp $asset
    $checksum = Join-Path $temp "$asset.sha256"
    Invoke-WebRequest -Uri "$base/$asset" -OutFile $binary
    Invoke-WebRequest -Uri "$base/$asset.sha256" -OutFile $checksum
    $expected = (Get-Content $checksum -Raw).Trim().Split()[0].ToLowerInvariant()
    $actual = (Get-FileHash $binary -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($expected -ne $actual) { throw 'codex-thread-title: SHA256 verification failed' }
    New-Item -ItemType Directory -Force -Path $InstallDirectory | Out-Null
    Copy-Item $binary (Join-Path $InstallDirectory 'codex-thread-title.exe') -Force
    & (Join-Path $InstallDirectory 'codex-thread-title.exe') scheduler --restart | Out-Null
    & (Join-Path $InstallDirectory 'codex-thread-title.exe') config ensure-title | Out-Null
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $pathEntries = @($userPath -split ';' | Where-Object { $_ })
    if ($pathEntries -notcontains $InstallDirectory) {
        [Environment]::SetEnvironmentVariable('Path', (($pathEntries + $InstallDirectory) -join ';'), 'User')
        $env:Path = "$InstallDirectory;$env:Path"
        Write-Host "Added $InstallDirectory to the user PATH (new shells will inherit it)."
    }
    Write-Host "Installed codex-thread-title.exe to $InstallDirectory"
} finally {
    Remove-Item $temp -Recurse -Force -ErrorAction SilentlyContinue
}
