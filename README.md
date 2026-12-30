# DreamcastCHD (v1.1.0) for macOS

A standalone drag-and-drop macOS utility that converts Sega Dreamcast disc images (`.cdi`, `.gdi`, `.cue`) into compressed `.chd` files ready for Dreamcast emulators like Flycast, Redream, and MAME.

## Features
- **Zero External Dependencies:** Bundles `cdirip`, `chdman`, and all required libraries inside `DreamcastCHD.app`—no Homebrew or Terminal setup required.
- **Universal `.cdi` Support (DiscJuggler v2.0, v3.0, and v3.5):**
  - Automatically handles standard **Audio/Data** `.cdi` rips and multi-track CDDA audio discs.
  - Automatically detects **Data/Data** self-boot `.cdi` rips (both Session-1 data and Session-2 data layouts), rebasing ISO9660 directory tables, descrambling `1ST_READ.BIN` when needed, and patching GD-ROM FAD offsets (`+150`) so games boot cleanly without manual fixes.
- **Direct `.gdi` and `.cue` Compression (Analogue Pocket Ready):** Drop Redump `.gdi` sets directly to produce genuine two-area GD-ROM `.chd` files compatible with the [Pocket Dreamcast web converter](https://github.io) (note: `.cdi`-sourced `.chd` files are single-density MIL-CD images intended for Flycast, Redream, and MAME).
- **Built-In Rip Warnings:** Automatically flags Windows CE titles (`0WINCEOS.BIN`) and older non-self-boot single-track rips (Utopia Boot Disc images) that may not auto-boot from `.cdi`.

## Installation & First Launch (macOS Gatekeeper)
1. Open `DreamcastCHD-1.1.0.dmg` and drag **DreamcastCHD.app** into your **Applications** folder.
2. Because this open-source app is ad-hoc signed rather than notarized with an Apple Developer certificate, macOS may show an *"unidentified developer"* prompt on first launch:
   - **Right-click** (or Control-click) **DreamcastCHD.app** in Applications and choose **Open**, then click **Open** in the dialog.
   - *(Alternatively, run `xattr -cr /Applications/DreamcastCHD.app` in Terminal.)*

## Usage
1. Launch **DreamcastCHD**.
2. Drag and drop one or more `.cdi`, `.gdi`, or `.cue` files onto the window.
3. Wait for extraction and CHD compression to complete—your `.chd` file will be saved next to the source image (or in your chosen output folder).

## Credits & Underlying Tools
DreamcastCHD is a native macOS GUI wrapper and multi-session ISO/LBA processor built on top of two essential open-source command-line utilities:
- **[cdirip](https://github.com)** (originally by DeXT / Lawrence Williams, licensed under GPL-2.0) — Extracts tracks and session metadata from DiscJuggler `.cdi` images.
- **[chdman](https://github.com)** (part of MAME by Aaron Giles and the MAMEdev team) — Compresses disc tracks into MAME Compressed Hunks of Data (`.chd`) format.
- **Development:** Built with Rust (`eframe`/`egui`) with coding assistance from Google Gemini and [Google Antigravity CLI](https://antigravity.google).
