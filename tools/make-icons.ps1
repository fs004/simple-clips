# Draws the tray / exe icons (replay arrow around a play sign): orange-yellow = on, grey = off, red = recording.
param([string]$Out = "$PSScriptRoot\..\assets")
Add-Type -AssemblyName System.Drawing
function Write-Icon($path, $color) {
    $png = @(); $sizes = 16, 20, 24, 32, 48, 64, 256
    foreach ($n in $sizes) {
        $b = New-Object Drawing.Bitmap $n, $n; $g = [Drawing.Graphics]::FromImage($b); $g.SmoothingMode = 'AntiAlias'; $g.PixelOffsetMode = 'HighQuality'
        # Shape lives in a 124-unit box; heavier stroke at tray sizes so it stays readable.
        $g.ScaleTransform($n / 128.0, $n / 128.0); $g.TranslateTransform(64, 73)
        $w = if ($n -le 24) { 14 } elseif ($n -le 32) { 12.5 } else { 11 }
        $pen = New-Object Drawing.Pen $color, $w; $pen.StartCap = 'Round'; $pen.EndCap = 'Round'; $pen.LineJoin = 'Round'
        $g.DrawArc($pen, [single]-47, [single]-47, [single]94, [single]94, [single]199.6, [single]-318)
        $g.DrawLines($pen, [Drawing.PointF[]]@((New-Object Drawing.PointF -8, -66), (New-Object Drawing.PointF -23, -42), (New-Object Drawing.PointF 3, -31)))
        # The play sign; its rounded corners come from the outline.
        $k = if ($n -le 24) { 1.12 } else { 1 }; $pen.Width = 8; $play = [Drawing.PointF[]]@((New-Object Drawing.PointF (-10 * $k), (-17 * $k)), (New-Object Drawing.PointF (19 * $k), 0), (New-Object Drawing.PointF (-10 * $k), (17 * $k)))
        $br = New-Object Drawing.SolidBrush $color; $g.FillPolygon($br, $play); $g.DrawPolygon($pen, $play)
        $m = New-Object IO.MemoryStream; $b.Save($m, 'Png'); $png += , $m.ToArray(); $g.Dispose(); $b.Dispose()
    }
    $f = New-Object IO.BinaryWriter ([IO.File]::Create($path)); $f.Write([uint16]0); $f.Write([uint16]1); $f.Write([uint16]$sizes.Count); $off = 6 + 16 * $sizes.Count
    for ($i = 0; $i -lt $sizes.Count; $i++) { $d = [byte]($sizes[$i] % 256); $f.Write($d); $f.Write($d); $f.Write([uint16]0); $f.Write([uint16]1); $f.Write([uint16]32); $f.Write([uint32]$png[$i].Length); $f.Write([uint32]$off); $off += $png[$i].Length }
    foreach ($p in $png) { $f.Write([byte[]]$p) }; $f.Close()
}
$Out = (Resolve-Path $Out).Path
Write-Icon "$Out\on.ico" ([Drawing.Color]::FromArgb(255, 176, 32)); Write-Icon "$Out\off.ico" ([Drawing.Color]::FromArgb(160, 160, 160)); Write-Icon "$Out\rec.ico" ([Drawing.Color]::FromArgb(240, 72, 62))
