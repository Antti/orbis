# Orbis desktop

A desktop app for opening and verifying PlayStation 4 PKGs, extracting files,
installing supported full-file updates, and exporting merged games. Updates can
stay separate for shadPS4 or be merged into a game folder. It calls the same Rust libraries
as the CLI; no command-line executable or subprocess is needed for package work.

## Open the app

Use an **orbis-desktop** archive from v0.4.0 or later.
Extract the archive, then open `Orbis.exe` on Windows, `Orbis.app` on macOS, or
`Orbis` on Linux. On macOS, move the app to Applications first.
The separate **orbis-cli** downloads provide the `orbis` command-line tool.
Keep the desktop and CLI in separate folders on Windows, where `Orbis.exe` and
`orbis.exe` are the same filename.
Older `orbis-pkg-util` downloads are also command-line tools.

Click **Open PKG**, or drop one PKG onto the window. The compact summary shows
artwork, title, title ID, package type, application version, PKG size, and minimum
system version when available. **Package details** expands the content ID,
package version, region inferred from the ID, and source path. These are package
metadata, not a compatibility or integrity check. Missing metadata keys are
flagged before extraction. macOS installer `.pkg` files cannot be read by Orbis.

- **Extract files:** choose a destination and a new folder name, then extract.
  Existing files are never replaced. To continue interrupted work, select the
  same destination and folder name and enable **Resume**. Matching files are
  checked before reuse; conflicting files remain untouched. After a complete
  base-game extraction, **Open game folder in Orbis** opens its status (added after v0.6.0).
- **Browse contents…** (added after v0.6.0) lists paths and file sizes on demand.
  Search for a name such as `param.sfo`, select files or a folder, then click
  **Extract selected…** and choose a destination. Files keep their paths within
  the package. Selecting a folder includes all its contents, even when a search
  hides some of them. Matching destination files are reused and conflicts are
  preserved. If one source is unreadable, you can still browse and extract
  files from the other. If the same path occurs in both sources,
  choose **Package metadata** or **Game filesystem** to extract the copy you want.
  Switching sources clears the selection. If you replace the PKG, use **Open
  PKG…** to inspect the new file before browsing it.

  Drag a file or folder by its name into Finder, File Explorer, or a Linux file
  manager on Wayland or X11. Orbis extracts that item directly into the
  destination. A folder includes all its descendants. Dragging uses one row at a time. Use **Extract selected…** for
  multiple checked paths or to keep their package-relative paths. On Windows,
  Orbis uses temporary space for the dragged item while Explorer copies it.
  Linux file managers receive a local file URI. Orbis keeps that copy in
  `$XDG_CACHE_HOME/orbis/drag` (normally `~/.cache/orbis/drag`) and removes
  copies older than seven days on the next drag.

  <img src="../assets/screenshots/drag-to-file-manager.png" width="880" alt="Orbis shows the fonts folder and its font file. Thunar shows the folder and file extracted in two consecutive drops.">

  Use **Close PKG** when you finish with the package. This releases the file
  so you can eject its drive, including while an extracted game folder is open.

  <img src="../assets/screenshots/package-contents.png" width="640" alt="PS4Load paths matching assets. Selecting the fonts folder includes its 159.9 KiB font and enables Extract selected.">

- **Install update…** in the game-folder view (added after v0.6.0) opens a PKG
  picker and checks the selected update against the open game. If the PKG is for
  a different game or uses an unsupported update format, click **Choose another
  PKG…** or drop a replacement onto the window. Orbis keeps the game folder and
  your choice of separate or merged installation. If Orbis needs a passcode to
  read update metadata, enter it and click **Validate passcode**. You can also
  open an update PKG, choose the extracted base folder containing `sce_sys`, and
  click **Check update**.

  Review the versions, destination, file changes, and space estimate. Close the
  emulator before confirming. With **Keep update separate** selected, **Install
  update** writes to the sibling `-UPDATE` folder. **Merge into game folder**
  backs up the originals beside the game and replaces files in place when you
  click **Merge update**.

  <img src="../assets/screenshots/update.png" width="640" alt="Sample update PKG for CUSA00000 with Keep update separate selected and Check update ready">

- **Open game folder…** Choose the extracted base or drop its folder onto the
  window. Orbis shows the base and active versions, how the update is installed,
  the available rollback target, and any installation issues. Checking managed
  files can take time. **Refresh** repeats the check after changes on disk.
  For a base game or separate update, **Export this game…** opens the export
  form with that base selected. To roll back a managed separate update, choose
  **Restore base** or **Restore previous update**, review the versions, close
  the emulator, and confirm. This uses the single rollback point. Choose **Done**
  to see the active version. For a merged update, **Restore base** restores
  replaced originals and removes update-only files. An interrupted merge offers
  **Recover base**. Restoring or recovering a game works without the PKG.
- **Verify files** (added after v0.6.0) checks an existing Orbis export. Drop the
  copied folder onto the window or use **Open game folder…**. Orbis reads
  `.orbis-export.json` to show the exported game version. Click **Verify files**
  to check the copy. The result shows the file count and paths that are missing,
  changed, unexpected, or of the wrong type. An unfinished export is labeled
  **Incomplete** even if all its current files match. If you switch drives or
  replace the inventory in the same folder, click **Refresh** on the exported
  game screen to select the new copy. Resuming the same export works in place.
  For a base-only export, **Installation status…** shows its active separate
  update and rollback options. You can still check status and roll back if the
  export manifest is damaged. **Back** returns to export verification.
- **Cancel:** stops cooperatively between work chunks. Completed extraction files
  remain. Closing during work offers to cancel and waits for cleanup before exit.
- **Show in folder:** opens the output directory after extraction or installation.

## Verification, passcodes, and export (v0.5.0)

**Verify package** offers full integrity and readability checks or quicker
metadata-only checks. Full verification checks stored SHA-256 values, supported
PFS HMACs, and file readability/decompression. Metadata-only excludes game data.
Results distinguish passed, incomplete, failed, and cancelled operations; missing
hashes or skipped entries are incomplete, not passed. Verification reads the PKG
without extracting it and supports Cancel.

**Save verification report** saves a JSON summary with counts, unavailable-check
reasons, skipped entries, scope, time, and any error. It uses
`report_type: "orbis-desktop-verification-summary"` and `schema_version: 1`.
Individual block checks are not retained; use the CLI for the streamed full
check report. Choose a new filename to preserve existing files. On macOS
exFAT, the report can be visible while Orbis copies it into place.
Stored-data consistency does not establish publisher authenticity.

Expand **Package passcode** to enter a known 32-character printable ASCII
passcode, then select **Validate passcode**. All seven entry-key digests must
match before the passcode is accepted. Package details refresh to show unlocked
metadata; extraction, update installation, and verification use the validated
passcode. A rejected replacement keeps the previous validated passcode. The
value remains only in memory for the open package, is excluded from reports,
and is cleared when another package opens or **Clear passcode** is selected.
Validation and clearing also discard the input field's undo history.
This does not decrypt arbitrary retail filesystems.

**Export game…** works without opening a PKG. Choose the original extracted base,
the destination parent, and an output folder name. Orbis includes its managed
separate update automatically; with none installed, it exports the base alone.
Restore an in-place merge before exporting. For a new destination, **Check
export** compares the free-space reserve with available space before hashing
game files. If the drive is short on space, Orbis shows how much more it needs.
**Choose another drive…** keeps the output folder name and rechecks the new destination.

Resume is enabled by default. It checks source hashes, the existing export
manifest, and completed files before reusing them; conflicting files remain
untouched. The preview shows how many files can be reused, how much data remains
to copy, and the space reserve for missing files, including filesystem
overhead. **Export and verify** rechecks the source paths, versions, and hashes
under the install lock before copying. If they have changed, check the export
again. Orbis verifies the copied files before reporting success. Source builds
show file differences in the same results view as **Verify files**.
Replacing the destination or rewriting its manifest makes verification fail.
Keep the emulator stopped and source files unchanged. A cancelled resumable copy retains completed files;
repeat the same selection to continue. If verification is cancelled after the
copy finishes, the export remains available, but should be resumed and verified
before use. Original game files and the installed update remain unchanged.

Keep the input PKG unchanged while Orbis is working. Missing decryption keys or
skipped entries produce an **incomplete** result, even if other files extracted
successfully. Binary delta updates and mismatched/downgrade updates are refused.
Merge accepts an original base with no separate update. Restore it before
applying another update; this avoids guessing what files omitted from a later
patch mean. Keep the adjacent `.<game>.orbis-install` directory with your game:
it contains the originals needed for restoration. Merge requires filesystem
support for exclusive renames; macOS exFAT users should use separate updates and
**Export game…** instead. The update preview estimates patch staging space and reports the
size of retained originals; it does not reserve space.

Recovery for interrupted separate updates and streamed
per-check verification reports remain in the [CLI](../orbis-cli/README.md).

The app accepts one package path as its first argument. Windows **Open with** can
use `Orbis.exe`; Linux launchers can pass a file path to `Orbis`. The app does not change
default file associations. On macOS, use the app's picker or drag and drop;
Finder document-open events are not supported in this version.

## Build and run

Requires Rust 1.95 or later, a graphical session, and an OpenGL-capable driver.
Linux file dialogs use an XDG desktop portal backend (for example
`xdg-desktop-portal-gtk` or the desktop's KDE/GNOME backend). Linux builds also
need the development packages `libxkbcommon-dev`, `libwayland-dev`, `libx11-dev`, and `libxcb1-dev` on Debian/Ubuntu.

```sh
cargo run -p orbis-desktop --locked
cargo run -p orbis-desktop --locked -- /path/to/game.pkg
cargo build -p orbis-desktop --release --locked
```

The GUI is a separate workspace member. Plain `cargo build` still builds only
the libraries and CLI; their dependencies and runtime requirements remain separate.
GUI builds use [eframe/egui](https://docs.rs/eframe/0.37.0/eframe/) and
[rfd native file dialogs](https://docs.rs/rfd/0.17.2/rfd/).
The bundled [Inter font](https://github.com/google/fonts/tree/main/ofl/inter)
uses the [SIL Open Font License](assets/fonts/OFL.txt); release apps include it.

Build a double-clickable macOS app archive locally:

The packaging script requires Python 3.11 or later.

```sh
# Use x86_64-apple-darwin on an Intel Mac.
python3 scripts/release/package-desktop.py 0.6.0 aarch64-apple-darwin \
  target/release/orbis-desktop dist
```

The packager also supports Windows x86-64 and Linux x86-64/ARM64. Linux desktop
archives use GNU libc (Ubuntu 22.04+ for x86-64, Ubuntu 24.04+ for ARM64), unlike
the static CLI packages. Release assets use the CLI's release version; the
desktop crate has its own development version. See [release automation](../RELEASE.md).

## Development checks

```sh
cargo test -p orbis-desktop --locked
cargo clippy -p orbis-desktop --all-targets --locked -- -D warnings
python3 -m unittest discover -s scripts/release -p 'test_*.py'
```

Synthetic packages exercise the real parser/extractor/installer without a
display. Before release, also launch on each supported platform and check native
dialogs, drag and drop, extraction, cancellation, close-during-work, update
preview/install, merge/restore/recovery, passcode validation/clearing, verification
and report saving, export/resume/verification, and opening the output folder. Use a real package and an
original base/update pair for compatibility testing.
