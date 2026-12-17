# A small dark window of buttons for `litehands-app --probe risk` (idea #5:
# the risk check reads the control under a click through UI Automation). It
# never takes the keyboard focus, stays on top, and closes itself after
# -Seconds. Nothing in it does anything when clicked; the probe never clicks.
#
# Risky by their words: "Send report", "Delete all", "Submit form".
# Safe: "Save draft", "Open settings", the text box "Postal code" ("post"
# inside a longer word is not the word).

param(
    [int]$X = 40,
    [int]$Y = 40,
    [int]$Seconds = 60
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System.Windows.Forms;
public class QuietForm : Form {
    protected override bool ShowWithoutActivation { get { return true; } }
    protected override CreateParams CreateParams {
        get {
            var p = base.CreateParams;
            p.ExStyle |= 0x08000000 | 0x00000008; // WS_EX_NOACTIVATE | WS_EX_TOPMOST
            return p;
        }
    }
}
'@

$dark = [Drawing.Color]::FromArgb(24, 24, 27)
$text = [Drawing.Color]::Gainsboro
$form = New-Object QuietForm
$form.Text = 'LiteHands risk fixture'
$form.StartPosition = 'Manual'
$form.Location = New-Object Drawing.Point($X, $Y)
$form.ClientSize = New-Object Drawing.Size(420, 150)
$form.BackColor = $dark
$form.ForeColor = $text
$form.FormBorderStyle = 'FixedToolWindow'

$col = 0
$row = 0
foreach ($label in 'Send report', 'Delete all', 'Submit form', 'Save draft', 'Open settings') {
    $b = New-Object Windows.Forms.Button
    $b.Text = $label
    $b.FlatStyle = 'Flat'
    $b.Location = New-Object Drawing.Point((16 + 132 * $col), (16 + 44 * $row))
    $b.Size = New-Object Drawing.Size(120, 32)
    $form.Controls.Add($b)
    $col++
    if ($col -eq 3) { $col = 0; $row++ }
}

$postal = New-Object Windows.Forms.TextBox
$postal.AccessibleName = 'Postal code'
$postal.BackColor = [Drawing.Color]::FromArgb(39, 39, 42)
$postal.ForeColor = $text
$postal.Location = New-Object Drawing.Point(16, 108)
$postal.Size = New-Object Drawing.Size(250, 24)
$form.Controls.Add($postal)

$timer = New-Object Windows.Forms.Timer
$timer.Interval = $Seconds * 1000
$timer.Add_Tick({ $form.Close() })
$timer.Start()
[Windows.Forms.Application]::Run($form)
