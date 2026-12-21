# Packaging

One folder per distribution. Each has a recipe and a short text on how to build there yourself.

| You use | Folder |
|---|---|
| Debian | [debian](debian/README.md) |
| Ubuntu, Linux Mint, Pop!_OS | [ubuntu](ubuntu/README.md) |
| Fedora, RHEL, AlmaLinux, Rocky Linux | [fedora](fedora/README.md) |
| openSUSE | [opensuse](opensuse/README.md) |
| Arch Linux and relatives | [arch](arch/README.md) |
| Slackware | [slackware](slackware/README.md) |
| Something else | [tarball](tarball/README.md) |

The files of a release come from [podman](podman/README.md): `packaging/release.sh` makes all of them
with one command.

The rest is shared. `stage.sh` decides where every installed file goes, for all formats. `files/` has
the desktop files, icons, the udev rule and the systemd user services. `version.sh` turns the version in
`Cargo.toml` into the form each format wants. `cargo-build.sh` is the build itself.

See [docs/BUILDING.md](../docs/BUILDING.md) for building and [docs/PACKAGING.md](../docs/PACKAGING.md)
for how the packages are put together.
