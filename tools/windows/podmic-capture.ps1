<#
.SYNOPSIS
    Guided USB captures of a RODE PodMic USB (sessions W1-W24) or NT-USB+ (sessions W1-W17)
    for Norse Voice. One script serves both microphones on the same Windows day.

.DESCRIPTION
    Starts and stops a USBPcap capture, shows the next step of each session, writes the time
    (seconds since the capture started), the setting and the value into a sidecar TOML file
    when you press Enter, checks the capture afterwards, and writes SHA256SUMS.txt.

    The script never talks to the microphone. It only starts USBPcapCMD (or tshark) and reads
    the files they write. Everything you change, you change in RODE Central yourself.

    Plans: our capture plan (PodMic USB) and decision D17.49 (NT-USB+). Step by step:
    `docs/CAPTURING.md`. Take one microphone at a time, with only that one plugged in.

    Works in Windows PowerShell 5.1 and later, no modules needed. Run it as administrator in a
    normal console window (not PowerShell ISE).

.PARAMETER Root
    Folder for all harvest files. Default: Documents\norse-voice-harvest. Each microphone and
    firmware gets its own subfolder (podmicusb-fw<version>, ntusbplus-fw<version>); recordings of
    two microphones or two firmwares are never mixed.

.PARAMETER Fw
    Firmware version of the microphone, for example 1.1.9 (read on Linux in L1, and shown in
    Central). Asked for when missing; remembered per microphone.

.PARAMETER App
    Central and its version, for example "central 2.2.0". Asked for when missing.

.PARAMETER Recording
    Start straight at one recording, for example W4 or W10/comp-ratio.

.PARAMETER Interface
    The USBPcap root hub, for example \\.\USBPcap2. Asked for (and remembered) when missing.

.PARAMETER Tool
    auto (default): USBPcapCMD, or tshark when USBPcapCMD is not found.

.PARAMETER Device
    podmicusb (default) or ntusbplus: which microphone, and so which plan. wirelessmicro only for
    the dress rehearsal (plan F9): the sessions are the PodMic ones, but W1-W3 work the same on
    any microphone.

.PARAMETER Check
    Only check one capture file and exit.

.PARAMETER Coverage
    Only show which recordings and settings are in the sidecars, and exit.

.PARAMETER Sums
    Only write SHA256SUMS.txt for the firmware folder, and exit.

.PARAMETER List
    Only list the recordings and whether they are done, and exit.

.PARAMETER Practice
    Rehearse without capturing: no USBPcap needed, sidecars go to <Root>\practice-<Device>.

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File .\podmic-capture.ps1 -Fw 1.1.9 -App "central 2.2.0"

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File .\podmic-capture.ps1 -Device ntusbplus -Fw 1.0.0 -App "central 2.2.0"
#>
[CmdletBinding()]
param(
    [string]$Root = '',
    [string]$Fw = '',
    [string]$App = '',
    [string]$Recording = '',
    [string]$Interface = '',
    [ValidateSet('auto', 'usbpcapcmd', 'tshark')]
    [string]$Tool = 'auto',
    [string]$Check = '',
    [ValidateSet('podmicusb', 'ntusbplus', 'wirelessmicro')]
    [string]$Device = 'podmicusb',
    [switch]$Coverage,
    [switch]$Sums,
    [switch]$List,
    [switch]$Practice
)

$ScriptVersion = '2'
$Vid = '0x19f7'
# Seconds after a logged action in which its USB writes may come. The action is logged when
# Enter is pressed, just BEFORE it is done in Central, so this has to cover the switch of window.
# On the first Windows day (20 Dec 2026) the clicks came 6-19 s after Enter, so 6 s missed many.
$Window = 20.0
$Inv = [Globalization.CultureInfo]::InvariantCulture

# ------------------------------------------------------------------ output helpers

function Say([string]$text) { Write-Host $text }
function Info([string]$text) { Write-Host $text -ForegroundColor Cyan }
function Good([string]$text) { Write-Host $text -ForegroundColor Green }
function Warn([string]$text) { Write-Host $text -ForegroundColor Yellow }
function Bad([string]$text) { Write-Host $text -ForegroundColor Red }

function Fmt([double]$x, [string]$f) { return $x.ToString($f, $Inv) }

# Runs a program and returns its standard output lines. Errors on stderr are ignored here;
# callers look at the output and $LASTEXITCODE.
function Invoke-Native([string]$exe, [string[]]$arguments) {
    $ErrorActionPreference = 'Continue'
    $out = & $exe @arguments 2>$null
    return @($out | ForEach-Object { [string]$_ })
}

# ------------------------------------------------------------------ the plan
# Every recording: code, short name for the file, part of the plan (1-5 required, 6 optional),
# what the capture must show (D descriptors, H HID writes, A answers, W any writes), title,
# what to prepare before the capture starts, and the steps.

function StepLog([string]$what, [string]$value, [string]$text) {
    return @{ Type = 'log'; What = $what; Value = $value; Text = $text; Repeat = $false }
}
function StepWait([int]$seconds, [string]$text) {
    return @{ Type = 'wait'; Seconds = $seconds; Text = $text }
}
function StepSay([string]$text) {
    return @{ Type = 'say'; Text = $text }
}

function StepsToggle([string]$what, [string]$name, [int]$times) {
    $out = @()
    for ($i = 1; $i -le $times; $i++) {
        $out += StepLog $what 'on' ("Press Enter, then turn {0} ON." -f $name)
        $out += StepLog $what 'off' ("Press Enter, then turn {0} OFF." -f $name)
    }
    return $out
}

function StepsChoice([string]$what, [string]$name, [string[]]$values) {
    $out = @()
    foreach ($v in $values) {
        $out += StepLog $what $v ("Press Enter, then set {0} to {1}." -f $name, $v)
    }
    return $out
}

function StepsDrag([string]$what, [string]$name) {
    return @(
        (StepLog $what 'drag up start' ("Press Enter, then drag {0} SLOWLY from minimum to maximum (about 30 s). Do not release before the end." -f $name)),
        (StepLog $what 'drag up end' 'Press Enter when the slider is at maximum and released.'),
        (StepLog $what 'drag down start' ("Press Enter, then drag {0} SLOWLY back to minimum (about 30 s)." -f $name)),
        (StepLog $what 'drag down end' 'Press Enter when the slider is at minimum and released.')
    )
}

# Five fixed points (plan 6.2). Type the value Central will show, press Enter, then set it.
function StepsFixed([string]$what, [string]$name, [bool]$repeat) {
    $out = @()
    $labels = @(
        @('min', 'its MINIMUM'),
        @('1/4', 'about one quarter'),
        @('mid', 'the MIDDLE'),
        @('3/4', 'about three quarters'),
        @('max', 'its MAXIMUM')
    )
    foreach ($l in $labels) {
        $s = StepLog $what $l[0] ("Type the value Central will show, press Enter, then set {0} to {1}." -f $name, $l[1])
        $s.Repeat = $repeat
        $out += $s
    }
    return $out
}

function StepsSlider([string]$what, [string]$name) {
    return @((StepsFixed $what $name $false) + (StepsDrag $what $name))
}

# Fixed values (W8: 0 to 100 in steps of 10), then the drag.
function StepsPoints([string]$what, [string]$name, [string[]]$values) {
    $out = @()
    foreach ($v in $values) {
        $out += StepLog $what $v ("Press Enter, then set {0} to {1}." -f $name, $v)
    }
    return @($out + (StepsDrag $what $name))
}

function Rec([string]$code, [string]$slug, [int]$part, [string]$expect, [string]$title, [string[]]$before, [object[]]$steps) {
    return @{
        Code = $code; Slug = $slug; Part = $part; Expect = $expect; Title = $title
        Before = $before; Steps = $steps; Id = ('{0}/{1}' -f $code, $slug)
    }
}

$Tens = @('0', '10', '20', '30', '40', '50', '60', '70', '80', '90', '100')
$Adv = 'Central: processing mode Advanced.'
$OpenMic = 'Central is open and shows the microphone.'

# Recordings that are the same on every microphone; only their code differs between the plans.
function RecPlug([string]$code) {
    return (Rec $code 'plug' 1 'D' 'Plug in with Central closed' @(
            'RODE Central is CLOSED (also from the tray, next to the clock).',
            'The microphone is UNPLUGGED.') @(
            (StepLog 'plug' '' 'Press Enter, then plug the microphone in.'),
            (StepWait 15 'Waiting while Windows sets the microphone up. Touch nothing')))
}
function RecCentralOpen([string]$code, [string]$extra) {
    return (Rec $code 'central-open' 1 'DHA' 'Open Central' @(
            'The microphone is plugged in. Central is CLOSED.',
            'If Central offers or demands a FIRMWARE UPDATE: do NOT click it. Type x to stop the capture first, then ask the maintainer.') @(
            (StepLog 'central.open' '' 'Press Enter, then start RODE Central.'),
            (StepLog 'central.shown' '' 'Press Enter as soon as the microphone shows in Central.'),
            (StepWait 20 'Touch nothing'),
            (StepLog 'screenshots' '' ('Press Enter, then take a screenshot of EVERY page in Central (Win+Shift+S). Change nothing.' + $extra)),
            (StepSay 'Press Enter when the screenshots are done.')))
}
function RecIdle([string]$code) {
    return (Rec $code 'idle' 1 'HA' 'Idle for 60 s, then close Central' @($OpenMic) @(
            (StepLog 'idle' '' 'Press Enter, then touch nothing for 60 s.'),
            (StepWait 60 'Touch nothing'),
            (StepLog 'central.close' '' 'Press Enter, then close Central completely (also from the tray).'),
            (StepWait 5 'Wait')))
}
function RecState([string]$code, [string]$slug, [string]$state, [string]$before) {
    return (Rec $code $slug 4 'HA' ('Central reads state {0}' -f $state) @(
            $before,
            'Take screenshots of all pages, write the values down, then close Central completely.') @(
            (StepLog 'central.open' ('state ' + $state) 'Press Enter, then start RODE Central.'),
            (StepLog 'central.shown' '' 'Press Enter as soon as the microphone shows in Central.'),
            (StepWait 20 'Touch nothing'),
            (StepLog 'screenshots' '' 'Press Enter, then take screenshots of every page again. Change nothing.'),
            (StepSay 'Press Enter when the screenshots are done.')))
}
function RecReplug([string]$code) {
    return (Rec $code 'replug' 5 'HA' 'Unplug and plug in from state B' @(
            'The microphone is in state B. Central is CLOSED.') @(
            (StepLog 'unplug' '' 'Press Enter, then pull the USB cable out.'),
            (StepWait 10 'Leave it unplugged'),
            (StepLog 'plug' '' 'Press Enter, then plug the cable back in.'),
            (StepWait 10 'Wait'),
            (StepLog 'central.open' '' 'Press Enter, then start RODE Central.'),
            (StepLog 'central.shown' '' 'Press Enter as soon as the microphone shows in Central.'),
            (StepWait 20 'Touch nothing'),
            (StepSay 'Take screenshots: which values survived? Note anything odd with n <text>. Press Enter.')))
}
function UnplugSoon([string]$what, [string]$text) {
    return @(
        (StepLog $what '' $text),
        (StepWait 2 'Get ready to unplug'),
        (StepLog 'unplug' '' 'Press Enter, then pull the USB cable out AT ONCE.'),
        (StepWait 10 'Leave it unplugged'),
        (StepLog 'plug' '' 'Press Enter, then plug the cable back in.'),
        (StepWait 10 'Wait'),
        (StepLog 'central.shown' '' 'Press Enter when Central shows the microphone again (open Central if it closed).'),
        (StepWait 20 'Touch nothing'),
        (StepSay 'Take a screenshot: did the new value survive? Note it with n <text>. Press Enter.'))
}
function RecPresets([string]$code) {
    return (Rec $code 'presets' 6 'W' 'Presets in Central' @($OpenMic,
            'Type r instead of a name to log one more preset than listed.') @(
            (StepLog 'preset.load' '' 'Type the preset name, press Enter, then load that preset.'),
            (StepLog 'preset.load' '' 'Type the preset name, press Enter, then load the next preset.'),
            (StepLog 'preset.load' '' 'Type the preset name, press Enter, then load the next preset.')))
}
# More controls for a processor than on and off are not in the plan yet: they are noted, never guessed.
$MoreControls = 'If Central shows more controls for it than on and off: take a screenshot, note them with n <text>, change nothing. Press Enter.'

# ==== plan podmicusb (our capture plan)
$PlanPodMic = @(
    # ---- Part 1: the basis (must be taken)
    (RecPlug 'W1'),
    (RecCentralOpen 'W2' ''),
    (RecIdle 'W3'),
    (Rec 'W4' 'hpf' 1 'W' 'High-pass on and off, three times' @($OpenMic) @(
            StepsToggle 'hpf.enabled' 'the high-pass filter' 3)),
    (Rec 'W5' 'gain' 1 'W' 'Gain sweep' @($OpenMic,
            'If Central only changes the value when the mouse is released, use the arrow keys for the drag and note it (n arrow keys).') @(
            StepsSlider 'input.gain' 'Gain')),
    # ---- Part 2: daily use (must be taken)
    (Rec 'W6' 'mute-monitor' 2 'W' 'Mute, direct monitor and monitor mix' @($OpenMic,
            'A control Central does not have: type na at its step.') @(
            (StepsToggle 'input.mute' 'Mute' 2) +
            (StepsToggle 'monitor.direct' 'direct monitoring' 2) +
            (StepsSlider 'monitor.mix' 'the monitor mix'))),
    (Rec 'W7' 'processing' 2 'W' 'Processing Off, Basic, Advanced' @($OpenMic) @(
            StepsChoice 'processing.mode' 'processing' @('Off', 'Basic', 'Advanced', 'Basic', 'Off'))),
    (Rec 'W8' 'tone-depth' 2 'W' 'Depth 0 to 100' @('Central: processing Basic. Sparkle and Punch at 50.') @(
            StepsPoints 'tone.depth' 'Depth' $Tens)),
    (Rec 'W8' 'tone-sparkle' 2 'W' 'Sparkle 0 to 100' @('Central: processing Basic. Depth and Punch at 50.') @(
            StepsPoints 'tone.sparkle' 'Sparkle' $Tens)),
    (Rec 'W8' 'tone-punch' 2 'W' 'Punch 0 to 100' @('Central: processing Basic. Depth and Sparkle at 50.') @(
            StepsPoints 'tone.punch' 'Punch' $Tens)),
    (Rec 'W9' 'tone-interplay' 2 'W' 'Depth, Sparkle and Punch together' @(
            'Central: processing Basic. Depth, Sparkle and Punch at 50.') @(
            (StepLog 'tone.depth' '0' 'Press Enter, then set Depth to 0.'),
            (StepLog 'tone.sparkle' '0' 'Press Enter, then set Sparkle to 0.'),
            (StepLog 'tone.punch' '0' 'Press Enter, then set Punch to 0.  -> (0,0,0)'),
            (StepLog 'tone.depth' '100' 'Press Enter, then set Depth to 100.  -> (100,0,0)'),
            (StepLog 'tone.depth' '0' 'Press Enter, then set Depth to 0.'),
            (StepLog 'tone.sparkle' '100' 'Press Enter, then set Sparkle to 100.  -> (0,100,0)'),
            (StepLog 'tone.sparkle' '0' 'Press Enter, then set Sparkle to 0.'),
            (StepLog 'tone.punch' '100' 'Press Enter, then set Punch to 100.  -> (0,0,100)'),
            (StepLog 'tone.depth' '100' 'Press Enter, then set Depth to 100.'),
            (StepLog 'tone.sparkle' '100' 'Press Enter, then set Sparkle to 100.  -> (100,100,100)'),
            (StepLog 'processing.mode' 'Advanced' 'Press Enter, then switch processing to Advanced.'),
            (StepLog 'comp.threshold' '' 'Type the new value, press Enter, then change the compressor threshold (ONE value only).'),
            (StepLog 'processing.mode' 'Basic' 'Press Enter, then switch processing back to Basic.'),
            (StepSay 'Look: did Basic overwrite the Advanced value? Take a screenshot, note it with n <text>, then press Enter.'))),
    # ---- Part 3: Advanced, one recording per parameter (must be taken)
    (Rec 'W10' 'comp-enabled' 3 'W' 'Compressor on and off' @($Adv) @(StepsToggle 'comp.enabled' 'the compressor' 3)),
    (Rec 'W10' 'comp-threshold' 3 'W' 'Compressor threshold' @($Adv, 'Compressor ON.') @(StepsSlider 'comp.threshold' 'the threshold')),
    (Rec 'W10' 'comp-ratio' 3 'W' 'Compressor ratio' @($Adv, 'Compressor ON.') @(StepsSlider 'comp.ratio' 'the ratio')),
    (Rec 'W11' 'comp-attack' 3 'W' 'Compressor attack' @($Adv, 'Compressor ON.') @(StepsSlider 'comp.attack' 'the attack')),
    (Rec 'W11' 'comp-release' 3 'W' 'Compressor release' @($Adv, 'Compressor ON.') @(StepsSlider 'comp.release' 'the release')),
    (Rec 'W11' 'comp-makeup' 3 'W' 'Compressor make-up gain' @($Adv, 'Compressor ON.') @(StepsSlider 'comp.makeup' 'the make-up gain')),
    (Rec 'W12' 'gate-enabled' 3 'W' 'Noise gate on and off' @($Adv) @(StepsToggle 'gate.enabled' 'the noise gate' 3)),
    (Rec 'W12' 'gate-threshold' 3 'W' 'Noise gate threshold' @($Adv, 'Noise gate ON.') @(StepsSlider 'gate.threshold' 'the threshold')),
    (Rec 'W12' 'gate-range' 3 'W' 'Noise gate range' @($Adv, 'Noise gate ON.') @(StepsSlider 'gate.range' 'the range')),
    (Rec 'W13' 'gate-attack' 3 'W' 'Noise gate attack' @($Adv, 'Noise gate ON.') @(StepsSlider 'gate.attack' 'the attack')),
    (Rec 'W13' 'gate-hold' 3 'W' 'Noise gate hold' @($Adv, 'Noise gate ON.') @(StepsSlider 'gate.hold' 'the hold')),
    (Rec 'W13' 'gate-release' 3 'W' 'Noise gate release' @($Adv, 'Noise gate ON.') @(StepsSlider 'gate.release' 'the release')),
    (Rec 'W13' 'gate-hysteresis' 3 'W' 'Noise gate hysteresis' @($Adv, 'Noise gate ON.') @(StepsSlider 'gate.hysteresis' 'the hysteresis')),
    (Rec 'W14' 'exciter-enabled' 3 'W' 'Exciter on and off' @($Adv) @(StepsToggle 'exciter.enabled' 'the exciter' 3)),
    (Rec 'W14' 'exciter-amount' 3 'W' 'Exciter amount' @($Adv, 'Exciter ON.') @(StepsSlider 'exciter.amount' 'the exciter amount')),
    (Rec 'W14' 'exciter-tune' 3 'W' 'Exciter tune' @($Adv, 'Exciter ON.') @(StepsSlider 'exciter.tune' 'the exciter tune')),
    (Rec 'W15' 'bass-enabled' 3 'W' 'Bass on and off' @($Adv) @(StepsToggle 'bass.enabled' 'the bass enhancer' 3)),
    (Rec 'W15' 'bass-amount' 3 'W' 'Bass amount' @($Adv, 'Bass ON.') @(StepsSlider 'bass.amount' 'the bass amount')),
    (Rec 'W15' 'bass-tune' 3 'W' 'Bass tune' @($Adv, 'Bass ON.') @(StepsSlider 'bass.tune' 'the bass tune')),
    (Rec 'W16' 'hpf' 3 'W' 'Control: high-pass again' @($OpenMic) @(StepsToggle 'hpf.enabled' 'the high-pass filter' 3)),
    (Rec 'W16' 'comp' 3 'W' 'Control: compressor again, the same fixed points' @($Adv) @(
            (StepsToggle 'comp.enabled' 'the compressor' 1) +
            (StepLog 'comp.enabled' 'on' 'Press Enter, then turn the compressor ON.') +
            (StepsFixed 'comp.threshold' 'the threshold' $true) +
            (StepsFixed 'comp.ratio' 'the ratio' $true))),
    (Rec 'W16' 'exciter' 3 'W' 'Control: exciter again, the same fixed points' @($Adv) @(
            (StepsToggle 'exciter.enabled' 'the exciter' 1) +
            (StepLog 'exciter.enabled' 'on' 'Press Enter, then turn the exciter ON.') +
            (StepsFixed 'exciter.amount' 'the exciter amount' $true) +
            (StepsFixed 'exciter.tune' 'the exciter tune' $true))),
    # ---- Part 4: read back (must be taken)
    (RecState 'W17' 'state-a' 'A' 'BEFORE this capture: set EVERY setting to its own unusual value (state A, see the handoff).'),
    (RecState 'W18' 'state-b' 'B' 'BEFORE this capture: set EVERY setting to a value different from state A (state B).'),
    (Rec 'W19' 'wheel' 4 '' 'The wheel with Central open, then closed' @($OpenMic) @(
            (StepLog 'wheel.press' '1' 'Press Enter, then press the wheel once.'),
            (StepLog 'wheel.press' '2' 'Press Enter, then press the wheel once more.'),
            (StepLog 'wheel.press' '3' 'Press Enter, then press the wheel a third time.'),
            (StepLog 'wheel.turn' 'up and back' 'Press Enter, then turn the wheel a little one way and back.'),
            (StepLog 'central.close' '' 'Press Enter, then close Central completely (also from the tray).'),
            (StepWait 5 'Wait'),
            (StepLog 'wheel.press' '1' 'Press Enter, then press the wheel once.'),
            (StepLog 'wheel.press' '2' 'Press Enter, then press the wheel once more.'),
            (StepLog 'wheel.press' '3' 'Press Enter, then press the wheel a third time.'),
            (StepLog 'wheel.turn' 'up and back' 'Press Enter, then turn the wheel a little one way and back.'))),
    # ---- Part 5: memory (must be taken)
    (RecReplug 'W20'),
    (Rec 'W21' 'replug-mute' 5 'HA' 'As W20, with mute on and monitoring changed' @(
            $OpenMic, 'The microphone is in state B.') @(
            (StepLog 'input.mute' 'on' 'Press Enter, then turn Mute ON.'),
            (StepLog 'monitor.direct' '' 'Type the new value, press Enter, then change direct monitoring.'),
            (StepLog 'central.close' '' 'Press Enter, then close Central completely (also from the tray).'),
            (StepWait 5 'Wait'),
            (StepLog 'unplug' '' 'Press Enter, then pull the USB cable out.'),
            (StepWait 10 'Leave it unplugged'),
            (StepLog 'plug' '' 'Press Enter, then plug the cable back in.'),
            (StepWait 10 'Wait'),
            (StepLog 'central.open' '' 'Press Enter, then start RODE Central.'),
            (StepLog 'central.shown' '' 'Press Enter as soon as the microphone shows in Central.'),
            (StepWait 20 'Touch nothing'),
            (StepSay 'Take screenshots: is Mute still on? Monitoring? Note it with n <text>. Press Enter.'))),
    (Rec 'W22' 'unplug-after-change' 5 'W' 'Change one value, unplug after about 3 s' @(
            $OpenMic, 'Never unplug while a slider is moving: type the value into Central or click once.') @(
            UnplugSoon 'comp.threshold' 'Type the new value, press Enter, then change the compressor threshold with ONE click or typed value.')),
    # ---- Part 6: if there is time
    (Rec 'W23' 'connect' 6 '' 'RODE Connect (or UNIFY) and the wheel' @(
            'Only if you have installed RODE Connect (or UNIFY). Central is CLOSED.') @(
            (StepLog 'connect.open' '' 'Press Enter, then start RODE Connect (or UNIFY).'),
            (StepWait 30 'Touch nothing'),
            (StepLog 'wheel.press' '1' 'Press Enter, then press the wheel once.'),
            (StepLog 'wheel.press' '2' 'Press Enter, then press the wheel once more.'),
            (StepLog 'wheel.press' '3' 'Press Enter, then press the wheel a third time.'),
            (StepLog 'connect.close' '' 'Press Enter, then close the program completely.'))),
    (RecPresets 'W24')
)

# Distinct logged values needed per setting (toggle 2, choice 3, slider 5) for the coverage.
$NeedsPodMic = @{
    'input.gain' = 5; 'input.mute' = 2; 'hpf.enabled' = 2; 'monitor.direct' = 2; 'monitor.mix' = 5
    'processing.mode' = 3; 'tone.depth' = 5; 'tone.sparkle' = 5; 'tone.punch' = 5
    'comp.enabled' = 2; 'comp.threshold' = 5; 'comp.ratio' = 5; 'comp.attack' = 5; 'comp.release' = 5; 'comp.makeup' = 5
    'gate.enabled' = 2; 'gate.threshold' = 5; 'gate.range' = 5; 'gate.attack' = 5; 'gate.hold' = 5; 'gate.release' = 5; 'gate.hysteresis' = 5
    'exciter.enabled' = 2; 'exciter.amount' = 5; 'exciter.tune' = 5
    'bass.enabled' = 2; 'bass.amount' = 5; 'bass.tune' = 5
    'wheel.press' = 1; 'wheel.turn' = 1
}
# ==== end plan podmicusb

# ==== plan ntusbplus (D17.49)
# The NT-USB+ has no mute, no processing modes and no wheel. It has two dials on the body (RODE's
# guide: monitor mix on top, headphone level below; whether they report anything is what W10 shows).
$PlanNtUsbPlus = @(
    # ---- Part 1: the basis (must be taken)
    (RecPlug 'W1'),
    (RecCentralOpen 'W2' ' Note for each processor whether Central has more than on and off.'),
    (RecIdle 'W3'),
    (Rec 'W4' 'hpf' 1 'W' 'High-pass Off, 75 Hz and 100 Hz' @($OpenMic,
            'If Central has only on and off for the high-pass filter: log on as the frequency it shows, and note it with n <text>.') @(
            StepsChoice 'hpf.mode' 'the high-pass filter' @('Off', '75 Hz', '100 Hz', '75 Hz', 'Off', '100 Hz', 'Off'))),
    (Rec 'W5' 'gain' 1 'W' 'Gain sweep' @($OpenMic,
            'If Central only changes the value when the mouse is released, use the arrow keys for the drag and note it (n arrow keys).') @(
            StepsSlider 'input.gain' 'Gain')),
    # ---- Part 2: the processors and the dials (must be taken)
    (Rec 'W6' 'gate' 2 'W' 'Noise gate on and off' @($OpenMic) @(
            (StepsToggle 'gate.enabled' 'the noise gate' 3) + (StepSay $MoreControls))),
    (Rec 'W7' 'comp' 2 'W' 'Compressor on and off' @($OpenMic) @(
            (StepsToggle 'comp.enabled' 'the compressor' 3) + (StepSay $MoreControls))),
    (Rec 'W8' 'exciter' 2 'W' 'Aural Exciter on and off' @($OpenMic) @(
            (StepsToggle 'exciter.enabled' 'the Aural Exciter' 3) + (StepSay $MoreControls))),
    (Rec 'W9' 'bass' 2 'W' 'Big Bottom on and off' @($OpenMic) @(
            (StepsToggle 'bass.enabled' 'Big Bottom' 3) + (StepSay $MoreControls))),
    (Rec 'W10' 'mix-dials' 2 '' 'Monitor mix in Central, then both dials on the microphone' @($OpenMic,
            'A control Central does not have: type na at its step. Headphones are not needed.') @(
            (StepsSlider 'monitor.mix' 'the monitor mix') +
            (StepLog 'dial.top' 'down' 'Press Enter, then turn the TOP dial on the microphone all the way down.') +
            (StepLog 'dial.top' 'up' 'Press Enter, then turn the TOP dial all the way up.') +
            (StepLog 'dial.top' 'mid' 'Press Enter, then turn the TOP dial back to the middle.') +
            (StepLog 'dial.bottom' 'down' 'Press Enter, then turn the BOTTOM dial all the way down.') +
            (StepLog 'dial.bottom' 'up' 'Press Enter, then turn the BOTTOM dial all the way up.') +
            (StepLog 'dial.bottom' 'mid' 'Press Enter, then turn the BOTTOM dial back to the middle.') +
            (StepSay 'Did Central show any dial move? Note it with n <text>. Press Enter.'))),
    # ---- Part 3: control (must be taken)
    (Rec 'W11' 'control' 3 'W' 'Control: high-pass and the processors again' @($OpenMic) @(
            (StepsChoice 'hpf.mode' 'the high-pass filter' @('75 Hz', '100 Hz', 'Off')) +
            (StepsToggle 'gate.enabled' 'the noise gate' 1) +
            (StepsToggle 'comp.enabled' 'the compressor' 1) +
            (StepsToggle 'exciter.enabled' 'the Aural Exciter' 1) +
            (StepsToggle 'bass.enabled' 'Big Bottom' 1))),
    # ---- Part 4: read back (must be taken)
    (RecState 'W12' 'state-a' 'A' 'BEFORE this capture: set gain, high-pass and every processor to their own unusual values (state A).'),
    (RecState 'W13' 'state-b' 'B' 'BEFORE this capture: set every setting to a value different from state A (state B).'),
    # ---- Part 5: memory (must be taken)
    (RecReplug 'W14'),
    (Rec 'W15' 'unplug-after-change' 5 'W' 'Change one value, unplug after about 3 s' @(
            $OpenMic, 'Change it with ONE click; never unplug while a slider is moving.') @(
            UnplugSoon 'gate.enabled' 'Type the new value (on or off), press Enter, then switch the noise gate with ONE click.')),
    # ---- Part 6: if there is time
    (Rec 'W16' 'connect' 6 '' 'RODE Connect (or UNIFY) and the dials' @(
            'Only if you have installed RODE Connect (or UNIFY). Central is CLOSED.') @(
            (StepLog 'connect.open' '' 'Press Enter, then start RODE Connect (or UNIFY).'),
            (StepWait 30 'Touch nothing'),
            (StepLog 'dial.top' 'up and back' 'Press Enter, then turn the TOP dial a little one way and back.'),
            (StepLog 'dial.bottom' 'up and back' 'Press Enter, then turn the BOTTOM dial a little one way and back.'),
            (StepLog 'connect.close' '' 'Press Enter, then close the program completely.'))),
    (RecPresets 'W17')
)

$NeedsNtUsbPlus = @{
    'input.gain' = 5; 'hpf.mode' = 3; 'gate.enabled' = 2; 'comp.enabled' = 2; 'exciter.enabled' = 2; 'bass.enabled' = 2
    'monitor.mix' = 5; 'dial.top' = 1; 'dial.bottom' = 1
}
# ==== end plan ntusbplus

# One script serves both microphones on the same Windows day; each gets its own folder.
if ($Device -eq 'ntusbplus') {
    $Plan = $PlanNtUsbPlus
    $Needs = $NeedsNtUsbPlus
} else {
    $Plan = $PlanPodMic
    $Needs = $NeedsPodMic
}
$NotInCentral = 'n/a'

# ------------------------------------------------------------------ files and folders

function Get-RootDir {
    if ($Root) { return $Root }
    return (Join-Path ([Environment]::GetFolderPath('MyDocuments')) 'norse-voice-harvest')
}

function Read-Settings([string]$dir) {
    $s = @{}
    $p = Join-Path $dir 'settings.txt'
    if (Test-Path -LiteralPath $p) {
        foreach ($line in (Get-Content -LiteralPath $p)) {
            if ($line -match '^([a-z]+)=(.*)$') { $s[$Matches[1]] = $Matches[2] }
        }
    }
    return $s
}

function Write-Settings([string]$dir, [hashtable]$s) {
    $lines = @()
    foreach ($k in ($s.Keys | Sort-Object)) { $lines += ('{0}={1}' -f $k, $s[$k]) }
    Write-Text (Join-Path $dir 'settings.txt') (($lines -join "`n") + "`n")
}

# UTF-8 without BOM and with LF, so the files read the same on Linux.
function Write-Text([string]$path, [string]$text) {
    $enc = New-Object System.Text.UTF8Encoding $false
    [System.IO.File]::WriteAllText($path, $text, $enc)
}

function Add-Text([string]$path, [string]$text) {
    $enc = New-Object System.Text.UTF8Encoding $false
    [System.IO.File]::AppendAllText($path, $text, $enc)
}

function Get-Recs([string]$id) {
    if (-not $id) { return @() }
    if ($id.Contains('/')) { return @($Plan | Where-Object { $_.Id -eq $id }) }
    return @($Plan | Where-Object { $_.Code -eq $id })
}

# Files of a recording in the folder (not in discarded\).
function Get-RecFiles([string]$dir, [hashtable]$rec, [string]$ext) {
    if (-not (Test-Path -LiteralPath $dir)) { return @() }
    $pattern = '*_{0}_{1}{2}' -f $rec.Code, $rec.Slug, $ext
    return @(Get-ChildItem -LiteralPath $dir -Filter $pattern -File -ErrorAction SilentlyContinue | Sort-Object Name)
}

function Test-Done([string]$dir, [hashtable]$rec) {
    if ($Practice) { return ((Get-RecFiles $dir $rec '.toml').Count -gt 0) }
    return (((Get-RecFiles $dir $rec '.pcapng').Count + (Get-RecFiles $dir $rec '.pcap').Count) -gt 0)
}

# ------------------------------------------------------------------ sidecar

function ConvertTo-TomlString([string]$s) {
    $s = $s -replace '[\x00-\x1f]', ' '
    $s = $s -replace '\\', '\\'
    $s = $s -replace '"', '\"'
    return '"' + $s + '"'
}

# Numbers stay numbers (a decimal comma becomes a point); everything else is a string.
function ConvertTo-TomlValue([string]$v) {
    $t = $v.Trim()
    if ($t -match '^[+-]?\d+$') { return ([string]([long]$t)) }
    if ($t -match '^[+-]?\d+[.,]\d+$') {
        $d = [double]::Parse(($t -replace ',', '.'), $Inv)
        return $d.ToString('0.0##########', $Inv)
    }
    return (ConvertTo-TomlString $t)
}

function Save-Sidecar([hashtable]$ctx) {
    $m = $ctx.Meta
    $lines = @(
        '# Written by tools/windows/podmic-capture.ps1 (Norse Voice). See `docs/CAPTURING.md`.',
        '# t is seconds since the script started the capture; t0_epoch is that moment in Unix time.',
        '[meta]',
        ('device       = {0}' -f (ConvertTo-TomlString $Device)),
        ('fw           = {0}' -f (ConvertTo-TomlString $m.Fw)),
        ('app          = {0}' -f (ConvertTo-TomlString $m.App)),
        ('session      = {0}' -f (ConvertTo-TomlString $m.Code)),
        ('recording    = {0}' -f (ConvertTo-TomlString $m.Id)),
        ('capture      = {0}' -f (ConvertTo-TomlString $m.Capture)),
        ('capture_tool = {0}' -f (ConvertTo-TomlString $m.ToolName)),
        ('tool         = {0}' -f (ConvertTo-TomlString ('podmic-capture.ps1 ' + $ScriptVersion))),
        't_offset     = 0.0',
        ('t0_epoch     = {0}' -f (Fmt $m.T0Epoch '0.000')),
        ('window       = {0}' -f (Fmt $Window '0.0')),
        ('note         = {0}' -f (ConvertTo-TomlString $m.Title))
    )
    if ($ctx.Notes.Count -gt 0) {
        $items = @($ctx.Notes | ForEach-Object { ConvertTo-TomlString $_ })
        $lines += ('notes        = [{0}]' -f ($items -join ', '))
    }
    foreach ($a in $ctx.Actions) {
        $lines += ''
        $lines += '[[action]]'
        $lines += ('t     = {0}' -f (Fmt $a.T '0.000'))
        $lines += ('what  = {0}' -f (ConvertTo-TomlString $a.What))
        if ($a.Value -ne '') { $lines += ('value = {0}' -f (ConvertTo-TomlValue $a.Value)) }
    }
    Write-Text $ctx.SidecarPath (($lines -join "`n") + "`n")
}

# Fixed-point values logged for a key earlier: those of the newest sidecar (other than this
# session) that has at least five, else every value found.
function Get-EarlierValues([string]$dir, [string]$key, [string]$notCode) {
    $all = @()
    $best = @()
    if (-not (Test-Path -LiteralPath $dir)) { return $all }
    foreach ($f in (Get-ChildItem -LiteralPath $dir -Filter '*.toml' -File | Sort-Object Name)) {
        if ($f.Name -match ('_' + $notCode + '_')) { continue }
        $vals = @()
        $what = $null
        foreach ($line in (Get-Content -LiteralPath $f.FullName)) {
            if ($line -match '^what\s*=\s*"(.*)"\s*$') { $what = $Matches[1] }
            elseif ($line -match '^value\s*=\s*"?(.*?)"?\s*$' -and $what -eq $key) {
                $v = $Matches[1]
                if (-not $v.StartsWith('drag') -and $v -ne $NotInCentral -and $v -notmatch '^(on|off|min|max|mid|1/4|3/4)$') { $vals += $v }
                $what = $null
            }
        }
        $all += $vals
        if ($vals.Count -ge 5) { $best = $vals }
    }
    if ($best.Count -ge 5) { return $best }
    return $all
}

# ------------------------------------------------------------------ tools

function Find-Tool([string]$name, [string[]]$candidates) {
    foreach ($c in $candidates) {
        if ($c -and (Test-Path -LiteralPath $c)) { return $c }
    }
    $cmd = Get-Command $name -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) { return $cmd.Path }
    return $null
}

function Get-ProgramDirs {
    $dirs = @()
    if ($env:ProgramFiles) { $dirs += $env:ProgramFiles }
    $x86 = [Environment]::GetEnvironmentVariable('ProgramFiles(x86)')
    if ($x86) { $dirs += $x86 }
    return $dirs
}

$ProgDirs = Get-ProgramDirs
$UsbPcapCmd = Find-Tool 'USBPcapCMD.exe' @($ProgDirs | ForEach-Object { Join-Path $_ 'USBPcap\USBPcapCMD.exe' })
$Tshark = Find-Tool 'tshark.exe' @($ProgDirs | ForEach-Object { Join-Path $_ 'Wireshark\tshark.exe' })
$Editcap = Find-Tool 'editcap.exe' @($ProgDirs | ForEach-Object { Join-Path $_ 'Wireshark\editcap.exe' })

function Get-CaptureTool {
    if ($Tool -eq 'usbpcapcmd' -or ($Tool -eq 'auto' -and $UsbPcapCmd)) {
        if (-not $UsbPcapCmd) { throw 'USBPcapCMD.exe not found. Install USBPcap (it comes with the Wireshark installer).' }
        return 'usbpcapcmd'
    }
    if (-not $Tshark) { throw 'Neither USBPcapCMD.exe nor tshark.exe found. Install Wireshark with USBPcap.' }
    return 'tshark'
}

function Get-ToolName([string]$kind) {
    if ($kind -eq 'usbpcapcmd') {
        $v = (Get-Item -LiteralPath $UsbPcapCmd).VersionInfo.FileVersion
        return ('USBPcapCMD {0}' -f $v)
    }
    $l = @(Invoke-Native $Tshark @('--version'))
    if ($l.Count -gt 0) { return $l[0] }
    return 'tshark'
}

# USBPcap root hubs, each with the devices USBPcap sees on it.
function Get-Hubs([string]$kind) {
    $hubs = @()
    if ($kind -eq 'usbpcapcmd') {
        foreach ($line in (Invoke-Native $UsbPcapCmd @('--extcap-interfaces'))) {
            if ($line -match '^interface \{value=([^}]+)\}') { $hubs += $Matches[1] }
        }
    } else {
        foreach ($line in (Invoke-Native $Tshark @('-D'))) {
            if ($line -match '(\\\\\.\\USBPcap\d+)') { $hubs += $Matches[1] }
        }
    }
    return $hubs
}

function Get-HubDevices([string]$hub) {
    $names = @()
    if (-not $UsbPcapCmd) { return $names }
    $out = Invoke-Native $UsbPcapCmd @('--extcap-config', '--extcap-interface', $hub)
    $arg = $null
    foreach ($line in $out) {
        if ($line -match '^arg \{number=(\d+)\}\{call=--devices\}') { $arg = $Matches[1] }
    }
    if ($null -eq $arg) { return $names }
    foreach ($line in $out) {
        if ($line -match ('^value \{arg=' + $arg + '\}.*\{display=([^}]*)\}')) { $names += $Matches[1] }
    }
    return $names
}

function Select-Hub([string]$kind) {
    $hubs = @(Get-Hubs $kind)
    if ($hubs.Count -eq 0) {
        throw 'No USBPcap root hubs found. Is USBPcap installed, and was Windows restarted after that?'
    }
    Info 'USBPcap root hubs (the microphone must be PLUGGED IN now so it can be found):'
    for ($i = 0; $i -lt $hubs.Count; $i++) {
        Say ('  {0}. {1}' -f ($i + 1), $hubs[$i])
        foreach ($d in (Get-HubDevices $hubs[$i])) {
            if ($d -match 'PodMic|NT-USB|RODE|19f7') { Good ('       {0}   <-- the microphone?' -f $d) } else { Say ('       {0}' -f $d) }
        }
    }
    while ($true) {
        $a = Read-Host 'Number of the root hub the microphone is on'
        $n = 0
        if ([int]::TryParse($a, [ref]$n) -and $n -ge 1 -and $n -le $hubs.Count) { return $hubs[$n - 1] }
        Warn 'Type one of the numbers above.'
    }
}

# ------------------------------------------------------------------ capture start and stop

function Initialize-ConsoleCtl {
    if (-not ('NorseVoice.ConsoleCtl' -as [type])) {
        Add-Type -Namespace NorseVoice -Name ConsoleCtl -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true)]
public static extern bool GenerateConsoleCtrlEvent(uint dwCtrlEvent, uint dwProcessGroupId);
[DllImport("kernel32.dll", SetLastError = true)]
public static extern bool SetConsoleCtrlHandler(System.IntPtr handler, bool add);
'@
    }
}

function Start-Capture([string]$kind, [string]$hub, [string]$file, [string]$logBase) {
    if ($kind -eq 'usbpcapcmd') {
        $exe = $UsbPcapCmd
        $argLine = '-d {0} -o "{1}" --capture-from-all-devices --capture-from-new-devices --inject-descriptors' -f $hub, $file
    } else {
        $exe = $Tshark
        $argLine = '-q -i {0} -w "{1}"' -f $hub, $file
    }
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $t0 = [DateTimeOffset]::UtcNow
    $p = Start-Process -FilePath $exe -ArgumentList $argLine -NoNewWindow -PassThru `
        -RedirectStandardOutput ($logBase + '.out.txt') -RedirectStandardError ($logBase + '.err.txt')
    $null = $p.Handle
    Start-Sleep -Milliseconds 1500
    if ($p.HasExited) {
        Bad ('The capture tool stopped at once (exit code {0}):' -f $p.ExitCode)
        Get-Content -LiteralPath ($logBase + '.err.txt') -ErrorAction SilentlyContinue | ForEach-Object { Bad ('  ' + $_) }
        Get-Content -LiteralPath ($logBase + '.out.txt') -ErrorAction SilentlyContinue | ForEach-Object { Bad ('  ' + $_) }
        throw 'Capture did not start. Run the script as administrator; try -Tool tshark if this keeps happening.'
    }
    return @{ Process = $p; Stopwatch = $sw; T0Epoch = ($t0.ToUnixTimeMilliseconds() / 1000.0) }
}

# Stops the tool the way Ctrl+C would, so it can finish the file. This script ignores the
# Ctrl+C meanwhile. Hard stop after 5 s.
function Stop-Capture([hashtable]$cap) {
    $p = $cap.Process
    if ($p.HasExited) { return $true }
    Initialize-ConsoleCtl
    $clean = $false
    [void][NorseVoice.ConsoleCtl]::SetConsoleCtrlHandler([IntPtr]::Zero, $true)
    try {
        [void][NorseVoice.ConsoleCtl]::GenerateConsoleCtrlEvent(0, 0)
        $clean = $p.WaitForExit(5000)
        Start-Sleep -Milliseconds 500
    } finally {
        [void][NorseVoice.ConsoleCtl]::SetConsoleCtrlHandler([IntPtr]::Zero, $false)
    }
    if (-not $clean) {
        Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 500
        Warn 'The capture tool had to be stopped hard. The last packets may be missing; the check below tells.'
    }
    return $clean
}

# USBPcapCMD writes classic pcap; editcap turns it into pcapng (the name convention).
function Convert-ToPcapng([string]$pcap, [string]$pcapng) {
    if (-not $Editcap) {
        Warn 'editcap.exe not found: keeping the .pcap file (norse-voice-re reads it too).'
        return $pcap
    }
    $null = Invoke-Native $Editcap @('-F', 'pcapng', $pcap, $pcapng)
    if ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath $pcapng)) {
        Remove-Item -LiteralPath $pcap
        return $pcapng
    }
    Warn 'editcap could not convert the file: keeping the .pcap file.'
    if (Test-Path -LiteralPath $pcapng) { Remove-Item -LiteralPath $pcapng }
    return $pcap
}

# ------------------------------------------------------------------ check a capture

function Get-Count([string]$file, [string]$filter) {
    $out = Invoke-Native $Tshark @('-r', $file, '-Y', $filter, '-T', 'fields', '-e', 'frame.number')
    return @($out | Where-Object { $_ -match '^\d+' }).Count
}

function Get-FwFromBcd([string]$bcd) {
    if ($bcd -notmatch '^0x([0-9a-fA-F]{1,4})$') { return '' }
    $v = [Convert]::ToInt32($Matches[1], 16)
    $hi = $v -shr 8
    $lo = $v -band 0xff
    return ('{0:x}.{1:x}.{2:x}' -f $hi, ($lo -shr 4), ($lo -band 0xf))
}

# Returns @{ Ok = $true/$false/$null; Text = '...' }. $null: could not check (no tshark).
function Invoke-Check([string]$file, [string]$expect, [string]$fw) {
    if (-not $Tshark) {
        Warn 'tshark.exe not found: the capture is NOT checked here.'
        Warn 'Copy the files to Linux and run: norse-voice-re coverage <folder>'
        return @{ Ok = $null; Text = 'unchecked (no tshark)' }
    }
    $problems = @()
    $rows = Invoke-Native $Tshark @('-r', $file, '-Y', ('usb.idVendor == ' + $Vid), '-T', 'fields', '-e', 'usb.device_address', '-e', 'usb.bcdDevice', '-e', 'usb.idProduct')
    $addrs = @()
    $bcds = @()
    foreach ($r in $rows) {
        $f = $r -split "`t"
        if ($f.Count -ge 1 -and $f[0] -match '^\d+$' -and $addrs -notcontains $f[0]) { $addrs += $f[0] }
        if ($f.Count -ge 2 -and $f[1] -and $bcds -notcontains $f[1]) { $bcds += $f[1] }
    }
    if ($addrs.Count -gt 0) {
        $mic = '(' + (($addrs | ForEach-Object { 'usb.device_address == ' + $_ }) -join ' || ') + ')'
        $ifaces = Get-Count $file ($mic + ' && usb.bDescriptorType == 0x04')
    } else {
        $mic = 'usb.device_address >= 0'
        $ifaces = 0
    }
    $desc = ($addrs.Count -gt 0 -and $ifaces -gt 0)
    $setReport = Get-Count $file ($mic + ' && usb.bmRequestType == 0x21 && (usbhid.setup.bRequest == 9 || usb.setup.bRequest == 9)')
    $intrOut = Get-Count $file ($mic + ' && usb.transfer_type == 0x01 && usb.endpoint_address.direction == 0 && usb.data_len > 0')
    $classOut = Get-Count $file ($mic + ' && (usb.bmRequestType == 0x21 || usb.bmRequestType == 0x22)')
    $answers = Get-Count $file ($mic + ' && usb.transfer_type == 0x01 && usb.endpoint_address.direction == 1 && usb.data_len > 0')
    $hid = $setReport + $intrOut
    $writes = $classOut + $intrOut

    $capFw = ''
    foreach ($b in $bcds) { $capFw = Get-FwFromBcd $b }
    Say ('  microphone address(es): {0}' -f ($(if ($addrs.Count) { $addrs -join ', ' } else { 'not found' })))
    Say ('  descriptors: {0}   firmware from bcdDevice: {1}' -f ($(if ($desc) { 'yes' } else { 'no' })), ($(if ($capFw) { $capFw } else { '?' })))
    Say ('  HID writes: {0}   all host writes: {1}   answers from the microphone: {2}' -f $hid, $writes, $answers)
    if ($addrs.Count -eq 0) { Warn '  (no descriptors: the counts are for every device on the hub)' }

    if ($expect.Contains('D') -and -not $desc) { $problems += 'no descriptors of the microphone (inject descriptors? right hub?)' }
    if ($expect.Contains('H') -and $hid -eq 0) { $problems += 'no HID writes' }
    if ($expect.Contains('W') -and $writes -eq 0) { $problems += 'no host writes' }
    if ($expect.Contains('A') -and $answers -eq 0) { $problems += 'no answers from the microphone' }
    if ($capFw -and $fw -and $capFw -ne $fw) {
        $problems += ('FIRMWARE: the capture says {0}, this folder is fw {1}. STOP and ask the maintainer.' -f $capFw, $fw)
    }
    if ($problems.Count -eq 0) {
        Good '  check: OK'
        return @{ Ok = $true; Text = ('OK (hid {0}, writes {1}, answers {2})' -f $hid, $writes, $answers) }
    }
    foreach ($pr in $problems) { Bad ('  check: ' + $pr) }
    return @{ Ok = $false; Text = ('FAIL: ' + ($problems -join '; ')) }
}

# ------------------------------------------------------------------ coverage on the sidecars

function Show-Coverage([string]$dir) {
    Info ('Coverage of the sidecars in {0}' -f $dir)
    $missing = @()
    foreach ($r in $Plan) {
        if ($r.Part -le 5 -and -not (Test-Done $dir $r)) { $missing += $r.Id }
    }
    $logged = @{}
    $na = @{}
    if (Test-Path -LiteralPath $dir) {
        foreach ($f in (Get-ChildItem -LiteralPath $dir -Filter '*.toml' -File)) {
            $what = $null
            foreach ($line in (Get-Content -LiteralPath $f.FullName)) {
                if ($line -match '^what\s*=\s*"(.*)"\s*$') {
                    $what = $Matches[1]
                    if (-not $logged.ContainsKey($what)) { $logged[$what] = @{} }
                } elseif ($line -match '^value\s*=\s*"?(.*?)"?\s*$' -and $what) {
                    $v = $Matches[1]
                    if ($v -eq $NotInCentral) { $na[$what] = $true }
                    elseif (-not $v.StartsWith('drag')) { $logged[$what][$v] = $true }
                    $what = $null
                }
            }
        }
    }
    if ($missing.Count -eq 0) { Good '  all recordings of part 1-5 are there' }
    else { Warn ('  recordings missing (part 1-5): ' + ($missing -join ', ')) }
    $gaps = 0
    foreach ($k in ($Needs.Keys | Sort-Object)) {
        $n = 0
        if ($logged.ContainsKey($k)) { $n = $logged[$k].Count }
        if ($na.ContainsKey($k)) { Say ('  {0,-18} not in Central' -f $k); continue }
        if ($n -lt $Needs[$k]) {
            Warn ('  {0,-18} {1}/{2} distinct values logged' -f $k, $n, $Needs[$k])
            $gaps++
        }
    }
    if ($gaps -eq 0) { Good '  every setting has enough logged values' }
    Say '  This looks at the sidecars only. The full check (writes in each window, descriptors,'
    Say '  answers) runs on Linux: norse-voice-re coverage <folder>'
}

function Write-Sums([string]$dir) {
    $out = Join-Path $dir 'SHA256SUMS.txt'
    $lines = @()
    foreach ($f in (Get-ChildItem -LiteralPath $dir -File -Recurse | Sort-Object FullName)) {
        if ($f.Name -eq 'SHA256SUMS.txt') { continue }
        $rel = $f.FullName.Substring($dir.TrimEnd('\').Length + 1) -replace '\\', '/'
        $h = (Get-FileHash -LiteralPath $f.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        $lines += ('{0}  {1}' -f $h, $rel)
    }
    Write-Text $out (($lines -join "`n") + "`n")
    Good ('Wrote {0} ({1} files). On Linux: sha256sum -c SHA256SUMS.txt' -f $out, $lines.Count)
}

function Write-Versions([string]$dir, [string]$toolName) {
    $os = ''
    try {
        $o = Get-CimInstance Win32_OperatingSystem
        $os = '{0} {1} (build {2})' -f $o.Caption, $o.Version, $o.BuildNumber
    } catch { $os = [Environment]::OSVersion.VersionString }
    $ws = ''
    if ($Tshark) { $l = @(Invoke-Native $Tshark @('--version')); if ($l.Count -gt 0) { $ws = $l[0] } }
    $up = ''
    if ($UsbPcapCmd) { $up = (Get-Item -LiteralPath $UsbPcapCmd).VersionInfo.FileVersion }
    $block = @(
        ('windows   = {0}' -f $os),
        ('wireshark = {0}' -f $ws),
        ('usbpcap   = {0}' -f $up),
        ('capture   = {0}' -f $toolName),
        ('central   = {0}' -f $App),
        ('firmware  = {0}' -f $Fw),
        ('script    = podmic-capture.ps1 {0}' -f $ScriptVersion)
    ) -join "`n"
    $p = Join-Path $dir 'versjoner.txt'
    $old = ''
    if (Test-Path -LiteralPath $p) { $old = [System.IO.File]::ReadAllText($p) }
    if (-not $old.Contains($block)) {
        if ($old) { Warn 'Versions changed since the last run (see versjoner.txt). Did Central update itself? Tell the maintainer.' }
        Add-Text $p ("[{0}]`n{1}`n`n" -f (Get-Date -Format 'yyyy-MM-dd HH:mm'), $block)
    }
}

# ------------------------------------------------------------------ one recording

function Show-Help {
    Say '  At a step:  Enter = log it with the value shown in [ ]   text = log it with that value'
    Say '              s = skip this step   na = Central does not have this setting (skips its steps)'
    Say '              r = log it and do the same step once more   u = undo the last logged line'
    Say '              @ <what> <value> = log something else now   n <text> = note   x = stop the capture now'
}

function Invoke-Recording([hashtable]$rec, [string]$dir, [string]$kind, [string]$hub) {
    Say ''
    Info ('=== {0}: {1} ===' -f $rec.Id, $rec.Title)
    Say 'Before the capture:'
    foreach ($b in $rec.Before) { Say ('  - ' + $b) }
    $a = Read-Host 'Enter = start the capture, b = back to the menu'
    if ($a -eq 'b') { return }

    $stamp = Get-Date -Format 'yyyyMMdd-HHmm'
    $appSlug = ($App -replace '\s', '').ToLowerInvariant()
    $stem = '{0}_{1}_fw{2}_{3}_{4}_{5}' -f $stamp, $Device, $Fw, $appSlug, $rec.Code, $rec.Slug
    $n = 2
    while (Test-Path -LiteralPath (Join-Path $dir ($stem + '.toml'))) {
        $stem = '{0}_{1}_fw{2}_{3}_{4}_{5}-{6}' -f $stamp, $Device, $Fw, $appSlug, $rec.Code, $rec.Slug, $n
        $n++
    }
    $raw = Join-Path $dir ($stem + $(if ($kind -eq 'usbpcapcmd') { '.pcap' } else { '.pcapng' }))
    $logBase = Join-Path $env:TEMP ('norse-voice-' + $stem)

    $ctx = @{
        SidecarPath = (Join-Path $dir ($stem + '.toml'))
        Actions = (New-Object System.Collections.ArrayList)
        Notes = (New-Object System.Collections.ArrayList)
        Meta = @{ Fw = $Fw; App = $App; Code = $rec.Code; Id = $rec.Id; Title = $rec.Title
            Capture = ($stem + '.pcapng'); ToolName = ''; T0Epoch = 0.0 }
    }
    if ($Practice) {
        $cap = @{ Process = $null; Stopwatch = [Diagnostics.Stopwatch]::StartNew(); T0Epoch = ([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() / 1000.0) }
        $ctx.Meta.ToolName = 'practice, no capture'
        Warn 'PRACTICE: nothing is captured.'
    } else {
        $ctx.Meta.ToolName = Get-ToolName $kind
        $cap = Start-Capture $kind $hub $raw $logBase
        Good ('Capture running: {0}' -f $raw)
    }
    $ctx.Meta.T0Epoch = $cap.T0Epoch
    Save-Sidecar $ctx
    $sw = $cap.Stopwatch
    StepWaitRun 3 'Capture started, wait'
    Show-Help

    $steps = @($rec.Steps)
    $i = 0
    $stopped = $false
    $naKey = ''
    while ($i -lt $steps.Count) {
        $s = $steps[$i]
        if (-not $Practice -and $cap.Process.HasExited) {
            Bad 'The capture tool stopped by itself! Was the microphone disconnected (H12)? STOP and note what happened.'
            [void]$ctx.Notes.Add(('{0} s: capture tool stopped by itself' -f (Fmt $sw.Elapsed.TotalSeconds '0.0')))
            $stopped = $true
            break
        }
        if ($s.Type -eq 'wait') { StepWaitRun $s.Seconds $s.Text; $i++; continue }
        if ($s.Type -eq 'say') { $null = Read-Host ('  ' + $s.Text); $i++; continue }
        if ($naKey -and $s.What -eq $naKey) { $i++; continue }
        $def = $s.Value
        if ($s.Repeat) {
            $earlier = @(Get-EarlierValues $dir $s.What $rec.Code)
            $pos = [array]::IndexOf([string[]]@('min', '1/4', 'mid', '3/4', 'max'), [string]$s.Value)
            if ($earlier.Count -ge 5 -and $pos -ge 0) { $def = $earlier[$pos] }
            if ($earlier.Count -gt 0) { Say ('    earlier values of {0}: {1}' -f $s.What, ($earlier -join ', ')) }
        }
        Say ''
        Info ('  [{0}/{1}] {2}' -f ($i + 1), $steps.Count, $s.Text)
        $in = Read-Host ('  {0} [{1}]' -f $s.What, $def)
        $t = $sw.Elapsed.TotalSeconds
        $in = $in.Trim()
        if ($in -eq '?') { Show-Help; continue }
        if ($in -eq 's') { $i++; continue }
        if ($in -eq 'x') {
            $why = Read-Host '  Why stop? (short note)'
            [void]$ctx.Notes.Add(('{0} s: stopped early: {1}' -f (Fmt $t '0.0'), $why))
            $stopped = $true
            break
        }
        if ($in -eq 'u') {
            if ($ctx.Actions.Count -gt 0) {
                $last = $ctx.Actions[$ctx.Actions.Count - 1]
                $ctx.Actions.RemoveAt($ctx.Actions.Count - 1)
                Warn ('    removed: {0} {1} = {2}' -f (Fmt $last.T '0.000'), $last.What, $last.Value)
                Save-Sidecar $ctx
            }
            continue
        }
        if ($in.StartsWith('n ')) {
            [void]$ctx.Notes.Add(('{0} s: {1}' -f (Fmt $t '0.0'), $in.Substring(2).Trim()))
            Save-Sidecar $ctx
            continue
        }
        if ($in.StartsWith('@ ')) {
            $parts = $in.Substring(2).Trim() -split '\s+', 2
            $val = ''
            if ($parts.Count -gt 1) { $val = $parts[1] }
            [void]$ctx.Actions.Add(@{ T = $t; What = $parts[0]; Value = $val })
            Save-Sidecar $ctx
            Good ('    logged {0}  {1} = {2}' -f (Fmt $t '0.000'), $parts[0], $val)
            continue
        }
        $value = $def
        $again = $false
        if ($in -eq 'na') { $value = $NotInCentral; $naKey = $s.What }
        elseif ($in -eq 'r') { $again = $true }
        elseif ($in -ne '') { $value = $in }
        [void]$ctx.Actions.Add(@{ T = $t; What = $s.What; Value = $value })
        Save-Sidecar $ctx
        Good ('    logged {0}  {1} = {2}' -f (Fmt $t '0.000'), $s.What, $value)
        if (-not $again) { $i++ }
    }

    if (-not $stopped) {
        Say ''
        while ($true) {
            $in = Read-Host '  All steps done. Enter = stop the capture, n <text> = note, @ <what> <value> = log more'
            $t = $sw.Elapsed.TotalSeconds
            if ($in.StartsWith('n ')) { [void]$ctx.Notes.Add(('{0} s: {1}' -f (Fmt $t '0.0'), $in.Substring(2).Trim())); Save-Sidecar $ctx; continue }
            if ($in.StartsWith('@ ')) {
                $parts = $in.Substring(2).Trim() -split '\s+', 2
                $val = ''
                if ($parts.Count -gt 1) { $val = $parts[1] }
                [void]$ctx.Actions.Add(@{ T = $t; What = $parts[0]; Value = $val })
                Save-Sidecar $ctx
                continue
            }
            break
        }
        StepWaitRun 3 'Wait before stopping'
    }

    $file = ''
    $check = @{ Ok = $null; Text = 'practice' }
    if (-not $Practice) {
        $null = Stop-Capture $cap
        $file = Convert-ToPcapng $raw (Join-Path $dir ($stem + '.pcapng'))
        $ctx.Meta.Capture = Split-Path -Leaf $file
        Save-Sidecar $ctx
        Remove-Item -LiteralPath ($logBase + '.out.txt'), ($logBase + '.err.txt') -ErrorAction SilentlyContinue
        $size = (Get-Item -LiteralPath $file).Length
        Good ('Saved {0} ({1:N1} MB) and {2}' -f (Split-Path -Leaf $file), ($size / 1MB), (Split-Path -Leaf $ctx.SidecarPath))
        Info 'Checking the capture:'
        $check = Invoke-Check $file $rec.Expect $Fw
    }
    $keep = Read-Host 'Keep this recording? Enter = yes, n = move it to discarded\'
    $kept = 'yes'
    if ($keep -eq 'n') {
        $gone = Join-Path $dir 'discarded'
        if (-not (Test-Path -LiteralPath $gone)) { New-Item -ItemType Directory -Path $gone | Out-Null }
        Move-Item -LiteralPath $ctx.SidecarPath -Destination $gone
        if ($file) { Move-Item -LiteralPath $file -Destination $gone }
        $kept = 'no (discarded)'
        Warn 'Moved to discarded\. Nothing is deleted.'
    }
    $notes = ''
    if ($ctx.Notes.Count -gt 0) { $notes = ' notes: ' + ($ctx.Notes -join ' | ') }
    $line = '{0}  {1}  {2}  check: {3}  kept: {4}{5}' -f (Get-Date -Format 'yyyy-MM-dd HH:mm'), $rec.Id, $stem, $check.Text, $kept, $notes
    Add-Text (Join-Path $dir 'oppsummering.txt') ($line + "`n")
    if ($check.Ok -eq $false -and $kept -eq 'yes') {
        Bad 'The check failed. Fix the cause and take this recording again before going on (plan 6.3).'
    }
    if ($rec.Code -eq 'W5' -and $kept -eq 'yes') { Invoke-StopCheck $dir }
}

function StepWaitRun([int]$sec, [string]$text) {
    for ($k = $sec; $k -gt 0; $k--) {
        Write-Host -NoNewline ("`r  {0} ... {1,3} s " -f $text, $k)
        Start-Sleep -Seconds 1
    }
    Write-Host ("`r  {0} ... done      " -f $text)
}

# Plan 6.3: after W5, stop and check W1, W2, W4 and W5 before anything else.
function Invoke-StopCheck([string]$dir) {
    if ($Practice) { return }
    Say ''
    Info '=== STOP AND CHECK (plan 6.3): descriptors in W1, questions and answers in W2, writes in W4 and W5 ==='
    $allOk = $true
    foreach ($id in @('W1/plug', 'W2/central-open', 'W4/hpf', 'W5/gain')) {
        $r = @(Get-Recs $id)[0]
        $files = @(Get-RecFiles $dir $r '.pcapng') + @(Get-RecFiles $dir $r '.pcap')
        if ($files.Count -eq 0) { Bad ('  {0}: no recording' -f $id); $allOk = $false; continue }
        $f = $files[$files.Count - 1].FullName
        Info ('  {0}: {1}' -f $id, (Split-Path -Leaf $f))
        $c = Invoke-Check $f $r.Expect $Fw
        if ($c.Ok -ne $true) { $allOk = $false }
    }
    if ($allOk) {
        Good 'Part 1 is good. Go on with part 2.'
    } else {
        Bad 'Something is missing or could not be checked. Do NOT take more recordings on a setup that does not work.'
        Bad 'Fix it here (or check on Linux with norse-voice-re coverage), then take the failed recordings again.'
    }
    $null = Read-Host 'Press Enter when you have read this'
}

# ------------------------------------------------------------------ main

$rootDir = Get-RootDir
if (-not (Test-Path -LiteralPath $rootDir)) { New-Item -ItemType Directory -Path $rootDir | Out-Null }
$settings = Read-Settings $rootDir
# The firmware is remembered per microphone, so the second microphone of the day never gets the
# first one's version as its default. The PodMic keeps the plain key it always had.
$FwKey = 'fw'
if ($Device -ne 'podmicusb') { $FwKey = 'fw' + $Device }

if ($Check) {
    if (-not $Fw -and $settings.ContainsKey($FwKey)) { $Fw = $settings[$FwKey] }
    $expect = ''
    foreach ($r in $Plan) { if ($Check -match ('_' + $r.Code + '_' + $r.Slug)) { $expect = $r.Expect } }
    $null = Invoke-Check $Check $expect $Fw
    exit 0
}

if (-not $Fw) {
    $last = ''
    if ($settings.ContainsKey($FwKey)) { $last = $settings[$FwKey] }
    $a = Read-Host ('Firmware version of the microphone (as read on Linux in L1), e.g. 1.1.9 [{0}]' -f $last)
    if ($a) { $Fw = $a.Trim() } else { $Fw = $last }
}
if ($Fw -notmatch '^\d+(\.\d+)+$') { Bad 'The firmware version looks wrong (expected digits and dots, e.g. 1.1.9).'; exit 1 }
if (-not $App) {
    $last = ''
    if ($settings.ContainsKey('app')) { $last = $settings['app'] }
    $a = Read-Host ('RODE Central and its version, e.g. "central 2.2.0" [{0}]' -f $last)
    if ($a) { $App = $a.Trim() } else { $App = $last }
}
if ($App -notmatch '^[A-Za-z]+ ?\d+(\.\d+)*$') { Bad 'Write the program and its version, e.g. central 2.2.0'; exit 1 }
$settings[$FwKey] = $Fw
$settings['app'] = $App
Write-Settings $rootDir $settings

if ($Practice) { $fwDir = Join-Path $rootDir ('practice-' + $Device) } else { $fwDir = Join-Path $rootDir ($Device + '-fw' + $Fw) }
if (-not (Test-Path -LiteralPath $fwDir)) { New-Item -ItemType Directory -Path $fwDir | Out-Null }
$others = @(Get-ChildItem -LiteralPath $rootDir -Directory -Filter ($Device + '-fw*') | Where-Object { $_.FullName -ne $fwDir })
if ($others.Count -gt 0) {
    Warn ('Other firmware folders: {0}. Recordings of different firmwares are never mixed; this run writes to {1}' -f (($others | ForEach-Object { $_.Name }) -join ', '), (Split-Path -Leaf $fwDir))
}

if ($List) {
    foreach ($r in $Plan) {
        $mark = ' '
        if (Test-Done $fwDir $r) { $mark = 'x' }
        Say ('  [{0}] {1,-22} part {2}  {3}' -f $mark, $r.Id, $r.Part, $r.Title)
    }
    exit 0
}
if ($Coverage) { Show-Coverage $fwDir; exit 0 }
if ($Sums) { Write-Sums $fwDir; exit 0 }

$kind = ''
$hub = ''
if (-not $Practice) {
    $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    if (-not $isAdmin) { Bad 'Run this script as administrator (USBPcap needs it).'; exit 1 }
    if ($Host.Name -ne 'ConsoleHost') { Bad 'Run this script in a normal PowerShell console window, not in the ISE.'; exit 1 }
    $kind = Get-CaptureTool
    if ($kind -eq 'tshark') { Warn 'USBPcapCMD.exe not found: capturing with tshark. Check that descriptors are in W1.' }
    $hub = $Interface
    if (-not $hub -and $settings.ContainsKey('interface')) {
        $hub = $settings['interface']
        $a = Read-Host ('Root hub {0} (from last time). Enter = keep it, c = choose again' -f $hub)
        if ($a -eq 'c') { $hub = '' }
    }
    if (-not $hub) { $hub = Select-Hub $kind }
    $settings['interface'] = $hub
    Write-Settings $rootDir $settings
    Write-Versions $fwDir (Get-ToolName $kind)
}

Info ('Folder: {0}' -f $fwDir)
Info ('Firmware {0}, {1}, hub {2}' -f $Fw, $App, $(if ($hub) { $hub } else { '(practice)' }))
Warn 'Never click Reset, Restore, Factory or Update firmware in Central. Anything unexpected: stop and ask the maintainer.'

$first = $true
while ($true) {
    $next = $null
    foreach ($r in $Plan) { if ($r.Part -le 5 -and -not (Test-Done $fwDir $r)) { $next = $r; break } }
    $pick = @()
    if ($first -and $Recording) {
        $pick = @(Get-Recs $Recording)
        if ($pick.Count -eq 0) { Warn ('Unknown recording: {0}' -f $Recording) }
    }
    $first = $false
    if ($pick.Count -eq 0) {
        Say ''
        if ($next) { Info ('Next: {0}  {1}' -f $next.Id, $next.Title) } else { Good ('All recordings of part 1-5 are done. Part 6 ({0}) only if there is time.' -f ((@($Plan | Where-Object { $_.Part -eq 6 } | ForEach-Object { $_.Code })) -join ', ')) }
        $a = Read-Host 'Enter = start the next one, or type W4 / W10/comp-ratio, l = list, c = coverage, h = checksums, q = quit'
        $a = $a.Trim()
        if ($a -eq 'q') { break }
        if ($a -eq 'l') { foreach ($r in $Plan) { $m = ' '; if (Test-Done $fwDir $r) { $m = 'x' }; Say ('  [{0}] {1,-22} part {2}  {3}' -f $m, $r.Id, $r.Part, $r.Title) }; continue }
        if ($a -eq 'c') { Show-Coverage $fwDir; continue }
        if ($a -eq 'h') { Write-Sums $fwDir; continue }
        if ($a -eq '') { if ($next) { $pick = @($next) } else { continue } } else { $pick = @(Get-Recs $a) }
        if ($pick.Count -eq 0) { Warn 'Unknown recording. Type l for the list.'; continue }
    }
    foreach ($r in $pick) { Invoke-Recording $r $fwDir $kind $hub }
}

if (-not $Practice) {
    Write-Sums $fwDir
    Say ''
    Info 'Before Windows is closed (plan 6.4):'
    Say '  1. Coverage: every gap in part 1-5 is taken now (c in the menu; full check on Linux).'
    Say '  2. Set the microphone to state B again and take new screenshots.'
    Say '  3. SHA256SUMS.txt is written; add deviations, dialogs and disconnects to oppsummering.txt.'
    Say '  4. Copy the whole folder to Linux and run sha256sum -c SHA256SUMS.txt there before deleting anything here.'
}
