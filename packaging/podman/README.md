# The release files

```sh
packaging/release.sh
```

makes every file of a release and checks the result. It needs Podman, about 10 GB of disk and network
the first time. Nothing is signed and nothing is uploaded.

| File | What it does |
|---|---|
| `Containerfile` | The build image: Ubuntu 20.04, so the programs run on old distributions too |
| `fetch.sh`, `pipewire.sh` | Used while the image is built: pinned sources, and the PipeWire to link against |
| `build.sh` | Starts the containers and takes the build lock. `NORSE_VOICE_CACHE` and `NORSE_VOICE_DIST` move the cache and the result |
| `in-container.sh` | Compiles, and makes the `.deb`, `.rpm`, Slackware and `.tar.xz` files |
| `arch-package.sh` | Makes the Arch packages from the same programs, in an Arch container |
| `check-release.sh` | The checks: names, checksums, versions, the oldest glibc, and nothing personal |
| `test-install.sh` | Installs, starts, upgrades and removes the packages in clean containers |

See [docs/PACKAGING.md](../../docs/PACKAGING.md).
