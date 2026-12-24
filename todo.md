# Caelestia Connect Rust migration

Baseline `acae300` on `origin/main`. Rust runs the background service. The existing Python GTK app and CLI use the shared local IPC interface. The regular profile keeps its identity, pairings, and preferences when switching backends. [Build, install, and switch backends](rust-daemon/README.md)

## Status at a glance

| Python plugin registry | Count |
| --- | ---: |
| Main workflows available in Rust | 28 |
| Partial Rust implementation | 1 |
| Python-only | 2 |
| Total with some Rust support | 29 of 31 (94%) |

The counts follow the Python plugin registry. Check a plugin when its tracked workflow works in Rust and its verification is recorded. [Python plugin registry](caelestia_connect/plugins/__init__.py)

**Next candidate** is shared mouse and keyboard (`shareinputdevices`), which needs pointer capture at a screen edge on top of the existing `uinput` backend.

## Shared groundwork

- [x] Nix-built Rust user service with the existing GTK app, CLI, and desktop tray.
- [x] IPv4 LAN discovery over UDP and mDNS, TLS pairing and verification, and reuse of saved Python profiles.
- [x] Authenticated address handoff and automatic reconnect to the last known endpoint with backoff.
- [ ] Port Bluetooth data transport over RFCOMM.

## Ported plugins

- [x] `battery` · Show charge and charging state, keep the last reading through brief reconnects, and show a duplicate-suppressed low-battery alert while discharging.
- [x] `clipboard` · Sync clipboard text automatically in both directions, honour the auto-share and password switches, negotiate the newer clipboard on reconnect, and put received files or images on the desktop clipboard.
- [x] `connectivity_report` · Mobile network type and signal strength.
- [x] `contacts` · Sync contacts and reuse the existing vCard cache.
- [x] `findmyphone` · Ring the paired phone from the desktop.
- [x] `findthisdevice` · Ring this computer from the paired phone, with a custom sound, automatic unmute, and stop from the overview, the notification, or another request.
- [x] `lockdevice` · Report this computer's lock state, lock or unlock it from a paired device that sends the lock packets, and lock a paired computer.
- [x] `mousepad` · Use the phone as a desktop touchpad and keyboard, following the Hyprland keyboard layout.
- [x] `digitizer` · Handle drawing-tablet input and pressure.
- [x] `presenter` · Show the presentation pointer using the existing GTK overlay.
- [x] `mpriscontrol` · Let the phone control desktop media players.
- [x] `mprisremote` · Show and control phone playback, including album art and desktop MPRIS export.
- [x] `notifications` · Receive phone notifications with actions, replies, and dismissal.
- [x] `pausemusic` · Pause or mute media during calls and restore it according to the saved options.
- [x] `phoneaudio` · Switch Bluetooth audio playback between the phone and desktop.
- [x] `ping` · Ping paired devices and show incoming pings.
- [x] `remotecommands` · List and trigger commands published by the paired device.
- [x] `remotecontrol` · Control the paired device's pointer from the desktop.
- [x] `remotekeyboard` · Type on the paired device with the desktop keyboard.
- [x] `remotesystemvolume` · Show and control audio outputs on the paired device.
- [x] `runcommand` · Manage predefined desktop commands and report their output and exit status.
- [x] `screensaver_inhibit` · Keep the desktop awake while an enabled device is connected.
- [x] `sendnotifications` · Send desktop notifications to the phone with filters and PNG icons. Off by default.
- [x] `sftp` · Browse phone storage through SSHFS and unmount on disconnect, disable, or exit.
- [x] `share` · Transfer files and folders and share links and text.
- [x] `sms` · Read conversations, send SMS/MMS, and handle attachments with the existing history and cache.
- [x] `systemvolume` · Let the paired device control desktop outputs and the default sink.
- [x] `telephony` · Show call status, resolve caller names, display supplied photos in desktop notifications, and mute the phone ringtone.

## Partial ports

- [ ] `android` · Port the system-wide virtual webcam through `v4l2loopback`. Screen mirroring, in-place screen power, and camera preview already work in Rust. Mirroring the front or rear preview is optional and starts off for each preview.

## Python-only plugins

### Remote input and displays

- [ ] `shareinputdevices` · Share mouse and keyboard input across screen edges.
- [ ] `virtualmonitor` · Extend the desktop onto a paired device.

## Verification

- [x] Lock state, lock and unlock requests, notification forwarding, remote input, and SFTP argument checks and mounting pass the Rust integration suite with and without GTK, using a simulated peer and stubbed `loginctl` and `sshfs`.
- [x] Unit tests cover the per-address handshake and unpaired limits, idle unpaired eviction, link replacement, SMS archive trimming, and SFTP offer validation.
- [x] Touchpad, keyboard, pen, and presentation packets pass the suite against a recorded input sink and a stub overlay. No events reached a real `uinput` device. Separately, the kernel accepted both virtual devices, and the overlay launcher ran and exited under Xvfb.
- [ ] Verify real `uinput` devices and the pointer overlay on Hyprland, including non-US layouts.
- [ ] Verify reconnect behaviour with the real phone. Link replacement and the reply to an unpaired device's traffic changed.
- [ ] Verify notification forwarding, remote input, and SFTP browsing with the real paired phone, and locking with a real desktop session and a peer that supports it.
- [x] `acae300` passed 35 Python tests, Clippy, Ruff, and the Rust integration suite with and without GTK.
- [x] Verified the installed Rust daemon with the real paired Android device. The tray battery reading matched the phone, and all three pairings were preserved.
- [x] Verified reconnection, scrcpy launch options, screen power, camera rotation, and the mirror switch with simulated peers and command-line tools.
- [x] Verified the low-battery alert, its duplicate suppression and reset, and ringing this computer through the notification Stop action, the GTK overview, a desktop stop action, and a second request from the phone.
- [x] Verified automatic and manual clipboard text sync on the X11 polling and Wayland watch paths, the auto-share and password switches, newer-connection negotiation and stale rejection, empty and oversized selections, no echo loops, received clipboard files and images without URI leaks, and watcher restart through the simulated peer.
- [ ] Verify physical screen mirroring and camera video over USB and wireless debugging. Check both lenses, rotation, and screen power while a virtual display is open.
- [ ] Run a multi-hour comparison of Python and Rust with a paired phone. Measure memory and CPU through idle periods, reconnects, and active streams to assess the original out-of-memory issue.

The earlier 65-second idle comparison used one simulated paired phone. Python used 42.7 MiB PSS and Rust used 9.1 MiB. Median local state requests took 3.34 ms and 0.55 ms respectively. CPU time was 60 ms and 100 ms respectively. This baseline predates caller photos and covers idle daemon behavior. [Rust integration suite](tests/run_rust_milestone.py)
