# Packaging the Rust app

`task dist:app VERSION=0.7.0` writes `dist/rust/GNDrive.app`: the window
(`Contents/MacOS/GNDrive`), the `gn-drive` command line and `rclone`, with the
Swift app's bundle id (`com.gndrive.app`), so it replaces the Swift app in
`/Applications`. It is signed ad hoc. Nothing is published.

## CI and release

- `ci.yml`, job "Rust test and app bundle": always tests the engine and the
  command line. The window depends on the private `ns-gpui` repository; its
  tests and the bundle run only when the secret `NS_GPUI_DEPLOY_KEY` (a
  read-only deploy key on `ns-gpui`) exists. Without it the job warns.
- `release-rust.yml`: started by hand only, and creates a draft. Version tags
  still publish the Swift app.

## Updating

A released build looks at the latest GitHub release once after it opens and, if
that is newer, shows "Version x is out" in the status bar, linking to the
release page. The app does not replace itself: the bundle is swapped by hand.
`gn-drive self-update` updates the command line outside a bundle, as before.

After any update, ad-hoc signing makes macOS treat the app as a new program, so
the master password is asked once.

## When the owner switches

1. Quit the Swift app and stop its service (`gn-drive service stop`).
2. Replace `/Applications/GNDrive.app`. An installed service keeps its path,
   `Contents/MacOS/gn-drive`.
3. Open it and enter the master password.
