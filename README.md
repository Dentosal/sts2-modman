# sts2-modman

A small mod manager for Slay the Spire 2, for a group of friends.

- `server/` is the server and its web UI. It keeps the current version of
  every mod.
- `client/` is the system tray client. It uploads the mods its computer hosts
  and downloads the ones it is subscribed to.

## Publishing client binaries

The server offers client executables for download on its web page, and running
clients update themselves from them. `build-clients.sh` builds those
executables on a Mac, for macOS (Apple Silicon and Intel) and Windows.

### One-time setup

You need Rust (via [rustup](https://rustup.rs)), the Xcode command line tools,
and [Homebrew](https://brew.sh). Then install the toolchain that links the
Windows build:

```sh
brew install mingw-w64
```

That is all. The script adds the Rust targets it needs
(`x86_64-apple-darwin`, `x86_64-pc-windows-gnu`) on its first run, and
`.cargo/config.toml` already tells cargo to link the Windows target with
MinGW.

### Building

```sh
./build-clients.sh
```

This writes five files to `builds/`:

| File | For |
|---|---|
| `modman-client-macos-aarch64` | macOS, Apple Silicon |
| `modman-client-macos-aarch64.app.zip` | the same, as an application |
| `modman-client-macos-x86_64` | macOS, Intel |
| `modman-client-macos-x86_64.app.zip` | the same, as an application |
| `modman-client-windows-x86_64.exe` | Windows, 64-bit |

The web page offers the macOS builds as the zipped `sts2-modman.app`, which
starts without a terminal window. Self-updates fetch the bare executable and
swap it in, inside the application or wherever it is. The two must be the
same executable, or a freshly installed client offers an update at once, so
always publish a platform's files together.

The application is signed by nobody, so macOS refuses to open a downloaded
copy until its quarantine flag is removed; the web page gives the command.

To write them somewhere else, pass the directory:

```sh
./build-clients.sh /srv/modman/builds
```

### Serving them

The server looks for client builds in `builds/`, relative to the directory it
is started from. Start it from the repository root and the script's output is
picked up as it is. For any other location, pass `--client-builds <dir>` or
set `MODMAN_CLIENT_BUILDS`.

The directory is read on every request, so there is nothing to restart. As
soon as a file is added or replaced:

- it appears under "Get the client" on the web page, and
- running clients on that platform show "Install client update" in their tray
  menu.

A client considers the hosted build an update whenever it is not identical to
the executable it is running. There are no version numbers, so run the script
only when you want everyone to be offered the new build.

If the server runs on another machine, copy the files there, keeping their
names:

```sh
scp builds/modman-client-* server.example.com:/srv/modman/builds/
```

### Platforms and file names

The server serves any file in the directory named
`modman-client-<os>-<arch>`, with `.exe` on Windows, where `<os>` and `<arch>`
are what Rust calls them (`std::env::consts::OS` and `ARCH`). To support
another platform, build the client for it and add the file under that name; to
have the script do it, add a line to the `builds` list at the top of
`build-clients.sh`.

If a file of the same name with `.app.zip` added is next to a build, the web
page's download button gives that instead.

## Deploying the server

The server runs at <https://sts2.dento.fi> as the systemd service `modman`,
behind nginx. The files in `deploy/` are the ones installed there:

| File | Installed as |
| --- | --- |
| `deploy/modman.service` | `/etc/systemd/system/modman.service` |
| `deploy/nginx-site` | `/etc/nginx/sites-available/modman` (certbot then adds HTTPS) |
| `deploy/modman-invite` | `/usr/local/bin/modman-invite` |
| `deploy/modman-admin` | `/usr/local/bin/modman-admin` |
| `deploy/modman-unadmin` | `/usr/local/bin/modman-unadmin` |

The binary is `/opt/modman/bin/modman-server`; the database
(`modman.sqlite3`), the mods (`mods/`, one zip each) and the client builds
(`builds/`) are in `/var/lib/modman`.

`deploy.sh` does not touch nginx. The installed site has certbot's additions,
so a change to `deploy/nginx-site` is copied into it by hand, followed by
`nginx -t && systemctl reload nginx`.

The machine is too small to compile on, so build a static binary on macOS
(one-time setup: `brew install filosottile/musl-cross/musl-cross` and
`rustup target add x86_64-unknown-linux-musl`):

```sh
./deploy/deploy.sh           # build and install the server and the commands, then restart it
./deploy/deploy.sh clients   # build and upload the client binaries
```

To invite someone, run `ssh root@sts2.dento.fi modman-invite USERNAME` and
send them the link it prints.

The web page shows only your own clients. Admins get an "Admin view"
checkbox that shows everyone's, and which computers host each mod and are up
to date with it. To make someone an admin, run
`ssh root@sts2.dento.fi modman-admin USERNAME`; `modman-unadmin USERNAME`
undoes it.
