#requires -Version 7.2
<#
.SYNOPSIS
Render and validate the 54 Studio screenshots for this checkout (Windows x64).
.DESCRIPTION
Run from PowerShell with Rust, Cargo and a working wgpu adapter:
    pwsh -File .\scripts\verify-studio.ps1
    pwsh -File .\scripts\verify-studio.ps1 -OutputDirectory C:\Temp\studio-review

Uses synthetic library entries and an isolated profile. It does not launch the
daemon, change desktop settings or capture your screen. Each run gets a fresh
output directory. By default it is under target\studio-qa. Six views are rendered
at 960x640, 1180x740 and 2560x1440 logical pixels, each at 100%, 125% and 150%.
The test checks layout geometry. This script also decodes the PNGs, checks
physical pixel sizes and rejects blank output. Review the images visually for
text alignment, clock placement, time order (06:00, 18:00) and truncation.
Four desktop overlay examples are checked separately from the 54 Studio frames.
#>
[CmdletBinding()]
param([string] $OutputDirectory)
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'Windows is required.' }
$repo = Split-Path -Parent $PSScriptRoot
if (-not $OutputDirectory) { $OutputDirectory = Join-Path $repo 'target\studio-qa' }
$run = Join-Path ([IO.Path]::GetFullPath($OutputDirectory)) ([guid]::NewGuid().ToString('N'))
$shots = Join-Path $run 'screenshots'
$previous = @{}
Add-Type -AssemblyName System.Drawing
function Test-StudioFrame([string] $Name, [int] $Width, [int] $Height) {
    $image = [Drawing.Bitmap]::FromFile((Join-Path $shots "$Name.png"))
    try {
        if ($image.Width -ne $Width -or $image.Height -ne $Height) {
            throw "Incorrect dimensions for $Name"
        }
        $colors = [Collections.Generic.HashSet[int]]::new()
        for ($y = 0; $y -lt $Height; $y += 23) {
            for ($x = 0; $x -lt $Width; $x += 23) {
                [void]$colors.Add($image.GetPixel($x,$y).ToArgb())
            }
        }
        if ($colors.Count -lt 12) { throw "Empty or incomplete frame $Name" }
    } finally { $image.Dispose() }
}
Push-Location -LiteralPath $repo
try {
    foreach ($name in 'APPDATA','LOCALAPPDATA','OURWALLPAPER_CLOCK_SHOTS') {
        $previous[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
        $path = if ($name -eq 'OURWALLPAPER_CLOCK_SHOTS') { $shots } else { Join-Path $run $name }
        [void][IO.Directory]::CreateDirectory($path)
        [Environment]::SetEnvironmentVariable($name, $path, 'Process')
    }
    cargo test --locked --quiet -- clock_and_settings_fit_and_render_at_native_sizes stats_overlay_is_cached_clamped_and_released
    if ($LASTEXITCODE) { throw "Studio GPU tests failed ($LASTEXITCODE)" }
    $count = 0
    foreach ($view in 'Clock','Stats','General','Performance','Schedule','Hotkeys') {
        foreach ($size in '960x640','1180x740','2560x1440') {
            $w, $h = $size.Split('x')
            foreach ($dpi in 100,125,150) {
                Test-StudioFrame "$view-$size-$dpi" ([int]$w * $dpi / 100) ([int]$h * $dpi / 100)
                $count++
            }
        }
    }
    foreach ($anchor in 'UnderClock','BottomLeft','BottomRight','TopRight') {
        Test-StudioFrame "Hud$anchor" 1920 1080
    }
    Write-Output "$count/54 Studio frames and 4/4 HUD placements passed. Review $shots"
} finally {
    foreach ($name in $previous.Keys) {
        [Environment]::SetEnvironmentVariable($name, $previous[$name], 'Process')
    }
    Pop-Location
}
