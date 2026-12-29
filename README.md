# rrmodem

Multi modulation software modem with a KISS interface.

* <https://github.com/ThomasHabets/rrmodem>

## Supported modulations

* Bell103 (300bps)
* Bell202 (1200bps)
* G3RUH (9600bps)

## Dependencies

### Debian

```
apt-get install -y libsoapysdr-dev libjack-dev libasound-dev libpipewire-0.3-dev protobuf-compiler libprotobuf-dev
```

## Setup

Choose and edit an [audio/TCP](example-configs/audio.conf) or
[SoapySDR/TTY](example-configs/sdr.conf) configuration, then run:

```sh
cargo run --release -- --config example-configs/audio.conf
```

The file is Protocol Buffers text format. Full config documented in [the .proto
file](proto/rrmodem.proto).


With an audio device, use `--capture-audio FILE` to record raw input before
carrier detection and filtering, including silence and noise.

```sh
rrmodem --config example-configs/audio.conf --capture-audio received.au
```

Each run overwrites the file with mono PCM16 AU audio at the configured
sample rate. Recording pauses while the modem graph is inactive and resumes
in the same file on TCP KISS reconnect, with no gap for disconnected time.

## Capture AX.25 packets

Use `--capture FILE` with either an audio or SDR device.

```sh
rrmodem --config example-configs/audio.conf --capture packets.pcapng
tshark -r packets.pcapng -V
```

The destination must be new. The file stays open across KISS reconnects.
Use separate paths when recording packets and audio in the same run.

The file contains raw AX.25 packets without KISS framing or FCS. Each
record has a direction flag and a comment with its logical KISS port and
modem, including tone frequencies for Bell 103. RX records are packets
that passed decoding and FCS validation. TX records mark dispatch to a
modulator, so a queued packet can appear even if transmission is interrupted.
If a capture write fails, rrmodem logs the error, disables packet capture,
and continues running.

RX comments include estimated `audio_snr_db` for audio and SDR inputs.
SDR packets also include `iq_snr_db`, measured just before FM demodulation.
When packet capture is off, the same estimates are available in debug logs.
For example, a packet might have the following comment.

```text
direction=rx kiss_port=0 modem=bell202 iq_snr_db=17.3 audio_snr_db=12.1
```

The audio estimate fits the Bell tones or the two baseband levels for
G3RUH and direct-FSK Bell 103. It counts distortion and interference as
noise. The I/Q estimate assumes constant-envelope FM with additive
Gaussian noise. Both use samples from the packet, so neither requires
an unsquelched idle interval. Receiver filtering and gain changes can
affect the estimates. A field is omitted if its estimate is undefined.

## Example config

In addition to [the example-configs directory][example-configs/].

```textproto
device {
  audio {
      input: "alsa:plughw:CARD=IC9700,DEV=0"
      output: "alsa:plughw:CARD=IC9700,DEV=0"
      sample_rate_hz: 48000
  }
}
rigctld {
    address: "localhost:4532"
}
kiss { tcp_listen: "[::]:7878" }
kiss_ports { port: 0 bell202 {} }
kiss_ports { port: 1 g3ruh {} }
kiss_ports { port: 2 bell103 {} }
```

## Clients

### APRS client

```sh
cargo run --example aprs-cli \
    -s <your callsign> \
    --kiss-address <host:port of rrmodem>
aprs> m0qqq-4 hello qqq!
```

By default uses KISS port 0.

### Linux Kernel (deprecated and removed in newer kernels)

Use the configured TTY link with `kissattach ./rrmodem-kiss radioname` and
`kissparms -c 1 -p radioname`.

## Interop test with Dire Wolf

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

## Bell 202 recording test

On push, CI replays two 48 kHz mono PCM16 AU recordings through the audio
receiver. It expects exactly two packets from `received1.au` and four from
`received2.au`. To reproduce the check from the repository root, download
the recordings once and run the test.

```sh
gh release download bell202-fixtures-v1 --repo ThomasHabets/rrmodem \
  --pattern received1.au --pattern received2.au
sha256sum --check .github/bell202.sha256
cargo test --locked --all-features modem::tests::bell202_recordings -- --ignored --exact --nocapture
```

The test writes one raw AX.25 packet per file under `target/gb7cip/`.
Numbering starts at `0001` for each recording. The bytes exclude KISS
framing and the AX.25 FCS. To inspect the first packet from each recording, run

```sh
hexdump -C target/gb7cip/received1-0001.bin
hexdump -C target/gb7cip/received2-0001.bin
```

## Observe live streams and graph topology

Build with `--features unstable` and add an address to the top-level config.

```text
grpc_listen: "127.0.0.1:50051"
```

RustRadio serves gRPC, HTTP, and WebSocket on this address without
authentication. Use loopback for local inspection. Open
`http://127.0.0.1:50051/iq/v1/streams` for the live stream catalog.
Clients downloading observed streams must select `ALLOW_GAPS`.

The listener stays up across KISS reconnects. The graph snapshot is published
when the first modem session starts and updated for each new session. Export
the latest snapshot using RustRadio's `rustradio-dot` tool with `unstable` enabled.

```sh
rustradio-dot http://127.0.0.1:50051 > graph.dot
dot -Tsvg graph.dot -o graph.svg
```

A build without `unstable` logs an error and continues if `grpc_listen` is set.
