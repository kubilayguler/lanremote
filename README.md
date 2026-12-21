# LanRemote

A small Rust remote-control tool for two Windows PCs on the same LAN.

- **Video mode:** mouse, keyboard and screen mirroring (H.264, 1080p @ 60 fps target).
- **Input mode:** mouse and keyboard only, no video.
- Automatic peer discovery, one-click connect, first-time approval on the host.
- Relative mouse mode for cursor-locked games (e.g. Unity play mode).
- Shared clipboard board for text, images and files.
- Self-updates from the latest GitHub release on startup.

## Build

```powershell
powershell -ExecutionPolicy Bypass -File setup.ps1
```

Builds `target\release\lanremote.exe` with the Rust GNU toolchain (no Visual Studio needed).
Prebuilt exes are on the [Releases](../../releases) page.

## Note

This is a personal project built for my own use, not a polished or complete product.
There is no encryption (the pairing key is sent in plain text), so use it only on a trusted LAN.

## License

[MIT](LICENSE). The OpenH264 codec (Cisco) is downloaded or bundled separately under Cisco's own license.
