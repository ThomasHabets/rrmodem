# rrmodem

Bell 202 and G3RUH software modem with a KISS interface.

Build with Rust and `protoc` (the `protobuf-compiler` package on Debian and
Ubuntu). The default features also need the ALSA, JACK, PipeWire, and SoapySDR
development libraries, pkg-config, and libclang. Install tickbox and cargo-deny
for the pre-commit checks.

Choose and edit an [audio/TCP](example-configs/audio.conf) or
[SoapySDR/TTY](example-configs/sdr.conf) configuration, then run:

```sh
cargo run -- --config example-configs/audio.conf
```

The file is Protocol Buffers text format. Configure one device and one or more
KISS endpoints, then add one `kiss_ports` entry per logical KISS port. Every entry
requires an explicit, unique `port` from 0 to 15 and a modem block. The TCP
address in `kiss.tcp_listen` sets the listening socket independently of these
logical numbers. KISS data addressed to an unconfigured port is dropped.
Repeat the `kiss` block to expose the same modem through multiple TCP or TTY
endpoints. Each port has its own receive settings and emits a KISS frame on
its configured port when it decodes a packet. Transmit packets from either
modem are sent in queue order through one device sink, one waveform at a time.

The [mixed audio config](example-configs/mixed.conf) uses Bell 202 on KISS
port 0 and G3RUH on port 1. The same port entries work with SoapySDR.
G3RUH audio requires a radio's 9600-baud discriminator output and direct
modulation input, with an audio sample rate of at least 32000 Hz. G3RUH uses
the traditional 9600-baud receiver and defaults to
`symbol_max_deviation: 0.1` and `symbol_taps: [1.0]`.

Audio defaults to the system input and output at 48000 Hz. Set `input` and
`output` in the `audio` block to device name substrings or `host:device` IDs.
Run `rrmodem --list-audio` to see the device IDs for each setting.
Configure an existing rigctld server with
`rigctld { address: "127.0.0.1:4532" ptt_delay_ms: 200 ptt_tail_ms: 100 }`.
Put the block at the top level for either backend, or inside `device.sdr` for
SDR. The lead and tail each default to 100 ms. With SDR, PTT releases after
the driver reports burst completion and the tail delay elapses. This requires
a SoapySDR driver that reports TX end-of-burst status.
SDR mode requires `driver` and
`frequency_hz`; it defaults to 300000 Hz sample rate and zero normalized output
gain. Set `input_gain` in the `sdr` block to choose a receive gain between 0
(minimum) and 1 (maximum). Bell 202 defaults to `symbol_max_deviation: 0.5` and
`symbol_taps: [0.5, 0.5]`.

Set `busy_threshold_db` in the selected `audio` or `sdr` block to report
receive-power carrier detection in dB relative to unit sample power. Audio
measures input sample power. SDR measures filtered I/Q power before FM
demodulation. Audio transmission also reports
busy by default. Set `full_duplex: true` in the audio block to disable the
transmit contribution. Device-wide MeshCore ChannelBusy frames use KISS port
zero, independently of the configured data ports. The top-level `verbosity`
setting defaults to `"info"`.

For kernel AX.25, use the configured TTY link with
`kissattach ./rrmodem-kiss radioname` and `kissparms -c 1 -p radioname`.

## Dire Wolf

Run the hardware-free interoperability test with Dire Wolf's `gen_packets`
and `atest` on PATH:

```sh
cargo test --all-features direwolf_interoperability -- --ignored
```

For a live test over virtual audio cables, connect rrmodem's output to
Dire Wolf's input and Dire Wolf's output to rrmodem's input. Set `input` and
`output` in the audio config to the respective devices and use a 48000 Hz
sample rate on both sides. Configure Dire Wolf for `MODEM 1200` and a separate
KISS TCP address. Send an AX.25 packet through either modem's KISS port zero
and read the decoded packet from the other modem.

## Send APRS messages

Start rrmodem with the audio/TCP config as shown above. In a second terminal,
start the interactive sender with your source callsign:

```sh
cargo run --example aprs-send -- --from M0ABC-7
```

At the prompt, enter a recipient callsign followed by the message:

```text
aprs> M0DEST-1 hello world
```

The sender connects before displaying the prompt and reuses that TCP connection
until exit. Each line sends one frame. Use the arrow keys to recall previous lines,
and press Ctrl-D or Ctrl-C to exit. The sender defaults to `127.0.0.1:7878` on
logical KISS port `0`. Use `--kiss-address` and `--port` to select the listener and
a configured logical port. The prompt confirms when a frame is written to the
TCP socket.
