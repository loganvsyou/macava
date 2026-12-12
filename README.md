# macava

A cava-style terminal audio visualizer for macOS, written in Rust.

Requires macOS 14.2 or newer for system audio capture.

## Install

With [Rust](https://rustup.rs) installed:

```sh
cargo install --git https://github.com/loganvsyou/macava
```

## Usage

```sh
macava                    # visualize everything the Mac is playing
macava -m                 # ...with monstercat smoothing
macava --list             # list sources
macava -d microphone      # visualize an input device instead
macava --probe            # print capture levels (troubleshooting)
macava --help             # all options
```

Keys: `q`/`Esc` quit, `m` toggles monstercat smoothing, `r` reconnects system audio.

## Config

`macava --write-config` creates a commented `~/.config/macava/config.toml`
(or under `$XDG_CONFIG_HOME`). Every key is optional and command-line flags
override it:

```toml
bar_width = 2
gap = 1
low = 50
high = 12000
fps = 60
monstercat = false
colors = ["#8ec07c", "#b8bb26", "#fabd2f", "#fe8019", "#fb4934"]  # bottom -> top
# device = "microphone"   # default is system audio
# truecolor = true        # force 24-bit colour (unset = detect)
```

Use `--config <path>` for a different file.

## System audio

On macOS 14.2+ macava captures system output natively with a CoreAudio
**process tap**: no BlackHole or Multi-Output Device needed, nothing is muted
or rerouted, and the private aggregate device it creates disappears when it
exits. The first run may ask your terminal app for permission to record
system audio (System Settings → Privacy & Security → Screen & System Audio
Recording). If the bars stay flat while music plays, run `--probe`: all-zero
levels mean that permission is missing.

## How it works

CoreAudio process tap (or cpal input) → mono ring buffer → Hann-windowed 4096-point FFT →
log-spaced bands with a treble tilt → auto-sensitivity + gravity falloff →
eighth-block bars with a colour gradient (24-bit if `COLORTERM=truecolor`,
otherwise 256-colour so it works in Terminal.app).

## License

Copyright (C) 2026 loganvsyou

This program is free software: you can redistribute it and/or modify it under
the terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version. See [LICENSE](LICENSE).
