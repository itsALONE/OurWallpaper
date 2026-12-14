param(
    [string]$BgPath = "target\banner_bg.png",
    [string]$OutPath = "assets\banner.png"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

Add-Type -AssemblyName System.Drawing

function New-RoundedRectPath([float]$x, [float]$y, [float]$w, [float]$h, [float]$r) {
    $path = New-Object System.Drawing.Drawing2D.GraphicsPath
    $d = $r * 2.0
    $path.AddArc($x, $y, $d, $d, 180, 90)
    $path.AddArc($x + $w - $d, $y, $d, $d, 270, 90)
    $path.AddArc($x + $w - $d, $y + $h - $d, $d, $d, 0, 90)
    $path.AddArc($x, $y + $h - $d, $d, $d, 90, 90)
    $path.CloseFigure()
    return $path
}

$bgFull = (Resolve-Path $BgPath).Path
$outDir = Split-Path -Parent $OutPath
if ($outDir -and -not (Test-Path $outDir)) {
    New-Item -ItemType Directory -Path $outDir -Force | Out-Null
}

$src = [System.Drawing.Bitmap]::FromFile($bgFull)
$bmp = New-Object System.Drawing.Bitmap($src.Width, $src.Height, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
$g = [System.Drawing.Graphics]::FromImage($bmp)

try {
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::HighQuality
    $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.TextRenderingHint = [System.Drawing.Text.TextRenderingHint]::AntiAliasGridFit

    $g.DrawImage($src, 0, 0, $src.Width, $src.Height)

    # Subtle outer 1px obsidian-glass border frame around the 1280x640 card
    $borderPen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(46, 148, 188, 248), 1.5)
    $g.DrawRectangle($borderPen, 1, 1, $src.Width - 3, $src.Height - 3)
    $borderPen.Dispose()

    # Load native Windows 11 typography (Segoe UI Semibold / Bold / Regular)
    $fontTitle = New-Object System.Drawing.Font("Segoe UI", 56, [System.Drawing.FontStyle]::Bold, [System.Drawing.GraphicsUnit]::Pixel)
    $fontStudio = New-Object System.Drawing.Font("Segoe UI Semibold", 13.5, [System.Drawing.FontStyle]::Bold, [System.Drawing.GraphicsUnit]::Pixel)
    $fontSub = New-Object System.Drawing.Font("Segoe UI", 22, [System.Drawing.FontStyle]::Regular, [System.Drawing.GraphicsUnit]::Pixel)
    $fontPill = New-Object System.Drawing.Font("Segoe UI Semibold", 15, [System.Drawing.FontStyle]::Regular, [System.Drawing.GraphicsUnit]::Pixel)
    $fontMeta = New-Object System.Drawing.Font("Consolas", 14, [System.Drawing.FontStyle]::Regular, [System.Drawing.GraphicsUnit]::Pixel)

    $leftX = 486.0

    # Top "STUDIO" glowing badge pill
    $studioPath = New-RoundedRectPath $leftX 152 104 28 14
    $studioFill = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(32, 56, 189, 248))
    $studioStroke = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(145, 56, 189, 248), 1.2)
    $g.FillPath($studioFill, $studioPath)
    $g.DrawPath($studioStroke, $studioPath)
    $dotBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 56, 189, 248))
    $g.FillEllipse($dotBrush, ($leftX + 12), 162, 8, 8)
    $cyanBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 110, 215, 255))
    $g.DrawString("STUDIO", $fontStudio, $cyanBrush, ($leftX + 27), 156.5)
    $studioPath.Dispose(); $studioFill.Dispose(); $studioStroke.Dispose(); $dotBrush.Dispose()

    # Subtle tag beside STUDIO pill
    $mutedBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(215, 148, 163, 184))
    $g.DrawString("WINDOWS 10 & 11 (24H2+)", $fontStudio, $mutedBrush, ($leftX + 120), 156.5)

    # Main Title: "OurWallpaper" (crisp white + subtle drop shadow)
    $shadowBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(130, 4, 8, 18))
    $whiteBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 246, 250, 255))
    $g.DrawString("OurWallpaper", $fontTitle, $shadowBrush, ($leftX - 2), 197)
    $g.DrawString("OurWallpaper", $fontTitle, $whiteBrush, ($leftX - 4), 194)

    # Subtitle
    $subBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(238, 203, 213, 225))
    $g.DrawString("Ultra-Light Open-Source 4K & 3D Live Wallpaper Engine", $fontSub, $subBrush, $leftX, 276)

    # Thin glowing cyan-to-indigo accent divider line
    $divRect = New-Object System.Drawing.RectangleF($leftX, 326, 620, 2)
    $divBrush = New-Object System.Drawing.Drawing2D.LinearGradientBrush(
        $divRect,
        [System.Drawing.Color]::FromArgb(215, 56, 189, 248),
        [System.Drawing.Color]::FromArgb(0, 99, 102, 241),
        0.0
    )
    $g.FillRectangle($divBrush, $divRect)
    $divBrush.Dispose()

    # Feature Highlight Pills (Row 1 + Row 2 cleanly aligned)
    $pills = @(
        @{ Text = "4K 60FPS";           Color = [System.Drawing.Color]::FromArgb(255, 56, 189, 248) },
        @{ Text = "Native 3D & WebGL";  Color = [System.Drawing.Color]::FromArgb(255, 167, 139, 250) },
        @{ Text = "Dual-Monitor";       Color = [System.Drawing.Color]::FromArgb(255, 129, 140, 248) },
        @{ Text = "0% GPU Auto-Pause";  Color = [System.Drawing.Color]::FromArgb(255, 52, 211, 153) }
    )

    $px = $leftX
    $py = 354.0
    $pillH = 38.0
    foreach ($p in $pills) {
        $textSize = $g.MeasureString($p.Text, $fontPill)
        $pw = [math]::Ceiling($textSize.Width + 38.0)
        if (($px + $pw) -gt 1210.0) {
            $px = $leftX
            $py += $pillH + 12.0
        }
        $ppath = New-RoundedRectPath $px $py $pw $pillH 19
        $pfill = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(195, 13, 19, 33))
        $pstroke = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(110, $p.Color.R, $p.Color.G, $p.Color.B), 1.2)
        $pdot = New-Object System.Drawing.SolidBrush($p.Color)
        $g.FillPath($pfill, $ppath)
        $g.DrawPath($pstroke, $ppath)
        $g.FillEllipse($pdot, ($px + 13.0), ($py + 15.0), 8.0, 8.0)
        $g.DrawString($p.Text, $fontPill, $whiteBrush, ($px + 27.0), ($py + 9.0))
        $ppath.Dispose(); $pfill.Dispose(); $pstroke.Dispose(); $pdot.Dispose()
        $px += $pw + 12.0
    }

    # Subtle bottom engineering footer line
    $metaBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(230, 176, 194, 220))
    $g.DrawString("PURE RUST  •  WGPU DX12  •  ZERO ELECTRON  •  15 MB SINGLE BINARY  •  MIT", $fontMeta, $metaBrush, $leftX, 464)

    $fontTitle.Dispose(); $fontStudio.Dispose(); $fontSub.Dispose(); $fontPill.Dispose(); $fontMeta.Dispose()
    $cyanBrush.Dispose(); $mutedBrush.Dispose(); $shadowBrush.Dispose(); $whiteBrush.Dispose(); $subBrush.Dispose(); $metaBrush.Dispose()

    $outFull = Join-Path (Get-Location).Path $OutPath
    $bmp.Save($outFull, [System.Drawing.Imaging.ImageFormat]::Png)
    $bytes = (Get-Item $outFull).Length
    Write-Host ("Wrote {0} ({1}x{2}, {3} bytes)" -f $OutPath, $bmp.Width, $bmp.Height, $bytes)
}
finally {
    $g.Dispose()
    $bmp.Dispose()
    $src.Dispose()
}
