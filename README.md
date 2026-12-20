# OpenSky

An open-source, extremely low-latency remote desktop for macOS, written in Rust. Control a Mac from another
machine — screen, keyboard, mouse, and your microphone passed through to the remote Mac so voice apps there
(Skydive, ChatGPT voice, anything that listens to a mic) hear you.

Latency is the one requirement everything else is traded against: frames stay on the GPU from the
compositor to the hardware encoder, travel as unreliable QUIC datagrams, are hardware-decoded and handed
straight back to the compositor. Nothing in the path queues more than one frame, and when the network
misbehaves OpenSky drops frames rather than buffering them.

**Status: working prototype.** Measured **≈7 ms** from "frame composited on the host" to "frame handed to the
client's compositor" at 1080p60 over loopback with the built-in synthetic source (details and caveats
[below](#measured-latency)). MIT licensed.

## What is and isn't verified

Being precise about this matters more than a nice-looking feature list.

| Area | State |
|---|---|
| Hardware encode/decode (H.264 + HEVC), QUIC transport, reassembly, loss recovery, adaptive bitrate, client presentation | **Tested.** 181 automated tests, including real host↔client sessions over loopback with hardware codecs and injected packet loss. The real binaries were run against each other and the client window was imaged to confirm the picture. |
| Pairing, certificate pinning, secret storage | **Tested**, including symlink/ACL/permission attacks on the state directory. |
| Real screen capture (ScreenCaptureKit) | **Implemented, not yet exercised.** The development environment had no Screen Recording permission, so every test used the synthetic source in its place. The code path from the capture callback onward is identical. |
| Keyboard/mouse injection (CGEvent) | **Implemented, not yet exercised** against a real desktop (no Accessibility permission in development). Event delivery to the host, ordering and coordinate mapping are tested. |
| Microphone passthrough | **Logic tested without an audio device** (codec, loss concealment, jitter buffer, resampling, capture hand-off). Not yet run against a real microphone and a real BlackHole device. |
| Menu-bar UI | Runs and shuts down cleanly; not visually reviewed. |
| Non-macOS client | Not implemented (see [Roadmap](#roadmap)). |

If you try the unverified parts and something is off, that is exactly the feedback that is needed.

## Measured latency

Apple M5 Max, macOS 27, release build, host and client on the same machine over loopback, synthetic
desktop-like source. Numbers are the client's own per-frame accounting (the `--stats` line), steady state.

| Stage | 1080p60 H.264 | 1080p120 HEVC | 720p120 H.264 |
|---|---|---|---|
| Capture → encoder (hand-off) | 0.0 ms | 0.0 ms | 0.0 ms |
| Hardware encode | 5.4 ms | 5.6 ms | 4.3 ms |
| Fragment + QUIC + loopback + reassemble | 0.2 ms | 0.2 ms | 0.2 ms |
| Hardware decode | 1.2 ms | 1.1 ms | 1.1 ms |
| Hand to compositor (`CALayer`) | 0.2 ms | — | — |
| **Total (mean)** | **≈7.0 ms** | **≈7.2 ms** | **≈5.6 ms** |
| Total (p95) | 7.5 ms | 7.6 ms | 7.1 ms |

What that figure does **not** include, and what to expect on top of it in real use:

- **Real capture.** ScreenCaptureKit hands a frame over some time after it was composited. OpenSky measures and
  reports this (the `capture` stage); it could not be measured here. Typically a few milliseconds.
- **The client's display.** After the frame is handed to the compositor it waits for the next refresh and
  the panel responds: roughly 4–12 ms on a 120 Hz display, 8–25 ms at 60 Hz. Software cannot observe this.
- **A real network.** Add one-way network latency: well under 1 ms on wired LAN, 1–3 ms on good Wi-Fi,
  whatever your path is over Tailscale.

So on a LAN, true glass-to-glass should land around **20–30 ms** on a 60 Hz client and **15–20 ms** on a
120 Hz one — inside the 30–50 ms target, but that end-to-end number is an estimate until someone points a
high-speed camera at two screens. The client shows the measured part live in its title bar.

Reproduce it yourself:

```sh
# terminal 1
target/release/opensky-host --headless --source test --bind 127.0.0.1
# terminal 2
target/release/opensky 127.0.0.1 --headless --duration 10      # prompts for the token
```

## How it stays fast

```text
 HOST                                                                    CLIENT
 ScreenCaptureKit ─▶ 1-frame slot ─▶ encoder thread ─▶ VideoToolbox      QUIC datagrams ─▶ reassembler
 (NV12 IOSurface,    (newest wins,    (holds back if      (hardware,  ──▶ (never waits for   │
  GPU-scaled)         never blocks)    the link is        low-latency     a retransmit)      ▼
                                       congested)         rate control)                bounded queue ─▶ VideoToolbox ─▶ CALayer
                                                                                       (catch-up only)   (hardware)     (IOSurface =
                                                                                                                         layer contents)
```

- **Zero-copy.** Capture delivers NV12 `IOSurface`s already scaled by the WindowServer; the encoder takes
  them as they are. The decoder outputs `IOSurface`s that become the contents of a `CALayer`. Pixels are
  never read back to the CPU on either side.
- **No queues.** Between capture and encoder there is a single slot where a newer frame replaces an older
  one. The send queue is allowed about 25 ms of video; beyond that the host stops encoding until it
  drains, then encodes the *newest* frame. On the client, a small queue absorbs a decoder stall and is
  caught up by decoding without presenting.
- **Unreliable video, reliable control.** Video and audio are QUIC datagrams: a late packet is useless, so
  it is never retransmitted. Input and control use reliable streams; input has its own stream at raised
  priority and its queue coalesces stale pointer positions so a network hiccup cannot become input lag.
- **Keyframes only on demand.** A keyframe is 20–50× the size of a normal frame — a latency spike on the
  wire — so there are none on a timer. The first frame is one; after that, one is produced when the client
  reports a broken reference chain (and again if that keyframe is itself lost).
- **Loss is detected, never decoded.** The client inspects each access unit and only declares recovery on
  a real random-access picture with its parameter sets. A frame whose predecessor is missing is discarded
  rather than shown as corruption.
- **Adaptive.** Bitrate reacts to send backlog, packet loss and RTT rising over its floor; when the bitrate
  floor is not enough the frame rate halves. Recovery is gradual.

## Build

Requirements:

- macOS 13 or later on both machines (developed on Apple Silicon, macOS 27).
- Rust 1.88+ and the Xcode Command Line Tools (`xcode-select --install`).
- libopus, for microphone passthrough: `brew install opus pkg-config`. (Without Homebrew's copy, it is built
  from source, which needs `cmake`.) It is linked statically; the binaries have no runtime dependencies.

```sh
cargo build --release
# target/release/opensky-host   the host (menu-bar app, or --headless)
# target/release/opensky        the client
```

To get proper `.app` bundles (recommended for daily use — see [Permissions](#permissions)):

```sh
scripts/bundle.sh          # → dist/OpenSky Host.app, dist/OpenSky.app
```

Run everything CI would: `scripts/check.sh`.

## Quick start

On the Mac you want to control:

```sh
opensky-host                    # menu-bar app; add --headless over SSH
opensky-host --print-pairing    # shows the fingerprint, the token and a ready-made connect command
```

On the machine you are sitting at:

```sh
opensky studio.local            # asks for the pairing token (not echoed)
```

The first time, the client shows the host's certificate fingerprint and asks you to confirm it matches
what the host printed. After that it is remembered, and a host that presents a different certificate is
refused. To skip the question, pass `--fingerprint <hex>` (the connect command from `--print-pairing`
includes it).

Ways to supply the token, safest first: type it at the prompt; `--token-file <path>`; the `OPENSKY_TOKEN`
environment variable; `--token <token>` (visible to other users in `ps` and kept in shell history).

## Permissions

macOS ties these permissions to the *app that asks*. If you run the binaries from a terminal, that app is
your terminal (Terminal, iTerm, …); if you use the bundles from `scripts/bundle.sh`, it is OpenSky itself.

**On the host:**

| Permission | Needed for | Where |
|---|---|---|
| Screen Recording | Capturing the screen | System Settings → Privacy & Security → Screen & System Audio Recording |
| Accessibility | Injecting keyboard and mouse | System Settings → Privacy & Security → Accessibility |

The host asks for both on first start and its menu shows their state (clicking a "NOT granted" line opens
the right settings pane). **Restart the host after granting.** Without Screen Recording, clients are
refused with an explanation; without Accessibility, clients connect view-only and are told so.

macOS shows a recording indicator in the menu bar while the screen is being captured, and on recent
versions periodically asks you to re-confirm screen recording access. Both are the system working as
designed.

**On the client:** only Microphone, and only if you use `--mic`.

A note on bundles: an ad-hoc signed app gets a new identity every time it is rebuilt, and macOS then
treats it as a different app whose permissions must be granted again. Sign with a stable identity
(`SIGN_ID="Developer ID Application: …" scripts/bundle.sh`) to avoid that.

## Using it remotely over Tailscale

OpenSky is peer-to-peer: the client connects straight to the host's UDP port (47800 by default). There is
no relay and no account. Tailscale gives the two machines a private, encrypted path to each other wherever
they are, and OpenSky runs over it unchanged.

1. Install Tailscale on both machines and sign in to the same tailnet.
2. Start the host. To accept connections *only* over Tailscale, bind to its address:

   ```sh
   opensky-host --bind "$(tailscale ip -4)"
   ```

3. From the client, use the host's MagicDNS name or Tailscale IP:

   ```sh
   opensky studio          # or: opensky 100.101.102.103
   ```

Things worth knowing:

- **Direct vs relayed.** Tailscale tries to connect the two machines directly (WireGuard over UDP). If it
  cannot, traffic goes through a DERP relay, which adds latency OpenSky has no control over. Check with
  `tailscale ping studio` — you want `via <ip>:<port>`, not `via DERP`.
- **Latency.** Over a direct path the cost is the network's one-way delay, added to the figures above.
  The client's title bar shows the RTT and the full breakdown so you can see where time is going.
- **Bitrate.** The default ceiling is 20 Mbps (`--bitrate-kbps`). On a constrained uplink the host adapts
  down on its own; lowering `--max-size` (e.g. `1280x800`) gives the encoder less to do per frame.
- **Double encryption.** QUIC's TLS 1.3 runs inside WireGuard. It costs microseconds and means the same
  pairing and pinning protect you on a plain LAN.
- **MTU.** Tailscale's MTU is 1280. QUIC's path-MTU discovery handles it; frames are fragmented to fit.

## Skydive walkthrough: your voice on the remote Mac

The goal: you are at machine **A**, Skydive (or any app that listens to a microphone) runs on Mac **B**, and
it should hear you as if you were sitting at B.

macOS has no built-in way to feed audio *into* an input device, so B needs a virtual audio device. OpenSky
plays your voice into the device's output side; apps pick its input side as their microphone.

**On Mac B (the host), once:**

1. Install a virtual audio device: `brew install blackhole-2ch` (then log out and back in, or reboot, so
   CoreAudio loads it).
2. Check OpenSky can see it: `opensky-host --list-audio` should list `BlackHole 2ch`.
3. In Skydive, choose **BlackHole 2ch** as the microphone. If the app has no microphone setting of its own
   it follows the system default: System Settings → Sound → Input → BlackHole 2ch.

**Each session:**

1. On B: `opensky-host` (the default `--mic-device BlackHole` matches by name).
2. On A: `opensky <B> --mic` (macOS will ask to allow microphone access the first time).
3. The client prints `mic: playing into "BlackHole 2ch" …` when the path is up, or says why not.
4. Talk. Skydive on B hears you.

The audio path and what it costs:

```text
 A: microphone ─▶ lock-free ring ─▶ Opus (5 ms frames, low-delay mode) ─▶ QUIC datagram
 B: jitter cushion (10 ms) ─▶ BlackHole 2ch ─▶ Skydive
```

| Contribution | Delay |
|---|---|
| Microphone device buffer (128 frames) | ≈2.7 ms |
| Hand-off from the audio thread | ≤0.5 ms |
| Opus frame + codec look-ahead | 5 + 2.5 ms |
| Network | your one-way latency |
| Jitter cushion on the host (`--mic-buffer-ms`) | 10 ms |
| Output device buffer (128 frames) | ≈2.7 ms |
| **Total** | **≈23 ms + network** (by design; not yet measured on real devices) |

Tuning: `--mic-frame-ms 2.5` on the client trims 2.5 ms at the cost of more packets; `--mic-buffer-ms 5` on the
host trims 5 ms but is less tolerant of Wi-Fi jitter (you will hear dropouts if it is too low). If the
network stalls and then delivers a burst, the host discards the stale audio instead of playing it late.

Not included yet: sound *from* the remote Mac (Skydive's replies) is not streamed back to you — see
[Known trade-offs](#known-trade-offs-and-limitations). Today you need to be within earshot of B, on a call
with it, or using a second audio path.

## Client reference

```text
opensky <host[:port]> [options]

  --token-file <path> | --token <t> | $OPENSKY_TOKEN     pairing token (prompted if absent)
  --fingerprint <hex>     require this host certificate (otherwise remembered after first confirmation)
  --codec h264|hevc       default h264
  --fps <n>               default 60 (the host allows up to 120 unless told otherwise)
  --max-size <WxH>        default 1920x1200; the host scales its display to fit, on the GPU
  --bitrate-kbps <n>      ceiling for the adaptive bitrate, default 20000
  --display <n>           which host display (see opensky-host --list-displays)
  --mic                   send your microphone  [--mic-device <name>] [--mic-frame-ms 2.5|5|10|20]
  --view-only             send no input
  --no-remote-cursor      do not draw the host's pointer into the video
  --local-cursor          keep your own pointer visible over the window
  --fullscreen            start full screen
  --stats                 also print the once-a-second statistics line to the terminal
  --headless              no window: decode and print statistics  [--duration <seconds>]
```

While the window has focus, **every key goes to the remote Mac**, including ⌘Q, ⌘W and ⌘Tab-less
shortcuts. Local shortcuts use ⌃⌥⇧ so they cannot collide:

| Keys | Action |
|---|---|
| ⌃⌥⇧Q | Quit the client |
| ⌃⌥⇧F | Toggle full screen |

When the window loses focus, everything held on the remote Mac is released.

## Host reference

```text
opensky-host [options]

  --bind <addr>  --port <n>          default 0.0.0.0:47800 (UDP)
  --headless                         no menu-bar UI
  --source screen|test               test = synthetic animation, needs no permissions
  --rate-control low-latency|classic default low-latency
  --min/--start/--max-bitrate-kbps   default 500 / 6000 / 50000
  --max-fps <n>                      highest rate a client may request, default 120
  --keyframe-interval <seconds>      periodic keyframes (default: on demand only)
  --queue-depth <n>                  ScreenCaptureKit queue depth, default 3
  --no-input   --no-mic              refuse remote input / microphone
  --mic-device <name>  --mic-buffer-ms <n>
  --state-dir <path>                 default ~/Library/Application Support/OpenSky/host
  --print-pairing  --reset-token  --list-displays  --list-audio
```

Only one client is connected at a time; a newly authenticated client takes over from the previous one.

## Security model

- **No central server, no accounts.** The host generates a self-signed certificate on first run. Clients
  identify the host by the SHA-256 fingerprint of that certificate and refuse anything else (certificate
  pinning). TLS 1.3 only; 0-RTT is off.
- **Pairing token.** A 128-bit random token the client presents inside the encrypted channel. The host does
  nothing for a connection until the token checks out (constant-time comparison); unauthenticated
  connections are few, short-lived and get no response beyond a refusal.
- **First contact.** The client learns the fingerprint on a throwaway connection that sends nothing, shows
  it to you, and only after you confirm makes the real, pinned connection. The token never travels to a
  host you have not approved.
- **Secrets at rest.** The private key and token live in a directory that must be owned by you and not
  writable by anyone else (by mode or by ACL); files are `0600`, opened without following symlinks, and
  verified on the open descriptor. The host refuses to start rather than use, or silently replace, an
  identity it cannot trust. The token is not printed at start-up.
- **What the token grants.** Full view and control of the Mac, as the logged-in user. Treat it like a
  password. `opensky-host --reset-token` invalidates it.
- **Exposure.** By default the host listens on all interfaces. On an untrusted network, bind to a specific
  address (`--bind`), e.g. your Tailscale address.

## Architecture

A Cargo workspace:

| Crate | Role |
|---|---|
| `opensky-mac` | Hand-written FFI and RAII wrappers for CoreMedia, CoreVideo, VideoToolbox, CoreGraphics |
| `opensky-protocol` | Wire formats, frame reassembly and loss detection, NAL inspection, control messages, key map, clock sync. Pure logic, no I/O |
| `opensky-capture` | ScreenCaptureKit capture; the synthetic test source |
| `opensky-codec` | VideoToolbox hardware encoder and decoder |
| `opensky-transport` | QUIC (quinn), pinned TLS, fragmented video sender, secret storage |
| `opensky-audio` | Microphone capture, Opus, jitter-buffered playback |
| `opensky-host` | The host: session pipeline, pacer, rate controller, input injection, menu bar |
| `opensky-client` | The client: session, decode/present, input, latency accounting, window |

Every frame is timestamped at each stage (composited, captured, encoder in, encoder out, received,
decoder in, decoder out, presented). Host and client clocks are aligned by ping/pong, and the per-stage
breakdown is what the client displays.

Useful tools:

```sh
cargo run --release -p opensky-codec --example encbench            # encode latency by resolution/codec/mode
cargo run --release -p opensky-capture --example capture_probe     # capture delivery latency (needs Screen Recording)
```

## Known trade-offs and limitations

- **Host audio is not streamed to the client.** Microphone goes client → host; nothing comes back yet.
- **macOS only**, both ends. The protocol, transport and input layers are portable; a client elsewhere
  needs a hardware decoder and presenter backend.
- **One client at a time**, by design.
- **Encode time is the floor.** VideoToolbox's low-latency rate controller takes a steady ≈5.5 ms per
  1080p frame on Apple Silicon regardless of content. The classic controller (`--rate-control classic`) was
  measured ≈1 ms faster at 1080p but ≈1 ms slower at 720p and 1440p, never drops frames (so it overshoots a
  low bitrate target about 2×), and slows down when frames arrive irregularly — which is why it is not
  the default.
- **Keyframes on demand** means the first picture after packet loss costs a round trip plus one encode
  (typically 20–40 ms on a LAN). There is no forward error correction: on a link with constant loss you
  will see repeated short freezes rather than gradual degradation. `--keyframe-interval` trades bitrate
  bursts for bounded recovery if you prefer.
- **H.264 by default.** It decodes everywhere and its low-latency mode is the most mature. HEVC works and
  compresses better at the same latency; it is not the default only for caution.
- **The remote pointer is drawn into the video**, so it moves with stream latency. The local pointer is
  hidden over the window; `--local-cursor` shows it for instant feedback at the cost of seeing two.
- **System shortcuts** that macOS intercepts before any app sees them (⌘Tab, ⌘Space, Mission Control,
  screenshots) act on the *client* machine, not the remote one.
- **Keyboard layout** is the host's. Keys are sent as physical positions.
- **ScreenCaptureKit queue depth is 3**, not the 1–2 one might pick for latency. Depth only matters when
  the consumer is slow; OpenSky always takes the newest frame immediately, and it keeps one surface alive
  to re-encode as a keyframe when the screen is static, which a depth of 1–2 would leave too little room
  for. Change it with `--queue-depth` and measure with `capture_probe`.
- **Latency numbers are synthetic-source loopback.** See [What is and isn't verified](#what-is-and-isnt-verified).

## Roadmap

- Verify and tune real capture, input injection and the microphone path on real hardware.
- Host audio → client (ScreenCaptureKit audio capture, Opus, the same datagram path).
- Long-term reference frames for loss recovery without full keyframes; optional light FEC.
- Local pointer rendering with remote cursor shape.
- Clients for other platforms (Windows/Linux via a `wgpu` presenter and platform decoders).
- Clipboard sync; multiple displays at once.

## License

MIT — see [LICENSE](LICENSE).
