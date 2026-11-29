# Truce Analyzer

**[Download the latest release](https://github.com/truce-audio/truce-analyzer/releases/latest)** — `.pkg` for macOS, `.exe` for Windows, `.tar.gz` for Linux. Ships CLAP and VST3 on every platform, plus AU v2 on macOS and LV2 on Linux. AU v3 and AAX are opt-in per build (Developer ID signing and PACE/iLok signing respectively).

A real-time frequency spectrum analyzer plugin for debugging/reverse-engineering audio plugins. 

![](screenshots/analyzer_spectrum_macos.png)

Compare signals across your chain without needing additional tracks or sends. Insert one instance before your processing and one after, then select the "before" instance as a source in the "after" instance.

![Before/after EQ comparison showing spectral diff](screenshots/analyzer_diff_macos.png)

- **Red** = boost (your processing added energy)
- **Green** = cut (your processing removed energy)
- **Gray** = the source signal overlaid for reference

Three view modes:
- **Normal** — overlay the source spectrum behind yours
- **Diff** — show only the difference
- **Both** — overlay + diff together (shown above)

You can also select multiple sources to compare against several points in your chain at once.

Instances in the same host process analyse the same windows of audio while the transport plays, so the diff compares like with like. While it's stopped (live input, playing an instrument), an instance the host processes before the one it lines up with can analyse windows up to one host buffer later; with small buffers that's a few milliseconds. A source in another process (a host that sandboxes each plug-in in its own process, or runs it bridged or out of process) still works, but its analysis windows can be up to one hop (~46 ms at 44.1 kHz) off yours, so on fast-moving material the diff shows small boosts and cuts that aren't really there. On steady material (noise, sustained tones) it reads true.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.
