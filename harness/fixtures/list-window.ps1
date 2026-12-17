# A larger, Explorer-like dark window for `litehands-app --probe controls`
# (idea #1): a toolbar, tabs, a details list of the real files in
# -Folder, and a search box. It never takes the keyboard focus (Sentinel
# 55dabc44: the probe must read from the background; Explorer itself always
# activates the window it opens, so it is not used) and closes itself after
# -Seconds.
#
# Known controls: toolbar buttons "New folder" and "Sort by name"; tabs
# "Home", "Share", "View"; one list item per file in -Folder; a text box
# "Search". (A WinForms TreeView is not used: on .NET Framework its nodes
# reach UI Automation as unnamed Tree elements, unlike Explorer's tree items.)

param(
    [Parameter(Mandatory = $true)][string]$Folder,
    [int]$X = 40,
    [int]$Y = 40,
    [int]$Seconds = 60
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System.Windows.Forms;
public class QuietListForm : Form {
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
$panel = [Drawing.Color]::FromArgb(39, 39, 42)
$text = [Drawing.Color]::Gainsboro
$form = New-Object QuietListForm
$form.Text = 'LiteHands list fixture'
$form.StartPosition = 'Manual'
$form.Location = New-Object Drawing.Point($X, $Y)
$form.ClientSize = New-Object Drawing.Size(640, 360)
$form.BackColor = $dark
$form.ForeColor = $text
$form.FormBorderStyle = 'FixedToolWindow'

$bar = New-Object Windows.Forms.ToolStrip
$bar.BackColor = $panel
$bar.ForeColor = $text
$bar.RenderMode = 'System'
[void]$bar.Items.Add('New folder')
[void]$bar.Items.Add('Sort by name')
$form.Controls.Add($bar)

$search = New-Object Windows.Forms.TextBox
$search.AccessibleName = 'Search'
$search.Location = New-Object Drawing.Point(420, 32)
$search.Size = New-Object Drawing.Size(200, 24)
$search.BackColor = $panel
$search.ForeColor = $text
$form.Controls.Add($search)

$tabs = New-Object Windows.Forms.TabControl
$tabs.Location = New-Object Drawing.Point(12, 64)
$tabs.Size = New-Object Drawing.Size(170, 280)
foreach ($n in 'Home', 'Share', 'View') { [void]$tabs.TabPages.Add($n) }
$form.Controls.Add($tabs)

$list = New-Object Windows.Forms.ListView
$list.AccessibleName = 'Files'
$list.View = 'Details'
$list.FullRowSelect = $true
$list.Location = New-Object Drawing.Point(194, 64)
$list.Size = New-Object Drawing.Size(434, 280)
$list.BackColor = $panel
$list.ForeColor = $text
[void]$list.Columns.Add('Name', 260)
[void]$list.Columns.Add('Size', 140)
foreach ($f in Get-ChildItem -LiteralPath $Folder -File | Sort-Object Name) {
    $item = New-Object Windows.Forms.ListViewItem($f.Name)
    [void]$item.SubItems.Add("$($f.Length) bytes")
    [void]$list.Items.Add($item)
}
$form.Controls.Add($list)

$timer = New-Object Windows.Forms.Timer
$timer.Interval = $Seconds * 1000
$timer.Add_Tick({ $form.Close() })
$timer.Start()
[Windows.Forms.Application]::Run($form)
