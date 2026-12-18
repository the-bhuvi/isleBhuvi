# Isle Bhuvi

Isle Bhuvi is a separate GNOME extension build of Isle with Google Calendar and Google Tasks integration. It uses UUID `isle-bhuvi@bhuvi.dev`, its own GSettings schema, D-Bus names, daemon and helper executables, and the `isle-bhuvi` data/cache directories. All its registered GTypes use the `IsleBhuvi` prefix so they coexist in the same GNOME Shell process as original Isle.

The original Isle UUID, daemon, settings, data, and keyring entries are not used or modified. The shared `isle-whisper` source is built as the distinct `isle-bhuvi-whisper` executable; its model directory is isolated by the daemon's `XDG_DATA_HOME`.

## Install

Extract the matching `isle-bhuvi-<version>-<architecture>-linux.tar.gz`, enter its directory, and run:

```sh
tar -xzf isle-bhuvi-<version>-<architecture>-linux.tar.gz
cd isle-bhuvi-<version>-<architecture>-linux
./install.sh
```

Run as your regular user, not with `sudo`. The installer places the daemon and helpers in `~/.local/bin`, installs a user systemd/D-Bus service and the GNOME extension, then enables Isle Bhuvi. Installing the `.shell-extension.zip` alone installs only the GNOME Shell frontend; use the full archive for the matching daemon.

If the package reports that the speech helper is missing, its Rust daemon and extension still work, but speech recognition is unavailable. Rebuild on a system with CMake and a C++ compiler, then rerun the package script.

## Share with a friend

Send the friend the full `isle-bhuvi-<version>-<architecture>-linux.tar.gz` archive from `dist/` (for example `dist/isle-bhuvi-1.8.3-x86_64-linux.tar.gz`). They extract it and run `./install.sh` as their regular user:

```sh
tar -xzf isle-bhuvi-1.8.3-x86_64-linux.tar.gz
cd isle-bhuvi-1.8.3-x86_64-linux
./install.sh
```

The archive is self-contained with the Isle Bhuvi daemon, GNOME extension, shelf helper and (when built on a machine with CMake and a C++ compiler) the `isle-bhuvi-whisper` speech helper. It does not contain the speech model or any Google credentials. After installing, your friend should run `~/.local/bin/isle-bhuvi-setup-voice` to download a speech model and connect their own Google account in Isle Bhuvi’s preferences. The `.shell-extension.zip` alone is only the GNOME Shell frontend; share the tarball unless the friend already has the matching daemon. If the archive was built on a different distribution or architecture, rebuild it from source on a matching machine with `./scripts/package-isle-bhuvi.sh`. If the island does not appear right after installation, log out and back in once so GNOME Shell loads the new extension.

## Run both extensions independently

```sh
gnome-extensions enable isle@zickrian.github.io
gnome-extensions enable isle-bhuvi@bhuvi.dev
```

Disable either without affecting the other:

```sh
gnome-extensions disable isle-bhuvi@bhuvi.dev
gnome-extensions disable isle@zickrian.github.io
```

The names and data roots are independent:

| Component | Original Isle | Isle Bhuvi |
|---|---|---|
| Extension UUID | `isle@zickrian.github.io` | `isle-bhuvi@bhuvi.dev` |
| Settings schema | `org.gnome.shell.extensions.isle` | `dev.bhuvi.isle-bhuvi` |
| Daemon/service | `isled` / `isled.service` | `isled-bhuvi` / `isled-bhuvi.service` |
| D-Bus daemon | `io.github.zickrian.isle.Daemon` | `dev.bhuvi.IsleBhuvi.Daemon` |
| User data/cache | `isle` | `isle-bhuvi` |
| Google Secret Service attribute | `isle-google` | `isle-bhuvi-google` |

On Codex versions older than 0.124, its single `notify` setting can point to only one daemon. Isle Bhuvi will not overwrite an existing Isle `notify`; newer Codex hook installations can coexist.

## Update

Download and extract a newer Isle Bhuvi archive, then run its `./install.sh` again. It replaces only Isle Bhuvi's binaries, service files and extension package, preserving its settings, data, cache and credentials. Log out and back in before enabling the updated extension if its modules were already loaded in the current GNOME Shell session; GJS keeps imported modules cached for that session.

## Uninstall

Run the package's `./uninstall.sh`. It disables and removes only Isle Bhuvi's extension, service files and executables. It intentionally retains `~/.local/share/isle-bhuvi`, its cache, settings, and keyring credentials. Disconnect Google from Isle Bhuvi settings before uninstalling if you want to revoke credentials. Remove Isle Bhuvi's retained files later by deleting only its `isle-bhuvi` data/cache directories and resetting only the `dev.bhuvi.isle-bhuvi` dconf path.

The installer and uninstaller do not stop `isled`, alter the original extension's enabled state, remove original settings, or delete original data.

## Build

From the Isle source checkout:

```sh
./scripts/package-isle-bhuvi.sh
```

The script creates a standard GNOME extension ZIP and a user-installable tarball under `dist/`. Building the daemon and shelf helper requires Rust and GTK 4 development files. The optional voice helper additionally needs CMake, a C++ compiler, and optionally Vulkan headers plus `glslc` for GPU support.
