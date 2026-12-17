# A small dark window with known controls, for `litehands-app --probe
# controls` (idea #1: the controls list read from UI Automation). It never
# takes the keyboard focus and closes itself after -Seconds.
#
# Known controls: button "Save draft"; button "Cancel" (disabled: must not
# be listed); check box "Remember me" (checked); text box "Title" holding
# "hello world"; a password box "PIN" holding "secret123" (its value must
# never be read).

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
$form.Text = 'LiteHands controls fixture'
$form.StartPosition = 'Manual'
$form.Location = New-Object Drawing.Point($X, $Y)
$form.ClientSize = New-Object Drawing.Size(420, 190)
$form.BackColor = $dark
$form.ForeColor = $text
$form.FormBorderStyle = 'FixedToolWindow'

function Add-Control($c, $x, $y, $w, $h) {
    $c.Location = New-Object Drawing.Point($x, $y)
    $c.Size = New-Object Drawing.Size($w, $h)
    $form.Controls.Add($c)
}

$title = New-Object Windows.Forms.TextBox
$title.Name = 'Title'
$title.AccessibleName = 'Title'
$title.Text = 'hello world'
$title.BackColor = [Drawing.Color]::FromArgb(39, 39, 42)
$title.ForeColor = $text
Add-Control $title 16 16 250 24

$pin = New-Object Windows.Forms.TextBox
$pin.AccessibleName = 'PIN'
$pin.UseSystemPasswordChar = $true
$pin.Text = 'secret123'
$pin.BackColor = [Drawing.Color]::FromArgb(39, 39, 42)
$pin.ForeColor = $text
Add-Control $pin 16 52 250 24

$remember = New-Object Windows.Forms.CheckBox
$remember.Text = 'Remember me'
$remember.Checked = $true
Add-Control $remember 16 90 200 24

$save = New-Object Windows.Forms.Button
$save.Text = 'Save draft'
$save.FlatStyle = 'Flat'
Add-Control $save 16 130 120 32

$cancel = New-Object Windows.Forms.Button
$cancel.Text = 'Cancel'
$cancel.Enabled = $false
$cancel.FlatStyle = 'Flat'
Add-Control $cancel 150 130 120 32

$timer = New-Object Windows.Forms.Timer
$timer.Interval = $Seconds * 1000
$timer.Add_Tick({ $form.Close() })
$timer.Start()
[Windows.Forms.Application]::Run($form)
