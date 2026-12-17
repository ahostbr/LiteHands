# A small dark window for measuring LiteHands' screen-change check
# (idea #2, `litehands-app --probe change`). It never takes the keyboard
# focus (WS_EX_NOACTIVATE) and stays on top so the capture sees it.
#
# What it shows:
# - a clock ticking every second (noise: must not count as a change);
# - a caret-like 2 px bar blinking every 530 ms (noise);
# - every 5 s one more word on a line (a real change). Each word is logged
#   as "change <unix ms> <word> <cleared>" to -Log right after it is painted
#   (cleared = 1 when the line was emptied first, every 8th word).
#
# -Clock 0 leaves the clock out. The window closes itself after
# -Seconds, so a crashed probe leaves nothing behind.

param(
    [Parameter(Mandatory = $true)][string]$Log,
    [int]$X = 40,
    [int]$Y = 40,
    [int]$Seconds = 90,
    [int]$Clock = 1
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

function Now-Ms { [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() }

$form = New-Object QuietForm
$form.Text = 'LiteHands change fixture'
$form.StartPosition = 'Manual'
$form.Location = New-Object Drawing.Point($X, $Y)
$form.ClientSize = New-Object Drawing.Size(420, 150)
$form.BackColor = [Drawing.Color]::FromArgb(24, 24, 27)
$form.FormBorderStyle = 'FixedToolWindow'

$font = New-Object Drawing.Font('Consolas', 18)
$clockLabel = New-Object Windows.Forms.Label
$clockLabel.Font = $font
$clockLabel.ForeColor = [Drawing.Color]::Gainsboro
$clockLabel.Location = New-Object Drawing.Point(16, 14)
$clockLabel.AutoSize = $true
$clockLabel.Visible = ($Clock -ne 0)
$form.Controls.Add($clockLabel)

$caret = New-Object Windows.Forms.Panel
$caret.BackColor = [Drawing.Color]::White
$caret.Location = New-Object Drawing.Point(16, 66)
$caret.Size = New-Object Drawing.Size(2, 24)
$form.Controls.Add($caret)

$words = New-Object Windows.Forms.Label
$words.Font = New-Object Drawing.Font('Segoe UI', 12)
$words.ForeColor = [Drawing.Color]::Gainsboro
$words.Location = New-Object Drawing.Point(24, 66)
$words.Size = New-Object Drawing.Size(390, 70)
$form.Controls.Add($words)

$pool = 'alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike'.Split(' ')
$started = Now-Ms
$state = @{ lastWord = $started; n = 0; second = -1 }
Set-Content -Path $Log -Value "ready $started" -Encoding ascii

$timer = New-Object Windows.Forms.Timer
$timer.Interval = 40
$timer.Add_Tick({
    $now = Now-Ms
    $sec = [int][Math]::Floor($now / 1000)
    if ($sec -ne $state.second) {
        $state.second = $sec
        $clockLabel.Text = [DateTime]::Now.ToString('HH:mm:ss')
    }
    $caret.Visible = ([int][Math]::Floor(($now - $started) / 530) % 2) -eq 0
    if ($now - $state.lastWord -ge 5000) {
        $state.lastWord = $now
        $state.n += 1
        $cleared = [int]($state.n % 8 -eq 0)
        if ($cleared) { $words.Text = '' }
        $word = $pool[$state.n % $pool.Length]
        $words.Text = ($words.Text + ' ' + $word).Trim()
        $words.Refresh()
        # "change <ms> <word> <1 when the line was cleared first>"
        Add-Content -Path $Log -Value "change $(Now-Ms) $word $cleared" -Encoding ascii
    }
    if ($now - $started -ge $Seconds * 1000) { $form.Close() }
})
$timer.Start()
[Windows.Forms.Application]::Run($form)
