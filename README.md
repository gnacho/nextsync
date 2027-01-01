<div align="center">
  <img src="landing/assets/icon.svg" width="96" alt="NextSync icon">
  <h1>NextSync</h1>
  <p><strong>Your files, local.<br>Any server, in sync.</strong></p>
  <p>A GNOME desktop client that keeps a complete local mirror of your Nextcloud and OpenCloud accounts, driven by one small Rust binary that speaks to the server itself. No telemetry, no subscriptions, nothing else to install.</p>
  <p>
    <a href="https://nextsync.cloudless.club/?hl=en#features"><img src="https://img.shields.io/badge/See_all_features-1a5fb4?style=for-the-badge" alt="See all features on the website"></a>
    <a href="https://github.com/gnacho/nextsync/releases/latest"><img src="https://img.shields.io/badge/Download_latest-15161a?style=for-the-badge" alt="Download the latest release"></a>
  </p>
  <p>
    <a href="https://nextsync.cloudless.club/?hl=en">Website</a>
    ·
    <a href="https://github.com/gnacho/nextsync/releases">Releases</a>
    ·
    <a href="https://github.com/gnacho/nextsync/issues">Issues</a>
    ·
    <a href="CHANGELOG.md">Changelog</a>
  </p>
  <p>
    <a href="README.md">English</a>
    ·
    <a href="README.es.md">Español</a>
  </p>
  <p>
    <a href="https://github.com/gnacho/nextsync/actions/workflows/ci.yml"><img src="https://github.com/gnacho/nextsync/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
    <img src="https://img.shields.io/badge/version-0.44.24-blue?style=flat-square" alt="Version 0.44.24">
    <img src="https://img.shields.io/badge/license-GPL--3.0%2B-informational?style=flat-square" alt="GNU GPL v3 or later">
  </p>
</div>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="landing/assets/shots/main-en-dark.webp">
    <img src="landing/assets/shots/main-en-light.webp" width="820" alt="NextSync main window: accounts on the left, folder status rows with live sync progress on the right">
  </picture>
</p>

## What you get

- **Several accounts, several folders.** Every folder keeps its own remote path or OpenCloud space, its own state and its own triggers, and one account can point at Nextcloud or OpenCloud.
- **A sync engine of its own.** Written in Rust and running inside the app process, talking WebDAV to the server and keeping its own journal. Chunked uploads on Nextcloud, TUS on OpenCloud, and interrupted transfers resume where they stopped.
- **Change detection that stays quiet.** Local changes arrive through inotify with event coalescing, remote ones through `notify_push` or a polling interval, and a single queue per account merges them. A folder whose ETag did not change is skipped, and that ETag survives restarts.
- **Conflicts you settle in the app.** Keep the local copy, keep the remote one, per file or in bulk, without opening a terminal.
- **A deletion guard.** A mass local deletion stops before reaching the server and asks you first, grouped by top-level folder. The official command line clients do not ask in non-interactive mode.
- **A tray icon that tells the truth.** Synced, syncing, paused, offline or needs attention, with a menu to open the app, read the log or quit. Closing the window leaves everything running. The interface ships in English, Spanish, German, French, Italian, Portuguese (Brazil), Russian, Simplified Chinese, Japanese, Dutch, Polish, Czech and Swedish.
- **Failures back off instead of looping.** If the server stops answering, the account goes offline and NextSync keeps probing until it returns. Rejected credentials pause the automatic syncs for that account, and a locked keyring retries with a capped backoff.
- **Credentials in the keyring.** Login Flow v2 in the browser for Nextcloud, an app password for OpenCloud, secrets stored in the Secret Service. Nothing leaves your machine except sync traffic with your own server.

<div align="center">
  <p><strong>The full tour lives on the website</strong>: every feature in detail, real screenshots in both themes and both languages, and a side by side comparison with the official clients.</p>
  <p><a href="https://nextsync.cloudless.club/?hl=en#features">See all features</a> · <a href="https://nextsync.cloudless.club/?hl=en#compare">Compare with the official clients</a> · <a href="https://nextsync.cloudless.club/?hl=en#shots">Screenshots</a></p>
</div>

## Why it exists

NextSync started as [nextsync-py](https://github.com/gnacho/nextsync-py), a small Python and GTK app that wrapped the official Nextcloud command line engine in a proper desktop experience. It worked well enough to run every day, but everything paid the Python tax: an interpreter to ship, a startup to wait for, and dynamic typing that turned GObject lifetime mistakes into runtime surprises instead of compiler errors.

The rewrite in Rust happened for practical reasons. I wanted several accounts and several providers in a single app, one small binary, and a codebase where async callbacks and GObject lifetimes cannot bite at runtime. The wrapper philosophy carried over intact and the desktop layer was rebuilt along the way.

## Providers

| Provider | Engine | Sign in |
|---|---|---|
| Nextcloud | Native, in process | Login Flow v2 in your browser, or app password |
| OpenCloud | Native, in process | App password from the server web UI |

Both providers go through the same engine, so adding a provider means writing a small layer that plugs into it. The native engine is the only one: there is no per-folder switch and no external client to install. Server push notifications (`notify_push`) apply to Nextcloud, and accounts without push fall back to a polling interval.

## Install

### Arch, CachyOS and derivatives

Download the `.pkg.tar.zst` from the [latest release](https://github.com/gnacho/nextsync/releases/latest) and install it:

```bash
sudo pacman -U nextsync-<version>-1-x86_64.pkg.tar.zst
```

The package depends on `gtk4` and `libadwaita` and brings its own sync engine.

### Flatpak

Any distribution with Flatpak can install the bundle published with each release:

```bash
flatpak install --user nextsync-<version>-x86_64.flatpak
flatpak run io.github.gnacho.nextsync
```

The bundle carries its own GTK and libadwaita, so the distribution version does not matter. It is not on Flathub yet. The tray icon needs a StatusNotifier host, which on GNOME means an AppIndicator extension.

### From source

You need Rust (cargo) plus the GTK 4 and libadwaita development packages:

```bash
git clone https://github.com/gnacho/nextsync
cd nextsync
cargo build --release
```

The binary lands in `target/release/nextsync`. A `PKGBUILD` is included if you prefer to build the full package with `makepkg` on an Arch-like distribution.

## First run

1. Add an account: server address, then sign in with the browser (Nextcloud Login Flow v2) or an app password (OpenCloud).
2. Add folders: pick a local folder and where it maps on the server. For Nextcloud accounts the remote picker lists your existing folders, for OpenCloud you type the path.
3. If the local folder already had files or a previous synchronization, NextSync shows what is about to happen before it starts touching anything.
4. From there it syncs on changes, on schedule, and on server push events. Close the window, the tray keeps working.

## Limitations

NextSync keeps full local mirrors, and that choice has consequences:

- **No virtual file system.** Files are always downloaded in full. There is no online-only mode and no on-demand hydration.
- **No client-side end-to-end encryption.** If your server-side encrypted folders rely on the official client to decrypt, they will not sync here.
- **No bandwidth limits.** There is no upload or download cap, only the low impact option that lowers process priority.

## Deletions travel both ways

Sync mirrors deletions too. If a folder disappears locally, it disappears on the server, and the other way around. Keep an independent backup of anything important, and never point a second sync engine at the same local folder. The deletion review stops obvious disasters, but a review is not a backup.

## Files on disk

| What | Where |
|---|---|
| Configuration | `~/.config/nextsync/` |
| State, logs, avatars | `~/.local/state/nextsync/` |
| Credentials | GNOME Keyring (Secret Service) |

## Development

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The suite covers configuration, credentials, the scheduler, the sync engine, the push protocol, the deletion review, and the interface logic, with GTK smoke tests that tolerate headless environments. CI runs the same checks plus an i18n parity test that fails if a catalog is out of sync or an interface string lacks its translation, and a coverage job.

More in [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md) and the [CHANGELOG](CHANGELOG.md).

---

<p align="center"><sub>
Nextcloud is a registered trademark of Nextcloud GmbH. OpenCloud is a product of the Heinlein Group. NextSync is an independent, unofficial project and is not affiliated with, sponsored by, or endorsed by either company.
</sub></p>
