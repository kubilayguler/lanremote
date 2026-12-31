# LanRemote

A small Rust remote-control tool for two Windows PCs on the same LAN.

- **Video mode:** mouse, keyboard and screen mirroring (H.264, 1080p @ 60 fps target).
- **Input mode:** mouse and keyboard only, no video.
- Automatic peer discovery, one-click connect, first-time approval on the host.
- Relative mouse mode for cursor-locked games (e.g. Unity play mode).
- **Audio (video mode):** the host's sound plays on the viewer, even when the host is muted. Volume/mute and a microphone button are in the navbar. The microphone is played into a virtual cable on the host: if [VB-Cable](https://vb-audio.com/Cable/) is missing, the host app offers to download and install it (signature-checked, Windows asks for admin rights); apps then pick "CABLE Output" as their microphone. Set `mic_device` in `config.json` to use another device.
- **Settings:** the main window has a settings page (close to the notification area, start with Windows, mode, FPS, host options); the viewer has a settings popup behind the gear button in its navbar. Bitrate, volume and the pinned navbar are remembered.
- **UAC prompts:** the session survives when the host shows a Windows admin (UAC) prompt or its lock screen; the picture returns by itself afterwards. To see and answer UAC prompts remotely, install the optional helper once at the host: Settings, "Yönetici izni ekranını uzaktan onaylama". It is a SYSTEM service in `Program Files\LanRemote` and can be removed from the same place. It never acts on the lock screen.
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
With the UAC helper installed, paired devices can approve admin prompts on the host, passwords typed into a prompt cross the LAN in plain text, and other programs running on the host could misuse the helper. It is off by default.

## License

[MIT](LICENSE). The OpenH264 codec (Cisco) is downloaded or bundled separately under Cisco's own license.
