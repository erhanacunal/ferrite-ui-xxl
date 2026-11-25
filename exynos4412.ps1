#Requires -Version 5.1
<#
.SYNOPSIS
    Build the ferrite firmware for the Exynos 4412 tablet and optionally send
    it to the board's uart_boot.

.DESCRIPTION
    Compiles bsp/exynos4412 from its own directory (its .cargo/config.toml
    selects the custom target armv7a-ferrite-eabihf.json, with build-std),
    with the app given by -App (a package directory; build.rs compiles it and
    lib/ into the image), then converts the ELF to the raw image uart_boot
    loads (rust-objcopy).

    Upload (the HAL's tools, vendor/exynos_4412_rs/tools), run from RAM:
      uart - uartboot.py over the console UART (115200, ~11 KB/s), with
             --reset (a running application is restarted first) and the
             board's output printed for -Seconds
      http - httpboot.py over WiFi (uart_boot's POST /boot)
    The firmware restarts the board 15 s after the app ends, so uart_boot
    boots the saved application again. -Save keeps this image instead.

.PARAMETER Action
    'build' (default), 'uart' or 'http'.

.PARAMETER App
    Package directory of the app (default: examples\hello).

.PARAMETER Libs
    Directories with the <id>.frx of libraries the app requires.

.PARAMETER Mhz
    CPU clock the firmware sets before running (200..1400; default: U-Boot's 1000).

.PARAMETER Prof
    Build with the VM's opcode profile (cycles per opcode, printed after the run).

.PARAMETER Port
    Serial port for 'uart' (e.g. COM8). Default: $env:EXYNOS_PORT.

.PARAMETER BoardHost
    Board address for 'http'. Default: $env:EXYNOS_HOST.

.PARAMETER Wait
    Seconds to wait for uart_boot instead of restarting the application.

.PARAMETER Seconds
    'uart': how long to print the board's output (default 40).

.EXAMPLE
    .\exynos4412.ps1 uart -Port COM8
    .\exynos4412.ps1 uart -Port COM8 -App examples\shapes -Libs examples\geo
    .\exynos4412.ps1 http -BoardHost 192.168.88.120 -Wait 30
#>
param(
    [ValidateSet('build', 'uart', 'http')]
    [string] $Action = 'build',
    [string] $App = 'examples\hello',
    [string[]] $Libs = @(),
    [int] $Mhz = 0,
    [switch] $Prof,
    [string] $Port = $env:EXYNOS_PORT,
    [string] $BoardHost = $env:EXYNOS_HOST,
    [int] $Wait = 0,
    [int] $Seconds = 40,
    [switch] $Save
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Root   = $PSScriptRoot
$BspDir = Join-Path $Root 'bsp\exynos4412'
$Out    = Join-Path $BspDir 'target\armv7a-ferrite-eabihf\release'
$Elf    = Join-Path $Out 'ferrite'
$Bin    = Join-Path $Out 'ferrite.bin'
$Tools  = Join-Path $Root 'vendor\exynos_4412_rs\tools'

if (-not (Test-Path (Join-Path $Root 'vendor\exynos_4412_rs\exynos_4412_rs\Cargo.toml'))) {
    Write-Error "HAL submodule missing. Run: git submodule update --init vendor/exynos_4412_rs"
}
if (-not (Get-Command rust-objcopy -ErrorAction SilentlyContinue)) {
    Write-Error "rust-objcopy not found. Run: cargo install cargo-binutils; rustup component add llvm-tools"
}
if ($Action -eq 'uart' -and -not $Port) {
    Write-Error "'uart' needs -Port COMx (or `$env:EXYNOS_PORT)."
}

Write-Host "[build] app: $App" -ForegroundColor Cyan
$env:FERRITE_APP = (Resolve-Path (Join-Path $Root $App)).Path
$env:FERRITE_LIBS = ($Libs | ForEach-Object { (Resolve-Path (Join-Path $Root $_)).Path }) -join ';'
if ($Mhz -gt 0) { $env:FERRITE_MHZ = "$Mhz" } else { Remove-Item Env:FERRITE_MHZ -ErrorAction SilentlyContinue }
$Features = if ($Prof) { @('--features', 'prof') } else { @() }
Push-Location $BspDir
try {
    cargo build --release @Features
    if ($LASTEXITCODE -ne 0) { Write-Error "Build failed." }
}
finally {
    Pop-Location
    Remove-Item Env:FERRITE_APP, Env:FERRITE_LIBS, Env:FERRITE_MHZ -ErrorAction SilentlyContinue
}
rust-objcopy -O binary $Elf $Bin
if ($LASTEXITCODE -ne 0) { Write-Error "objcopy failed." }

# The version, yyyy.mm.dd.n (src/version.rs): the n-th image of the day
# that differs from the one before, written over the marker's spaces.
# version.txt keeps "<yyyy.mm.dd> <n> <SHA-256 of the image without it>".
$VersionFile = Join-Path $BspDir 'version.txt'
$Marker = 'FERRITE-VERSION:'
$Bytes = [IO.File]::ReadAllBytes($Bin)
# (Latin-1: a character a byte, at the same index)
$At = [Text.Encoding]::GetEncoding(28591).GetString($Bytes).IndexOf($Marker, [StringComparison]::Ordinal)
if ($At -lt 0) { Write-Error "No version marker in $Bin." }
$At += $Marker.Length
$Hash = (Get-FileHash -Algorithm SHA256 $Bin).Hash
$Today = Get-Date -Format 'yyyy.MM.dd'
$Day, $Count, $Last = if (Test-Path $VersionFile) { [IO.File]::ReadAllText($VersionFile).Trim() -split ' ' } else { '', '0', '' }
if ($Last -ne $Hash) {
    $Count = if ($Day -eq $Today) { [int]$Count + 1 } else { 1 }
    $Day = $Today
    [IO.File]::WriteAllText($VersionFile, "$Day $Count $Hash")
}
$Version = "$Day.$Count"
$Text = [Text.Encoding]::ASCII.GetBytes($Version.PadRight(24))
[Array]::Copy($Text, 0, $Bytes, $At, 24)
[IO.File]::WriteAllBytes($Bin, $Bytes)
Write-Host "  $Bin ($($Bytes.Length) bytes), version $Version" -ForegroundColor Green
if ($Action -eq 'build') { return }

if ($Action -eq 'uart') {
    $ToolArgs = @((Join-Path $Tools 'uartboot.py'), '--port', $Port)
    if ($Wait -gt 0) { $ToolArgs += @('--wait', $Wait) } else { $ToolArgs += '--reset' }
    $ToolArgs += '--monitor'
}
else {
    $ToolArgs = @((Join-Path $Tools 'httpboot.py'))
    if ($BoardHost) { $ToolArgs += @('--host', $BoardHost) }
    if ($Wait -gt 0) { $ToolArgs += @('--wait', $Wait) }
}
if ($Save) { $ToolArgs += '--save' }
$ToolArgs += $Bin

Write-Host "[$Action] $(Split-Path -Leaf $ToolArgs[0])" -ForegroundColor Cyan
if ($Action -eq 'uart') {
    # --monitor prints until interrupted: stop it after -Seconds
    $p = Start-Process python -ArgumentList $ToolArgs -NoNewWindow -PassThru
    if (-not $p.WaitForExit($Seconds * 1000)) { Stop-Process -Id $p.Id }
}
else {
    & python @ToolArgs
    if ($LASTEXITCODE -ne 0) { Write-Error "Upload failed." }
}
