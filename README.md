# RetroCHD (v2.1.0) for macOS & Windows

A standalone drag-and-drop desktop utility that converts retro console disc images (`.cdi`, `.gdi`, `.cue`, `.iso`, `.toc`, `.zip`) into compressed `.chd` files—and extracts `.chd` archives back into `.cue`/`.bin` or `.iso`.

## Supported Systems & Formats
- **PlayStation 1, Sega Saturn, Sega CD, TurboGrafx-CD, 3DO, Neo Geo CD:** Drop `.cue`, `.toc`, `.iso`, or zipped Redump `.zip` archives directly.
- **PlayStation 2 & PSP:** Drop `.iso` files directly (automatically detects DVD/PSP UMD images for `createdvd` vs. blue CD-ROM discs for `createcd`).
- **Sega Dreamcast:**
  - **`.cdi` (DiscJuggler v2.0, v3.0, and v3.5):** Automatically handles Audio/Data, multi-track CDDA, and Data/Data rips (rebasing ISO9660 directory trees, descrambling `1ST_READ.BIN`, and patching GD-ROM FAD offsets) for Flycast, Redream, and MAME.
  - **Redump `.gdi`:** Produces genuine two-area GD-ROM `.chd` files compatible with the [Pocket Dreamcast web converter](https://tortugaveloz.github.io/pocket-dreamcast/).
- **Reverse Extraction (`.chd` → `.cue`/`.bin` or `.iso`):** Drop any `.chd` file to unpack it automatically.

## Installation & First Launch (macOS Gatekeeper)
1. Open `RetroCHD-2.1.0-macOS.dmg` and drag **RetroCHD.app** into your **Applications** folder.
2. Because this open-source app is ad-hoc signed rather than notarized with an Apple Developer certificate, **right-click** (or Control-click) **RetroCHD.app** in Applications and choose **Open** on first launch (or run `xattr -cr /Applications/RetroCHD.app` in Terminal).

## Credits & Underlying Tools
- **[cdirip](https://github.com/jozip/cdirip)** (originally by DeXT / Lawrence Williams, licensed under GPL-2.0) — Extracts tracks and session metadata from DiscJuggler `.cdi` images.
- **[chdman](https://github.com/mamedev/mame)** (part of MAME by Aaron Giles and the MAMEdev team) — Compresses and extracts CD, GD-ROM, and DVD images in `.chd` format.
- **Development:** Built with Rust (`eframe`/`egui`) with coding assistance from Google Gemini and [Google Antigravity CLI](https://antigravity.google).
