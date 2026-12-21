# Updates

Norse Voice can look for a new version on GitHub and install it with your system's own package
manager. This page says what happens, what is sent, and how it is kept safe.

## In the app

**Settings → Updates** shows the version you have.

* **Check for updates** asks GitHub now and shows the newest version with its release notes.
* **Download and install** fetches the package for your system, checks it, asks for your password
  and installs it. **Cancel** stops a download. Once the package manager runs it is left to finish.
* **Restart Norse Voice** restarts the background service, the tray and the window, so the new
  version is the one that runs. Until then the old one keeps running.

Installing and restarting are refused while a recording is open, also when it is paused. Stop the
recording first.

The first time you open the app it asks one question: should Voice look for new versions by itself,
at most once a day? Until you answer **Yes**, nothing is asked of the network except when you press
**Check for updates**. The switch is in **Settings → Updates** too. When a new version is found
there is a small dot on the **Settings** tab and one line in the tray menu. Nothing is downloaded or
installed by itself.

## What is sent

A check is one HTTPS request to `api.github.com` for the list of releases. It carries the program
name `norse-voice-update` and nothing else: not your version, your distribution, your microphones or
an identifier. GitHub sees your network address, as every website does. A download asks for three or
four files from the same release: the checksum list, its signature and the packages.

The answer to the question is `update_check` in `$XDG_CONFIG_HOME/norse-voice/app.toml`. The time
of the last check and the version it found are in `$XDG_STATE_HOME/norse-voice/updates.toml`. The
window, the tray and the assistant share them, so together they make one check a day at most. A
check that fails also counts. The tray sleeps until the next check is due.

## Which copies can update themselves

The app asks the package manager who owns the program that is running. The distribution's name is
not enough: a copy built from source on Fedora is not the Fedora package.

| Installed as | What the app does |
|---|---|
| `.deb` (Ubuntu, Debian, Mint …) | installs with `apt-get` |
| `.rpm` (Fedora; openSUSE) | installs with `dnf`, or `zypper` on openSUSE |
| Arch package (Arch, CachyOS …) | installs with `pacman` |
| Slackware package (`_nv`) | installs with `upgradepkg` |
| Slackware package from the SlackBuild, the `.tar.xz`, built from source | shows the release's address |
| Systems with a read-only `/usr` (Fedora Silverblue and others) | shows the release's address |

When `norse-voice-enhance` is installed it is updated in the same step, so the two always have the
same version.

## How it is kept safe

Every release has a file `SHA256SUMS` with the checksum of every package, and `SHA256SUMS.sig`, a
signature (Ed25519) made with Norse Software's release key. The public half of the key is built into
Norse Voice. A package is installed only when the signature is right, the list names exactly that
file, and the file has that checksum. The file name holds the program's name and version, so an old
package or another program signed with the same key cannot be passed off as the new version.

The app checks this after downloading, without any special rights. Then it starts
`norse-voice-update-helper` through `pkexec`, which shows your system's own password dialog. The
helper runs as root, and does not trust the app:

* It takes no arguments and never opens a file the app names. The files come to it as bytes, and it
  writes them to `/run/norse-voice-update`, which only root can enter.
* It checks the signature, the names, the checksums and that the version is newer than the installed
  one again, on its own copies and with its own key.
* It finds out itself which package manager to use, and runs one fixed command. There is no shell and
  nothing in the command comes from the app.
* The password is asked for every time and is not remembered (`auth_admin` in the polkit policy
  `no.norsesoftware.norse-voice.update`).

So the most a program that tricks you into typing your password there can get is a newer Norse Voice,
signed by Norse Software.

An assistant (MCP) can see whether there is a new version. It cannot install it or change the
setting.

## Command line

```
norse-voice-ctl update check      # is there a newer version?
norse-voice-ctl update install    # download, check, ask for the password, install
```

Both take `--json`. They work without the background service. After an install, restart the programs
with `systemctl --user restart norse-voiced norse-voice-tray` and open the app again.

## Checking a download yourself

Download the package, `SHA256SUMS` and `SHA256SUMS.sig` from the release page. Checksum:

```
sha256sum --check --ignore-missing SHA256SUMS
```

The signature file is one line of text: `sig`, the key's name and the Ed25519 signature of
`SHA256SUMS` in base64. The public key is in [`crates/nv-update/release-keys.txt`](../crates/nv-update/release-keys.txt).

## When it does not work

* **"Couldn't reach GitHub"**: no connection, or a firewall. Nothing was changed.
* **"GitHub has had too many requests from this network"**: GitHub allows 60 requests an hour from
  one address without an account. Wait an hour.
* **"The new version has no package for this system"**: the release lacks your package format.
  The release page may have another one.
* **"not signed by Norse Software"** or **"not the one that was published"**: the files are not
  what was released. Nothing was installed. If it happens again, please report it
  (see [SECURITY.md](../SECURITY.md)).
* **"could not show its password dialog"**: `pkexec` or a polkit agent is missing. Small window
  managers need an agent such as `hyprpolkitagent` or `lxqt-policykit`.
* **"The package manager could not install the new version"**: its own message is shown below. Often
  another program is using the package manager; try again when it is done.

## Where the code comes from

The version order, release lookup, signature check and download in `crates/nv-update` are adapted
from the updater of another Norse Software program, under the MIT licence. See
[`crates/nv-update/ORIGIN.md`](../crates/nv-update/ORIGIN.md).
