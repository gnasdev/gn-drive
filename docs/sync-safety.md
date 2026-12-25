# Sync safety defaults (Rust engine)

The Rust engine only. The Swift app is unchanged.

## What changes for existing flows and profiles

Nothing has to be edited. A value set on a profile still wins over a default.

| Case | Before | Now |
|---|---|---|
| Push or pull after a run that failed, was stopped, was killed, or logged errors | A file cut short on the target is newer than its source, so `--update` skips it forever and the run says "completed" | Both sides are listed once; files that are shorter on the target, were written there during that run (10 min of clock slack) **and** hold the start of the source file are sent again |
| Push or pull that finished cleanly | `--update` | The same, no extra listing |
| Copy or move with "update" or "ignore existing" | Same gap | Same repair |
| **Re-sync** after an unclean two-way run | Path 1 wins, so a file cut short there replaces the good copy | Cut files on path 1 are first sent again from path 2. The same after an unclean run with the two sides swapped, or an unclean push or copy to path 1. If that cannot be done, the re-sync is refused and nothing changes |
| **Pull after an unfinished push** (also a push or copy after an unfinished run the other way, or any of these after an unfinished two-way run) | A file cut short on the remote is newer than the local one and replaces it, and files the push never sent are deleted | The cut files are left out of the run, and the run only copies: it deletes nothing. The result lists what was kept and says which run finishes it. If the two sides cannot be compared, nothing runs |
| Two runs at once that share a folder, or where a folder of one is inside a folder of the other (two flows, a schedule and a manual run, the app and the command line) | Both ran: one could copy from a folder the other was still filling, or delete what the other had just written | A run waits while another run is writing a folder it reads or writes. Two runs that only read the same folder go on together. Stop works while it waits |
| **Push or pull from a source that is empty or missing** (a disk that is not connected leaves an empty folder) | An empty source emptied the target | Refused, nothing changes. The window asks and can run it once; on the command line it is `--allow-empty-source`. A schedule never confirms. Folders without files count as empty, and so does a source whose files are all left out by the filters. The delete limit still counts |
| A folder that is not chosen, is `/` (also through a link or an account of type "local"), or is not a whole path (`~`, `Documents`) | It could run on the whole disk, or on a folder that depends on where the app was started | Refused, in flows, profiles, boards and the command line |
| Source and target are the same folder, or one is inside the other, hidden by a link or an account name | rclone compares names only, so a push deleted the source itself | Refused |
| A schedule or a board edge with an unknown or empty action | Ran as a push | Refused. An empty action in a schedule means the direction of its profile |
| A board edge with its own settings (preview, excludes, delete limit) | Ignored | Used. An edge whose source was not filled, because the edge before it failed, is skipped |
| A filter file set on a profile | Saved but not used, so files it protects were deleted | Used |
| Delete limit on a two-way sync | rclone reads it as a percentage, so 60 was looser than no limit, and 200 failed | At most 50 (rclone's own default), as a percentage |
| **A file edited while an unfinished run was sending it** (push, pull, copy or move after it, or a re-sync) | The other copy can be newer: a push skips the edit and a pull or re-sync puts the other copy over it | Both are kept. The other copy is named `<file>.conflict-<date>-<time>` on both sides, the edit keeps the file's name on both, and the result names the copies. If that cannot be done, a pull or re-sync is refused |
| Two-way sync after an unclean run (two-way, push or pull between the same two sides), with "delete the losing copy" set | A file cut short on one side can win the conflict, and the complete copy is deleted | The losing copy is kept until a run is clean |
| Two-way sync | A lock left by a killed run blocks the flow until the file is deleted | `--recover --resilient --max-lock 2m`; a lock whose process is gone is removed and the run starts at once |
| Lost or stalled network | Can go on for hours (rclone nests its retries) until Stop | Stopped after 5 min with no bytes, checks, listings or deletes, with that reason. The next run of the same pair waits twice as long, up to 5 h 20 min, until one works |
| Timeouts | rclone's 1 min connect, 5 min idle | 30 s connect, 2 min idle |
| History error text | The whole rclone command and the start of its output | rclone's reason when it gave one |

## Limits

- Runs are held back by where a folder is: links, upper and lower case, and accounts that point to a local folder or to another account are followed. Two accounts that sign in to the same cloud storage under different names are not recognised as the same place. Only GN Drive's own runs are held back, not other programs.
- The source is looked at just before the run. Files that disappear after that (a disk unplugged during the run) are not covered by the check; rclone then stops with an error and deletes nothing, unless the delete timing is set to "before" or "during".
- A source that still holds **some** files is not empty: a half-empty folder is mirrored as it is. The delete limit is the protection for that.
- `/` on a cloud account means the whole account and is allowed. A flow from the Swift app whose cloud folder was never chosen looks the same.
- A source folder that was replaced by a link counts as removed: rclone does not follow links, so its copy on the target is deleted.
- The "regular expressions" switch for filters is saved but not used, as in the Swift app: patterns are always rclone's own.
- A file truncated **before** this version has no record and is not repaired. A `check` run finds it.
- The repair overwrites a target file only if what it holds is the start of the source file. The last 1 MiB is compared, so files up to that size are compared in full. The one edit it can undo is cutting off the end of a file on the target while the unclean run was going (or, if this app was killed, before the next run).
- Not repaired: local targets (rclone writes them under a temporary name) and, for push, pull, copy and move, profiles with `--immutable`. A server that leaves a cut file with other content than the start of the source is not repaired either; the log says how many such files were left alone.
- While an unfinished run the other way is on record, a push or pull in this direction copies without deleting, so a file really removed on the source stays until that other run completes cleanly (and that run may send it back). The record stays until then, also if the flow that made it is deleted or never run again: remove `<config>/unfinished/` to drop all records. With `--immutable` a push can never replace a cut file, so its record stays while the cut file is there: delete that file on the remote, then push.
- Swift 0.6.1 ignores these records and does not remove them, so they still work after going back to it and forward again. While Swift runs it has none of this protection: its pull after an interrupted push still puts the cut file over the complete one. Finish the interrupted run before going back.
- A file is held only if it is exactly the start of its counterpart. A deliberate cut at the end of a file therefore looks like a cut copy and is held. A cut copy of an **older** version of a file that was edited since is not recognised; a push or pull still skips it when the complete file is newer.
- "Edited while it was sending" means: saved on the source between the start and end of the unfinished runs, written on the target in that time too (10 min of clock slack), not older than the edit, and not the start of the saved file. The content is compared, so such a file is downloaded once. A real edit on the other side of a file that was **not** saved during the run still comes across as usual. A file that really was edited on both sides in that time is kept twice, which is what a two-way sync does with it.
- Not covered: `--immutable` profiles (nothing is replaced on the target, so the edit stays on the source), and a file whose edit keeps an old modification time, such as one restored or copied with its time preserved. **Such an edit can be lost**: GN Drive goes by time, so a push skips it and the next pull or re-sync puts the other copy over it, as it would without a broken run. Save the file once more so that it gets the current time, then push. The `.conflict-` copy is an ordinary file: delete it once you have looked at it.
- Every one-way run now keeps a record while it is not known to be clean, including runs into local folders. A local target is never repaired from it. The next run in the same direction that ends without an error clears it, also when that run had nothing left to send.
- Two-way sync has no repair pass: rclone's recovery handles interrupted runs. Local folders and other targets with `.partial` files never show a cut file. On a server that does (WebDAV), files cut short come back as a conflict with both copies kept. Before a **Re-sync**, every file that is shorter on path 1 is checked, whatever its time, size or age rules, and its whole content is compared (so a large cut file is downloaded once). Only a file that is exactly the start of the path 2 file is sent again, which also undoes a deliberate cut at its end; a shorter file with other content counts as an edit, and path 1 wins. When in doubt, use a normal two-way run first: it keeps both copies.
- A step that shows no progress for 5 minutes (rclone hashes a whole file before an S3 upload; a long server-side copy) is stopped the first time and gets through once the doubled wait is long enough. `GN_DRIVE_STALL_SECS` changes the limit.
- A small record per push or pull lives in `<config>/unfinished/` while a run is not known to be clean. It holds times or a count; its name is a hash. While files are sent again, a list of their names is there too.

## The window and the background service

Only one of them can own the engine. When the service holds it, the window offers **Stop service and open**: it unloads the launchd job, opens, and loads it again on quit. A run in progress in the service is cancelled. If the window crashes or is killed, a small helper process loads the service again at once. `gn-drive service start` now also works after `gn-drive service stop`.

## Password and locking

| Case | Now |
|---|---|
| `auth.json` damaged, unreadable, or without a usable password | The app refuses to start and changes nothing. A missing `auth.json` beside encrypted files does the same. A leftover `.enc` next to a live plaintext file, with no password set, is renamed to `.enc.orphan`, never deleted |
| Lock while a sync, flow, board or sign-in is going | Refused: "A sync is running. Stop it or wait for it to finish, then lock." Quitting still stops runs first |
| A lock that cannot encrypt or remove a plaintext file | Fails and stays unlocked |
| An unlock that fails partway | No plaintext is left, and the app is locked again |
| Locked, but a plaintext file is on disk (a kill or a failed quit) | `plaintextLeft` in `auth.status`; the unlock screen says so |
| Moving over from the Swift app | The master password is asked once. The keychain item Swift saved is never read, so macOS raises no dialog, and it does not matter whether macOS lets this app change it. The Swift app can still use its own item if it is run again |
| Going back to the Swift app | Each app forgets only the key it can. After locking here, a later run of the Swift app may unlock itself with its old saved key; after locking there, this app may do the same. To clear both, delete the `gn-drive` items in Keychain Access |
