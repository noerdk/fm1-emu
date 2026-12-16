# Installing on a Brick

The port runs on a TrimUI Brick or Brick Pro with [KNULLI](https://knulli.org). There are no
prebuilt releases: build `fm1-brick` yourself ([building.md](building.md)). KNULLI provides SDL2
at run time, so the binary is all you need besides the launcher.

**You need your own firmware.** This repository contains no firmware. Use `.fwsc` update packages
that you got from their makers, or download them in the port's HUB tab.

## Files on the SD card

KNULLI's ports folder is `roms/ports` on the SD card's share (`/userdata/roms/ports` on the device).
Put the files there like this:

```
roms/ports/
  FM-1.sh                     from crates/fm1-brick/FM-1.sh
  fm1/
    fm1-brick                 the binary from build.sh
    LICENSE                   fm1-emu's licence (this repository's LICENSE)
    LICENSE-FORK              this fork's licence notice
    OFL-Barlow.txt            from crates/fm1-brick/font/
    OFL-PressStart2P.txt      from crates/fm1-brick/font/
    firmware/
      <your packages>.fwsc
```

1. Copy `FM-1.sh` to `roms/ports/` and the binary to `roms/ports/fm1/`. Make both executable
   (`chmod +x`), for example over SSH.
2. Copy the four licence files next to the binary. The port does not read them, but the licences
   require their notices to go with every copy of the binary: fm1-emu's and this fork's MIT
   notices, and the SIL Open Font License for the two fonts built into the binary.
3. Copy your `.fwsc` packages into `roms/ports/fm1/firmware/`. `FM-1.sh` creates the folder if it
   is missing.
4. In EmulationStation, update the game lists and open **FM-1** under **Ports**.

## What FM-1.sh does

`FM-1.sh` starts `fm1/fm1-brick` with `fm1/` as its data folder. Around it, it:

- rotates the log: `fm1/fm1.log` is this launch, `fm1.log.1` … `fm1.log.4` the four before;
- sets SDL's video driver to KNULLI's `mali` backend and maps the face buttons to the labels
  printed on the Brick;
- runs core 1 on its own thread, pins the emulator to CPU 2 and core 1 to CPU 3, and turns on
  preboot (firmwares boot behind the picker);
- raises the CPU frequency cap to the chip's maximum for the session and restores it on exit
  (`FM1_CPU_MAX=0` leaves it alone);
- makes the Brick a USB MIDI and audio device ("FM-1 Brick") while FM-1 runs, if the USB port is in
  device mode and no other gadget uses it, and removes it on exit (`FM1_USB_MIDI=0`,
  `FM1_USB_AUDIO=0`);
- continues KNULLI's LED service on exit in any case, in case the port paused it.

Every switch is in [configuration.md](configuration.md).

## What the port writes

Everything stays in `roms/ports/fm1/`:

- `saves/`: one flash save per package (named by the package's SHA-256), and per-firmware button
  layouts, last screens and preset carry-over answers;
- `hub/`: the hub's list and cached card pictures;
- `fm1.last`, `fm1.runs`: the firmware chosen last, and how each one ran;
- `fm1.log*`: logs;
- `input.conf`, `ui.ini`: optional settings ([configuration.md](configuration.md#files-in-the-data-folder)).

To back up your presets, copy `saves/`. A save belongs to the exact package it was made with.

## Network

The HUB tab needs Wi-Fi and `curl` (or `wget`) on the device. Without a connection
the port works the same with your local packages. `FM1_HUB_NET=0` in `FM-1.sh` turns off all network
use. See [hub.md](hub.md).

## Updating and removing

To update, replace `fm1/fm1-brick` (and `FM-1.sh` if it changed). Saves are kept. To remove the
port, delete `FM-1.sh` and the `fm1/` folder; that also deletes your saves.
