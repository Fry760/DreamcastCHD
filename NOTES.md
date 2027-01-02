# DreamcastCHD Technical Notes & Build Architecture

## 1. How Dreamcast .CDI Layouts Are Handled
1. **Audio/Data (.cdi with `taudio01.wav` + `tdata02.iso` / `.bin`):**
   - Extracted via `cdirip` without `-bin`.
   - Generates a standard 2-track `fixed.cue` (`WAVE / AUDIO` + `BINARY / MODE1/2048` or `MODE2/2352`) and compresses via `chdman createcd`.
2. **Data/Data Type A (`tdata01.iso` + `tdata02.iso`, where `tdata01.iso` references `1ST_READ.BIN`):**
   - Stitches `tdata01.iso` + `gap_sectors * 2048` zero bytes + `tdata02.iso` into `merged.iso`.
   - Copies `IP.BIN` (first 32,768 bytes of `tdata02.iso`) to `LBA 0` (`0x0000..0x8000`) of `merged.iso`.
   - Compresses via a 1-track `MODE1/2048` `fixed.cue`.
3. **Data/Data Type B (`tdata01.iso` is dummy padding; `IP.BIN` and all game files live in `tdata02.iso`):**
   - Rebases ISO9660 directory record LBAs (`>= track2_lba`) down by `track2_lba` in place.
   - Checks `1ST_READ.BIN` / `0WINCEOS.BIN` for unscrambled signatures (`KATANA`, `SEGA`, `CRI `); if scrambled, descrambles in place for `LBA 0` execution.
   - Applies Dreamcast `binhack` patching in place (`track2_lba + 150` FAD -> `150`, and `track2_lba` -> `0`).
   - Compresses via a 1-track `MODE1/2048` `fixed.cue`.

## 2. Rebuilding & Packaging Standalone macOS App + DMG
```bash
cargo build --release
APP="./dist/DreamcastCHD.app"
cp target/release/DreamcastCHD "\$APP/Contents/MacOS/DreamcastCHD"
codesign --force --deep --sign - "\$APP"
```
