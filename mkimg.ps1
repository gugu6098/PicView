Add-Type -AssemblyName System.Drawing
$bmp = New-Object System.Drawing.Bitmap 1440, 1440
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.SmoothingMode = 'AntiAlias'
$g.Clear([System.Drawing.Color]::FromArgb(30, 34, 40))
$brush = New-Object System.Drawing.Drawing2D.LinearGradientBrush(
    (New-Object System.Drawing.Point 0, 0),
    (New-Object System.Drawing.Point 1440, 1440),
    ([System.Drawing.Color]::FromArgb(230, 80, 60)),
    ([System.Drawing.Color]::FromArgb(40, 110, 220)))
$g.FillRectangle($brush, 0, 0, 1440, 1440)
for ($i = 0; $i -lt 40; $i++) {
    $c = [System.Drawing.Color]::FromArgb(200, (17 * $i) % 255, (53 * $i) % 255, (97 * $i) % 255)
    $p = New-Object System.Drawing.Pen $c, 6
    $g.DrawEllipse($p, 40 + $i * 30, 40 + $i * 28, 300, 300)
}
$f = New-Object System.Drawing.Font 'Segoe UI', 90
$g.DrawString('PicView Bench', $f, [System.Drawing.Brushes]::White, 240, 640)
$bmp.Save('E:\rust\picview\test.jpg', [System.Drawing.Imaging.ImageFormat]::Jpeg)
$g.Dispose(); $bmp.Dispose()
Get-Item 'E:\rust\picview\test.jpg' | Select-Object Length
