# Contributing

## Build

```bash
cargo build --release
```

The Arch package builds with `makepkg` against the included `PKGBUILD`.

## Tests and Gates

Every change must pass, in this order:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

All three run in CI; a red gate is not merged.

Run `cargo test` from inside the repository. `.cargo/config.toml` starts every
test binary through `tools/test-sandbox.sh`, which gives it a temporary HOME
and no session bus, so tests cannot touch your settings, state, trash or
keyring. A `runner` set for your target triple in your own cargo configuration
takes precedence and would bypass it.

The tests that open a window are skipped when there is no display, and a skipped
test still reports `ok`. CI runs them on a virtual one and sets
`NEXTSYNC_TEST_REQUIRE_DISPLAY`, which turns a missing display into a failure.
To do the same without windows on your desktop (needs Xvfb):

```bash
NEXTSYNC_TEST_REQUIRE_DISPLAY=1 GDK_BACKEND=x11 dbus-run-session -- xvfb-run -a cargo test
```

CI runs the tests as an unprivileged user. Root ignores permission bits, so a
test that forces an error with `chmod` only means something when it does not run
as root.

The keyring tests are ignored by default. They write to whatever Secret Service
answers on the session bus, so run them only in a disposable user account, VM or
container:

```bash
NEXTSYNC_TEST_KEYRING=1 cargo test --lib credentials -- --ignored
```

## Commits and Pull Requests

- Conventional commits (`feat:`, `fix:`, `refactor:`...), one logical change
  per commit, subject in imperative mood.
- PRs target `main` and merge as squash.
- Code, comments and commit messages are in English.

## Translations

The UI ships in 12 languages through the built-in catalogs generated from
`po/<lang>.po` (`po/LINGUAS` lists them) into `src/util/translations/` by
`tools/gen-translations.py`. Every new translatable string needs an entry
in every catalog; the coverage test fails the build otherwise. After
editing a `.po` file, regenerate its Rust table:

    python3 tools/gen-translations.py po/<lang>.po src/util/translations/<lang>.rs

CI checks that every generated table matches its `.po` file.

## Version Bumps

The version lives in `Cargo.toml`; a bump also touches `Cargo.lock`,
`PKGBUILD`, `version.json`, the README badges and
`data/io.github.gnacho.nextsync.metainfo.xml` (`<releases>`). Keep them in
sync in the same commit.

`flatpak/io.github.gnacho.nextsync.yml` points at the released tag. Update
its `url` and set `sha256` to the checksum of the new tarball, which the
`Flatpak bundle` workflow checks before building:

    curl -fsSL https://github.com/gnacho/nextsync/archive/refs/tags/vX.Y.Z.tar.gz | sha256sum
