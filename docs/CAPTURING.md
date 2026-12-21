# Capturing your own microphone

Norse Voice only sends a microphone what we have seen its own app send, in our own USB captures. If you
have a microphone we do not support, or a firmware version we have not seen, a careful capture is the
most useful thing you can contribute. You need Windows (or a Windows machine) with the maker's app,
because that app is the one that shows us how a setting is written.

**Never share raw captures.** They can contain your serial number and, if the app updates the
microphone, the maker's firmware. Keep them in `captures/` (git ignores it) and share your findings:
which bytes change, for which setting and value.

## 1. Record

1. Install Wireshark with USBPcap and restart. Plug the microphone into a port of its own.
2. In the USBPcap options, turn on "capture from newly connected devices" and "inject already
   connected devices descriptors". Without the descriptors the tool cannot tell control from sound.
3. Note the versions: Windows, the maker's app, and the microphone's firmware (`bcdDevice`).
   Do not let the app update the firmware.
4. One recording per setting: start, wait 3 seconds, do **one** thing (or one sweep with about
   2 seconds between the steps), wait 3 seconds, stop.

For the RØDE PodMic USB and NT-USB+, `tools/windows/podmic-capture.ps1` does all of this for you, step
by step.

### File names

```
YYYYMMDD-HHMM_<device>_fw<version>_<app><version>_<session>_<short-description>.pcapng
20270105-1930_podmicusb_fw1.1.9_central2.2.0_D2_comp-threshold-sweep.pcapng
```

### The log beside it

Keep a text file with the same name and the ending `.toml`, and write a line each time you do
something. Times are seconds since the recording started. Write down the value the app shows.

```toml
[meta]
device   = "podmicusb"
fw       = "1.1.9"
app      = "central 2.2.0"
session  = "D2"
t_offset = 0.0          # added to every t, if your clock started late

[[action]]
t     = 12.4
what  = "comp.threshold"
value = -30
```

## 2. Analyse

`norse-voice-re` reads capture files only. It never talks to a USB device.

| Command | What it shows |
|---|---|
| `norse-voice-re summary <file>` | Devices, interfaces, end points and how much was sent. Start here to find the device number |
| `norse-voice-re list <file> --device 5 --hid` | One line per transfer |
| `norse-voice-re sweep <file> --log <file>.toml --device 5` | Which bytes change for each action in your log |
| `norse-voice-re pairs <file> --device 5` | Questions and answers side by side |
| `norse-voice-re values <file> --device 5 --log <file>.toml` | Every value seen for each register |
| `norse-voice-re diff <a> <b> --device 5` | What only one of two recordings has |
| `norse-voice-re coverage <folder>` | Which settings are covered, and what is missing |

`norse-voice-re export-fixture <file> --out <folder> --device 5` writes a small test file without
strings, sound and large transfers. It cannot promise that nothing identifying is left, so read the
whole file yourself before you share it.

## 3. Report

Open an issue with the device, the firmware version, the app version and, for each setting, the
register, the layout of the bytes and the range you saw. Say what you **observed** and what you
**concluded**. A setting becomes writable in Norse Voice only after its value has been written and read
back from Linux on that firmware by one of the maintainers.

Please do not try to write values to your microphone by hand, and never replay a firmware update.
