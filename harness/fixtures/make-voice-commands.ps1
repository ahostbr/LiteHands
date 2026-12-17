# Spoken command fixtures for `litehands-app --probe voice` (idea #4):
# Windows' own SAPI voice writes each phrase straight to a 16 kHz mono
# 16-bit WAV file. Nothing is played; no microphone is opened.
#
#   powershell -NoProfile -File harness\fixtures\make-voice-commands.ps1
#
# Output: harness\fixtures\voice\<phrase with dashes>.wav

param([string]$Out = (Join-Path $PSScriptRoot 'voice'))

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Speech
New-Item -ItemType Directory -Force -Path $Out | Out-Null
$format = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(16000, [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen, [System.Speech.AudioFormat.AudioChannel]::Mono)
foreach ($phrase in 'scroll down', 'next tab', 'zoom in') {
    $path = Join-Path $Out (($phrase -replace ' ', '-') + '.wav')
    $synth = New-Object System.Speech.Synthesis.SpeechSynthesizer
    $synth.SetOutputToWaveFile($path, $format)
    $synth.Speak($phrase)
    $synth.Dispose()
    Write-Output "$path $((Get-Item $path).Length)"
}
