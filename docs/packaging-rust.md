# Packaging the Rust app

`task dist:app VERSION=0.7.0` writes `dist/rust/GNDrive.app`: the window
(`Contents/MacOS/GNDrive`), the `gn-drive` command line and `rclone`, with the
Swift app's bundle id (`com.gndrive.app`), so it replaces the Swift app in
`/Applications`. It is signed ad hoc. Nothing is published.

## CI and release

- In a pull request, `ci.yml` runs the Swift job only when the Swift app or its
  build files change, and the Rust job only when the Rust code or its scripts
  change; documentation alone runs neither (`scripts/ci-changes.sh`). A push to
  `main` always runs both. A newer commit cancels the older run of a branch,
  never a run on `main`.
- `ci.yml`'s macOS jobs run on `macos-26-intel`, because the free arm64 machines
  often never take a job. Tests run natively (x86_64). The bundles are
  cross-built for arm64 with the official arm64 rclone (`scripts/ci-rclone.sh`)
  and their CPU is checked, but the arm64 binaries are not run there. The
  release workflows build on arm64.
- `ci.yml`, job "Rust test and app bundle": always tests the engine and the
  command line. The window depends on the private `ns-gpui` repository; its
  tests and the bundle run only when the secret `NS_GPUI_DEPLOY_KEY` (a
  read-only deploy key on `ns-gpui`) exists. Without it the job warns.
- `release-rust.yml`: started by hand only, for 0.7.0 and later. It creates a
  draft release with the command-line files and no app, so it needs no access
  to `ns-gpui`. It refuses a version that has a release, a draft or a tag.
- `release.yml`: the Swift app, for `v0.6.*` tags only.

## Adding the app to a release

On a Mac with Apple silicon that can read `ns-gpui`:

    scripts/release-app.sh v0.7.0             # build dist/release/GNDrive-0.7.0-macos.zip
    scripts/release-app.sh v0.7.0 --publish   # upload it to the draft and publish

The workflow stops if `docs/releases/<version>.md` is missing or empty.

## One command

    scripts/release.sh v0.7.1 --check        # only looks whether it could be released
    scripts/release.sh v0.7.1                # builds and publishes a pre-release

It takes the newest commit on `main`. It stops before doing anything unless the
release notes and the changelog entry exist, the version is new, every check on
that commit passed and this Mac can build the window. Then it starts
`release-rust.yml`, waits for it (at most 90 minutes) and runs
`release-app.sh --publish --prerelease`. If it breaks after the draft was made,
run the `release-app.sh` line it prints. Afterwards, set the date in
`CHANGELOG.md`.

## Pre-release first

    scripts/release-app.sh v0.7.0 --publish --prerelease
    scripts/release-app.sh v0.7.0 --promote   # later: the same files, now latest

Both apps and `gn-drive self-update` ask GitHub for the latest release, which
is never a pre-release, so nobody is told about it until it is promoted. Keep
the version number plain (`0.7.0`, no `-beta`): the scripts refuse a suffix and
the version comparison ignores it. A pre-release with a fault is followed by
0.7.1, or deleted together with its tag and made again.

It builds the commit the draft was made from, not the files in the checkout,
ships the `rclone` that is in the draft's command-line download, checks every
checksum on the draft, and never touches a published release.

It publishes only if the draft then holds exactly the three downloads and their
checksums. If it stops before that, the draft stays a draft and the command can
be run again. Publishing creates the tag, so `--publish` also refuses a commit
whose Swift `release.yml` would answer to it.

## Updating

A released build looks at the latest GitHub release once after it opens and, if
that is newer, shows "Version x is out" in the status bar, linking to the
release page. From 0.7.4, Apply update and `gn-drive self-update` inside the
bundle download `GNDrive-<version>-macos.zip`, check it and swap the whole
bundle; quit and reopen the app. Outside a bundle `gn-drive self-update`
replaces the command line only.

After any update, ad-hoc signing makes macOS treat the app as a new program, so
the master password is asked once.

## When the owner switches

1. Quit the Swift app and stop its service (`gn-drive service stop`).
2. Replace `/Applications/GNDrive.app`. An installed service keeps its path,
   `Contents/MacOS/gn-drive`.
3. Open it and enter the master password.
