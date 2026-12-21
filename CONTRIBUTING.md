# Contributing

Norse Voice is a small project run in spare time. Issues are welcome; replies may take a while. The most
valuable contribution is a careful report or capture from your own microphone, not code
(see [docs/CAPTURING.md](docs/CAPTURING.md)).

## Ground rules

* **The microphone's safety comes first.** Nothing may save to flash, reset, or touch firmware or the
  bootloader. A setting is written only when it is marked `WriteVerified`, inside the range we have
  seen, on a firmware version we have captures from, and it is read back after the write. These checks
  live in the service and the transport layer, not only in the interface.
* **Sound is never interrupted.** Nothing claims, detaches or resets the audio interface.
* **Clean provenance.** Everything about a device is verified against our own USB captures before it
  is used. Never copy code, firmware or tables from the maker's software. Do not copy code from other
  projects unless a maintainer has agreed and the licence allows it.
* **No captures or firmware in git.** Raw captures belong in `captures/`, which git ignores. Only
  fixtures without serial numbers and firmware, read by a person, may go under
  `crates/*/tests/fixtures/`.
* **No personal data or machine paths.** No names, e-mail addresses, host names, serial numbers, home
  folders, keys or tokens. Use the XDG variables or relative paths.
* **Zero cost at rest.** No timers, no polling and no redraws while nothing changes. Meters are drawn
  only while their stream is open and the window is visible.
* **The service owns the devices.** The app, the tray, the command line tool and the MCP server are
  clients of `norse-voiced` over a local socket.
* **No vendor trademarks in names, icons or logos.** Describing text such as "for the RØDE PodMic USB"
  is fine.
* **Licence.** Contributions are GPL-3.0-or-later. Sign off your commits (`git commit -s`).

## Before you open a pull request

```sh
tools/check-hygiene.sh      # fails on home folders, e-mail addresses and capture files
git ls-files -z 'crates/*.rs' | xargs -0 rustfmt --edition 2024 --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace --bins
cargo test --workspace
```

What you need to build is in [docs/BUILDING.md](docs/BUILDING.md). The tests use simulated microphones
and never open a real one.

## Style

* One subject per pull request, small commits, messages in English.
* Error messages say what happened, why, and what the person can do next.
* A new feature needs tests, a passage in the user guide and, where it makes sense, an MCP tool.
* Codes such as `D17.31` in comments point at entries in the maintainers' own decision log. You do not
  need them to follow the code.
