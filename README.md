# Orbis

![PS4 package tools for desktop and command line](assets/readme-hero.svg)

Orbis opens PlayStation 4 PKG files on Windows, macOS, and Linux. Use the desktop
app or the `orbis` command to inspect and extract a package, install a full-file
update for shadPS4, or export the base game and its update as a single folder.

**[Download Orbis](https://github.com/Antti/orbis/releases/latest)** ·
[Desktop guide](orbis-desktop/README.md) · [CLI reference](orbis-cli/README.md)

Choose the `orbis-desktop` archive for your platform, unpack it, and open
`Orbis.exe` (Windows), `Orbis.app` (macOS), or `Orbis` (Linux). For the command
line, choose an `orbis-cli` download. [Platform instructions and checksums](RELEASE.md#installing-packages)

The desktop game-folder view and the option to combine `--resume` with
`--dry-run` in `orbis export` require Orbis 0.6.0 or later.

## Extract a package

Drop a PS4 PKG onto the window. Check the title and version, choose a destination
and folder name, then click **Extract files**. To continue an interrupted
extraction, select the same output and turn on **Resume an unfinished extraction**.

In source builds, open **Browse contents…**, right-click a file or folder, and
choose **Extract to…**. For several items, check their boxes and click
**Extract selected…**. Both options preserve the package’s folder structure.

After a complete base-game extraction, **Open game folder in Orbis** shows the
installed version and lets you add an update.

<img src="assets/screenshots/package.png" width="640" alt="PS4Load package summary with Browse contents beside the title and Games/LOAD00044 selected for full extraction">

To try the package shown above, download [PS4Load](https://github.com/bucanero/ps4load/releases/tag/v0.5.0).
For your own game, use its title ID in place of `CUSA00000` in the CLI examples.

The examples assume `orbis` is on your `PATH`. In PowerShell, you can run the
downloaded CLI from its extracted folder, for example `.\orbis.exe info game.pkg`.

```sh
orbis info game.pkg
orbis list game.pkg
orbis extract game.pkg --output Games/CUSA00000
```

Orbis can read PS4 fake packages (FPKG). If an entry needs a key Orbis lacks,
it reports the omission and marks the extraction incomplete. A known package
passcode can unlock additional metadata. To check readability and stored hashes
without extracting files, run `orbis verify game.pkg --integrity`.
[Package keys and passcodes](orbis-cli/README.md#encryption-support)

## Install an update for shadPS4

Close the emulator. In a source build, drop the extracted base game folder onto
Orbis, click **Install update…**, and choose the update PKG. Orbis checks it
against that game. Review the installed and update versions, destination, and
space estimate, then click **Install update**.

In v0.6.0, open the update PKG first, select the extracted base folder containing
`sce_sys`, and click **Check update** to see the same preview.

```sh
orbis install update.pkg --base Games/CUSA00000 --dry-run
orbis install update.pkg --base Games/CUSA00000
orbis status --base Games/CUSA00000
```

The patch goes into `Games/CUSA00000-UPDATE` beside the original game. Use a
newer full-file update with matching title and content IDs. Orbis cannot apply
binary delta patches.

Drop the base game folder onto the window to see the active version. Orbis keeps
one rollback point. In this sample, **Restore base 01.00…** undoes update 01.12.
The CLI equivalent is `orbis rollback --base Games/CUSA00000`.

<img src="assets/screenshots/game-folder.png" width="640" alt="Game folder for CUSA00000 with update 01.12 active and actions to install an update or restore base 01.00">

To update the base folder in place, select **Merge into game folder** or pass
`--merge` to `orbis install`. Keep the adjacent `.CUSA00000.orbis-install`
folder. It holds the originals you need to restore the base before the next
update. [Merge and recovery](orbis-cli/README.md#merge-into-the-game-folder)

## Export a single game folder

Choose **Export game…** and select the extracted base, or click **Export this
game…** in the game-folder view. Pick a destination outside the game and click
**Check export**. **Export and verify** copies the base and its separate update
to one folder. When a file exists in both, the export uses the updated version.
If you merged in place, restore the base and install the update separately first.

```sh
orbis export --base Games/CUSA00000 --output ./merged-game --resume
orbis verify-dir ./merged-game
```

Use `--resume` from the first run. If the copy is interrupted, repeat the command
to check completed files and copy what's missing. Add `--dry-run` to see how much
is left to copy. After copying or moving an export to another drive, drop the
destination folder onto a source build of Orbis and click **Verify files**.
Orbis checks the copy against its SHA-256 manifest and lists any file differences.
In v0.6.0, run `orbis verify-dir .` from the copied folder.
[Export destinations, space requirements, and exFAT](orbis-cli/README.md#export-a-merged-game)

## Build from source

From the repository root, run the desktop app or install the CLI with Cargo.

```sh
cargo run -p orbis-desktop --locked
cargo install --path orbis-cli --locked
```

The Rust libraries are [orbis-pkg](orbis-pkg/) for PKG archives,
[orbis-pfs](orbis-pfs/) for PFS images, and [orbis-integrity](orbis-integrity/)
for shared integrity checks. [Build requirements](orbis-desktop/README.md#build-and-run) · [Testing](TESTING.md)

## Credits and license

[videobitva](https://github.com/videobitva/orbis) wrote the original Rust
libraries and CLI. [Andrii Dmytrenko](https://github.com/Antti) maintains this
fork. The original project used [shadPS4](https://github.com/shadps4-emu/shadPS4)
and [Obliteration](https://github.com/obhq/obliteration) as format references,
checked extraction results against [shadPKG](https://github.com/seregonwar/ShadPKG),
and drew on the format documentation at [PSDevWiki](https://www.psdevwiki.com/).

Orbis is available under either the [MIT](LICENSE-MIT) or
[Apache 2.0](LICENSE-APACHE) license.
