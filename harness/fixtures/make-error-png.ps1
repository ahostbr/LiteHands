# Regenerates fixtures/error.png for the explain-1 task. Run from anywhere:
#   pwsh -File harness/fixtures/make-error-png.ps1
# The error dialog's rectangle (440,300 400x200) and the key phrase, the
# code "0x80040154" in the dialog text, are CANONICAL: error.meta.toml and
# suite/v1/explain-1.toml must agree with this script — the suite test
# cross-checks them so nothing can drift silently.
param([string]$Out = (Join-Path $PSScriptRoot "error.png"))

Add-Type -AssemblyName System.Drawing

$w = 1280; $h = 800
$bmp = New-Object System.Drawing.Bitmap($w, $h)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias

# Dark desktop backdrop (master.md: dark theme only).
$g.Clear([System.Drawing.Color]::FromArgb(45, 45, 48))

# Fake app window behind the dialog.
$win = New-Object System.Drawing.Rectangle(200, 150, 880, 500)
$g.FillRectangle([System.Drawing.Brushes]::White, $win)
$g.DrawRectangle([System.Drawing.Pens]::Gray, $win)
$g.FillRectangle((New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(0, 120, 215))), (New-Object System.Drawing.Rectangle(200, 150, 880, 32)))
$titleFont = New-Object System.Drawing.Font('Segoe UI', 12)
$g.DrawString('LiteApp - registration', $titleFont, [System.Drawing.Brushes]::White, 210, 156)

# Error dialog — canonical rect (440,300) 400x200.
$dlg = New-Object System.Drawing.Rectangle(440, 300, 400, 200)
$g.FillRectangle([System.Drawing.Brushes]::White, $dlg)
$redPen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(200, 50, 50), 2)
$g.DrawRectangle($redPen, $dlg)

# Red error icon with a white X.
$g.FillEllipse((New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(200, 50, 50))), (New-Object System.Drawing.Rectangle(460, 325, 40, 40)))
$g.DrawLine([System.Drawing.Pens]::White, 470, 335, 490, 355)
$g.DrawLine([System.Drawing.Pens]::White, 490, 335, 470, 355)

# The checked key phrase is the code 0x80040154 (error.meta.toml) + detail line.
$textFont = New-Object System.Drawing.Font('Segoe UI', 11)
$g.DrawString('Registration failed: code 0x80040154.', $textFont, [System.Drawing.Brushes]::Black, 515, 330)
$g.DrawString('The component could not be initialized.', $textFont, (New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(90, 90, 90))), 515, 356)

# OK button inside the dialog rect.
$btn = New-Object System.Drawing.Rectangle(740, 440, 80, 28)
$g.FillRectangle((New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(230, 230, 230))), $btn)
$g.DrawRectangle([System.Drawing.Pens]::Gray, $btn)
$g.DrawString('OK', $textFont, [System.Drawing.Brushes]::Black, 768, 444)

$g.Dispose()
$bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()
Write-Output "wrote $Out (${w}x${h}); error box = 440,300 400x200; key phrase = '0x80040154'"