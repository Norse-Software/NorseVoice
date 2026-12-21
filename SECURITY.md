# Security

## How Norse Voice is exposed

* **Three uses of the network, each only after you press a button or say yes.** The background
  service, the audio and your recordings never use it.
  * *A model you choose* (speech or Enhance) is fetched over HTTPS after you confirm size, licence
    and address, by a short-lived process that may only use port 443, and checked against a built-in
    checksum.
  * *The update check* asks GitHub's Releases API for the newest version when you press **Check for
    updates**, and at most once a day if you said yes to that. It sends nothing about you or the
    computer; GitHub sees your network address.
  * *An update* is downloaded when you press **Download and install**.
* **Updates are signed.** A package is installed only with a valid Ed25519 signature by the release
  key that is built into the program. The part that runs as root, `norse-voice-update-helper`, is
  started through polkit with an administrator's password every time. It takes no arguments and no
  file names, checks everything again on its own copies, refuses older versions and runs one fixed
  package manager command. How it works: [docs/UPDATES.md](docs/UPDATES.md).
* The service `norse-voiced` listens on a Unix socket, `$XDG_RUNTIME_DIR/norse-voice/daemon.sock`,
  in a folder with mode 0700 (the socket itself is 0600). Only the logged-in user can connect. The
  service runs as that user, with no root and no extra privileges (`NoNewPrivileges=true` in the
  systemd unit).
* The app, tray, command line tool and MCP server are clients of that socket. The MCP server talks
  over stdin and stdout only; an assistant can see that an update exists but cannot install it.
* The udev rule gives the logged-in user access (`uaccess`) to the exact USB ids of supported
  microphones. It never covers a whole vendor and never the bootloader id.
* Dangerous commands (save to flash, factory reset, bootloader, firmware, service, test mode) are
  blocked in the transport layer, and writes are only allowed for parameters we have verified.

## Reporting a problem

Please use GitHub's private vulnerability reporting ("Security" tab, "Report a vulnerability") on
the project repository. If that is not available, open an issue that says only that you have a
security problem, without details, and we will arrange a private channel.

Please include the version (`norse-voiced --version`), your distribution, and steps to reproduce.
Do not attach USB captures; they can contain serial numbers.

This is a small project run in spare time, so replies may take a while. Only the latest release is
supported.
