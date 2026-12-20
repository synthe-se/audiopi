# audiopi

An AirPlay 2 speaker from a Raspberry Pi 1 Model B and a HiFiBerry Amp2, and the app that
feeds it from Android. All of AirPlay 2 written here, in Rust:

| Part | What |
|------|------|
| `aird/` | the receiver: a Buildroot system on the Pi plays it |
| `airsend/` | the sender: pairing, NTP clock, realtime ALAC; a CLI too |
| `crates/airplay/` | what both share: binary plists, TLV8, SRP pairing (both sides), the encrypted channel, RTSP (both sides) |
| `crates/airsend-ffi/` | the sender for Kotlin, through [BoltFFI](https://boltffi.dev) |
| `onde/` | **Onde**, the Android app: what the phone plays, on any AirPlay speaker |
| `br2-external/` | the Buildroot tree for the Pi |

## Hardware

| Part | Detail |
|------|--------|
| Board | Raspberry Pi 1 Model B rev 2 (BCM2835, ARM1176JZF-S @ 700 MHz, 512 MB), 26-pin P1 |
| DAC + amp | HiFiBerry Amp2 1.0 (TAS5756M, 2 × 30 W class D), driven as a DAC+ |
| Power | 12–18 V into the Amp2 (12 V 5 A here); the Amp2 feeds the Pi's 5 V. No micro-USB. |
| Wi-Fi | Netgear A6150 (Realtek RTL8812BU, `rtw88_8822bu`), optional |

The Amp2 is a 40-pin HAT; this Pi has 26 pins, and its I2S lines (GPIO 28–31) are on the
8-hole header next to P1 (silkscreen **P6** on this board, P5 in the documentation), where a
2×4 header was soldered. Ten jumpers:

| Amp2 pin | Signal | Pi |
|----------|--------|----|
| 1 | 3.3 V | P1-1 |
| 2 | 5 V | P1-2 |
| 3 | SDA | P1-3 |
| 5 | SCL | P1-5 |
| 6 | GND | P1-6 |
| 7 | MUTE (GPIO4) | P1-7 |
| 12 | BCLK | P6-3 (GPIO28) |
| 35 | LRCLK | P6-4 (GPIO29) |
| 40 | DATA | P6-6 (GPIO31) |
| 39 | GND | P6-7 |

Checks: `i2cdetect -y 1` shows `UU` at 0x4d; during playback `i2cget -f -y 1 0x4d 0x76`
reads `0x85` (running). `0x81` with `0x5b` (detected rate) at 0 means no I2S clocks; with
`0x5b` at `0x30` but still `0x81`, BCLK is missing (a loose jumper on Amp2 pin 12 did that).

## aird

One static binary (~900 KB, no C library linked in) in `aird/`:

| Module | Does |
|--------|------|
| `net::mdns` | mDNS responder: `_airplay._tcp`, `_raop._tcp`, `<name>.local`, following the interface's address |
| `airplay::session` | the RTSP requests of a session: pairing, fp-setup, SETUP, RECORD, volume, teardown; the newest stream takes the sound card |
| `airplay::fairplay` | the constant fp-setup replies (as shairport-sync) |
| `net::ptp` | PTP follower (ports 319/320) for Apple senders' clocks, as nqptp |
| `net::ntp` | NTP timing for senders without PTP (airsend, older senders) |
| `audio::decoder` | AAC-LC and ALAC (symphonia) |
| `audio::player` | buffered (type 103, TCP) and realtime (type 96, UDP, put back in order) streams, played on the sender's clock with per-sample drift trimming |
| `audio::alsa` | ALSA playback straight on the kernel's ioctls, no libasound |

The protocol itself is `crates/airplay`, shared with the sender: binary plists, TLV8,
SRP-6a pair-setup (3072-bit, SHA-512) on both sides, the ChaCha20-Poly1305 channel, RTSP
server and client.

```bash
aird [run] [--name NAME] [--iface IFACE] [--key PATH] [--card N] [-v]
aird tone [HZ] [SECONDS]          # a sine through the DAC
```

A sender that starts a stream takes the speaker from the one playing; one that leaves the
network without a word is found out by TCP keep-alive (about 25 s) and its session ended.
The init script starts aird again if it ever exits.

Volume: the DAC's `Digital` control sets the ceiling (85 %, −15.5 dB, restored at boot by
`S30audio`); the sender's volume (−30…0 dB) applies on top, 1:1 down to −15 dB and three
times steeper below, so that its lowest steps are really quiet; −30 is silence.

## airsend

The sender, as a library (Onde's engine) and a CLI: transient pairing, NTP timing (it
answers the receiver's clock requests), realtime ALAC with sync packets, silence while the
source is quiet, and a slew-limited timeline that receivers never see jump. A receiver that
stops answering (10 s) ends the session with an error: the audio's UDP would not notice. It
plays to aird and to Apple's receivers (a Mac with AirPlay Receiver on).

```bash
airsend HOST[:PORT] [--file FILE.wav | --tone HZ] [--seconds N] [--volume DB] [--latency MS] [--name NAME] [-v]
cargo run --release -p airsend -- audiopi.local --tone 440 --seconds 3
```

All of the Rust is one workspace: edition 2024, clippy `all`, `pedantic` and `nursery`
denied, no `unwrap`, every `unsafe` documented. `make check` runs fmt, clippy (host and Pi)
and the tests.

## Onde (Android)

Onde captures what the phone plays (`AudioPlaybackCapture`, Android 10+) and streams it to
any AirPlay speaker it finds: audiopi, a Mac with AirPlay Receiver on, an Apple TV. While it
plays, the phone goes quiet, its volume keys drive the speaker (a remote media session), and
switching speakers keeps the capture: nothing on the phone is interrupted.

<p align="center">
  <img src="docs/onde-playing.png" width="300" alt="Onde playing on audiopi" />
</p>

- **Delay**: 0.3 s to aird by default (0.5, 1 or 2 s in the settings); Apple receivers take
  2 s. Video apps cannot compensate it: Android only lets system components be audio outputs
  (see [#1](https://github.com/synthe-se/audiopi/issues/1) for the API on its way).
- **Stack**: Kotlin, Jetpack Compose, Material 3 Expressive, minSdk 29, targetSdk 37;
  airsend's Rust engine behind BoltFFI's JNI bindings (`Sender(host, port, name, volumeDb,
  latencyMs)`, `push(ShortArray)`).

**Android TV** (Android 10+): the same app, in the TV launcher with its banner, laid out
in two columns and driven by the remote. The TV's sound goes to the speaker the same way;
tested on a Mecool KM2 (Android 14). Android TV sends the remote's volume keys to the TV
over HDMI-CEC, where no app sees them. Allowed once to write secure settings, Onde turns
CEC volume control off while it streams: the keys then move the box's own (muted) volume,
which Onde turns into the speaker's, and everything is put back when it stops.

```bash
adb shell pm grant se.synthe.onde android.permission.WRITE_SECURE_SETTINGS
```

Without it, the speaker's volume is Onde's slider, and the keys stay the TV's.

<p align="center">
  <img src="docs/onde-tv.png" width="620" alt="Onde on Android TV" />
</p>

```bash
make onde           # the engine for the four Android ABIs, then the APK
make onde-install   # through adb; SERIAL=... among several devices
```

## Build

Everything runs through the `Makefile` in one Docker image (Buildroot's dependencies,
rustup with `arm-unknown-linux-musleabihf`), natively on arm64.

```bash
make image          # aird + Buildroot 2026.11 -> build_output/sdcard.img
make flash DISK=disk4
make deploy         # a new aird onto the running Pi, restarted
make check          # the Rust workspace: fmt, clippy, tests
make connect        # ssh root@audiopi.local
make log            # follow /var/log/aird.log
```

The system: Buildroot's musl toolchain (GCC 16), the Raspberry Pi kernel rpi-7.3.y with
the audio path built in, BusyBox init and mdev, OpenSSH (root, key only), ALSA utils,
i2c-tools, and for Wi-Fi rtw88's firmware, wireless-regdb, wpa_supplicant and iw.

Personal files, out of git: `device/authorized_keys` (root's SSH keys) and
`device/wpa_supplicant.conf` (Wi-Fi; `S36wifi` starts it on `wlan0` when present). Both have
an `.example`.

## Credits and licence

MIT (`LICENCE`), except `br2-external/board/audiopi/post-image.sh` and `genimage.cfg.in`,
Buildroot's Raspberry Pi files (GPL-2.0-or-later).

The protocol knowledge owes much to [shairport-sync](https://github.com/mikebrady/shairport-sync)
(the fp-setup replies in `aird/src/airplay/fairplay.rs` are its constants; the SETUP flow, the packet
formats and the realtime anchoring follow its code), to
[nqptp](https://github.com/mikebrady/nqptp) (the PTP follower and its wake-up sequence), and to
[OwnTone](https://github.com/owntone/owntone-server) (the sender's sequence, NTP timing and
sync packets).
