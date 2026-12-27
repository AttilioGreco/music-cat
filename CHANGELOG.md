# Changelog

## Unreleased

## 0.3.0 - 2026-12-27

- The window reads its colours from `~/.config/music-cat/theme.json`, or from `~/.config/desktop-theme.json`, shared with other apps. Missing colours keep the built-in ones.

## 0.2.0 - 2026-12-22

- A Nix package, with modules for NixOS (`programs.music-cat`) and home-manager (`services.music-cat`). The programs from the other Linux packages do not start on NixOS.
- On Linux, `mcatd service install` uses a user service that the system already provides, such as one from NixOS or home-manager, instead of writing its own copy over it, and `uninstall` leaves such a service to the configuration that owns it.
- A song changed just after the search for identical copies is no longer hidden as an identical copy in "Other editions".

## 0.1.0 - 2026-12-22

First release, with packages for Linux, Windows and Macs with Apple Silicon.

- A window (`mcat-gui`), a background service (`mcatd`) and a command-line tool (`mcat`).
- Plays FLAC, MP3 and other common formats on the computer or on Sonos speakers.
- Works with MPD clients, and the window works with a real MPD server.
- Finds more local album covers by checking descriptive filenames, lone images, and scan folders, while preferring embedded art over these fallback matches.
- Downloads the front cover from Cover Art Archive into an album that the tag queue matched and that has no cover yet.
- Cover Art Archive downloads are paced apart from MusicBrainz, so a slow cover no longer delays "Fix tags" searches.
- Finds identical copies and extra editions of an album, with confirmation when trashing one group.
- One button in the window, or `mcat dupes --trash-all`, moves the extra copies of all duplicate groups to the desktop trash without prompting.
- "Fix tags" compares an album with MusicBrainz. It only shows the differences: it does not change files yet.
- Album lookup retries MusicBrainz rate limits, server errors, timeouts, and connection failures with cancellable backoff. The `[metadata]` backend defaults to MusicBrainz.
- The daemon processes persisted tag batches in the background. It journals strong, unambiguous matches, sends uncertain albums to review, and refreshes the tracks it writes.
- Local MPD clients can queue selected albums or the whole library, inspect batch progress and paged jobs, stop and resume batches, and retry jobs.
- `mcat tag --all` queues the whole library, `mcat tag --queue DIR...` the albums in some folders (albums already fixed are skipped unless you add `--force`), and `mcat jobs` follows the batches, lists jobs to review or failed, and stops, resumes or retries them.
- `mcat tag --undo-batch ID` undoes a whole queue batch after a preview and a confirmation, one album at a time. Songs changed after the batch wrote them stay as they are and are listed. The undo is a new batch that can be undone in turn; a batch still running must be stopped first.
- Undoing a batch also moves the covers it downloaded to the trash, listed in the preview, unless they changed since. A batch that only downloaded covers can be undone too.
- The window has a "Tag queue" page: progress of every batch, the album being fixed, stop, resume and undo. Albums, or the whole library, can be added to the queue from the album and Albums pages.
- When you check an album yourself, your MusicBrainz and Cover Art Archive requests go before the queue's, still at one request per second for each service.
- The "Other editions" tab no longer lists identical copies as editions; trashing an edition checks byte for byte any copy it did not show.
- The service starts at login. `mcat status` and the About box show which version is running.
