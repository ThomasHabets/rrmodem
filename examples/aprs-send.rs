//! Interactively send APRS messages through an rrmodem TCP KISS listener.

use std::io::{Read, Write};
use std::net::TcpStream;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use rax25::Callsign;
use rustyline::{DefaultEditor, ExternalPrinter, error::ReadlineError};

#[derive(Parser)]
#[command(about = "Interactively send APRS messages over TCP KISS")]
struct Opt {
    /// Source station callsign, optionally with an SSID.
    #[arg(long, short = 's')]
    from: Callsign,

    /// TCP address of rrmodem's KISS listener.
    #[arg(long, default_value = "[::1]:7878")]
    kiss_address: String,

    /// Logical KISS port configured in rrmodem.
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=15))]
    port: u8,

    /// Print received packets multiline (many many lines)
    #[arg(long)]
    multiline: bool,
}

fn frame(port: u8, from: impl Into<Callsign>, line: &str) -> Result<Vec<u8>> {
    let (recipient, message) = line
        .trim_start()
        .split_once(char::is_whitespace)
        .context("enter a recipient callsign followed by a message")?;
    let recipient = Callsign::new(recipient).context("invalid recipient callsign")?;
    let message = message.trim_start();
    ensure!(
        (1..=67).contains(&message.len())
            && message.bytes().all(|byte| {
                (b' '..=b'~').contains(&byte) && !matches!(byte, b'|' | b'~' | b'{')
            }),
        "message must contain 1 to 67 printable ASCII characters, excluding |, ~, and {{"
    );

    let station = pdn_aprs::Station::new(&from.into().to_string())?;
    let packet = station.message(recipient.call(), message).build()?;
    let mut frame = rax25::escape(&packet.to_ax25()?);
    let command = port << 4;
    if command == 0xc0 {
        frame[1] = 0xdb;
        frame.insert(2, 0xdc);
    } else {
        frame[1] = command;
    }
    Ok(frame)
}

fn connect(addr: impl std::net::ToSocketAddrs + std::fmt::Display) -> Result<TcpStream> {
    TcpStream::connect(&addr).with_context(|| format!("connecting to KISS listener {}", addr))
}

/// Read KISS frames across TCP chunk boundaries and resynchronize at FEND.
fn receive(
    mut stream: impl Read,
    mut print: impl FnMut(String),
    multiline: bool,
) -> std::io::Result<()> {
    const MAX_FRAME: usize = 10_000;
    let mut frame = Vec::new();
    let mut in_frame = false;
    let mut buffer = [0; 4096];
    loop {
        let count = match stream.read(&mut buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            return Ok(());
        }
        for &byte in &buffer[..count] {
            if byte == 0xc0 {
                if in_frame && !frame.is_empty() {
                    match rax25::unescape(&frame) {
                        Ok(data) if !data.is_empty() && data[0] & 0xf == 0 => {
                            let port = data[0] >> 4;
                            match pdn_aprs::Packet::decode_ax25(
                                &data[1..],
                                //pdn_aprs::ParseOptions::default(),
                                pdn_aprs::ParseOptions::LENIENT,
                            ) {
                                Ok(packet) => {
                                    if multiline {
                                        print(format!("RX port {port}: {packet:#?}"))
                                    } else {
                                        println!("{:?}", &data[1..]);
                                        print(format!("RX port {port}: {packet:?}"))
                                    }
                                }
                                Err(error) => print(format!(
                                    "RX port {port}: {error}, bytes {:02x?}",
                                    &data[1..]
                                )),
                            }
                        }
                        Ok(_) => {} // KISS control messages are not packets.
                        Err(error) => print(format!("Invalid KISS frame: {error}")),
                    }
                }
                frame.clear();
                in_frame = true;
            } else if in_frame {
                if frame.len() == MAX_FRAME {
                    in_frame = false;
                    frame.clear();
                } else {
                    frame.push(byte);
                }
            }
        }
    }
}

fn main() -> Result<()> {
    let opt = Opt::parse();
    let mut stream = connect(&opt.kiss_address)?;
    // The reader can end the process while readline owns the terminal.
    #[cfg(unix)]
    let terminal_mode = nix::sys::termios::tcgetattr(std::io::stdin()).ok();
    let config = rustyline::Config::builder().bracketed_paste(false).build();
    let mut editor = DefaultEditor::with_config(config).context("initializing the APRS prompt")?;
    let mut printer = editor.create_external_printer().ok();
    let reader = stream
        .try_clone()
        .context("opening the KISS receive path")?;
    std::thread::spawn(move || {
        let mut print = |line: String| {
            if let Some(printer) = &mut printer
                && printer.print(format!("{line}\n")).is_ok()
            {
                return;
            }
            eprintln!("{line}");
        };
        let (status, message) = match receive(reader, &mut print, opt.multiline) {
            Ok(()) => (0, "KISS connection closed by peer".to_owned()),
            Err(error) => (1, format!("KISS connection lost: {error}")),
        };
        #[cfg(unix)]
        if let Some(mode) = terminal_mode
            && let Err(error) = nix::sys::termios::tcsetattr(
                std::io::stdin(),
                nix::sys::termios::SetArg::TCSANOW,
                &mode,
            )
        {
            eprintln!("Could not restore terminal settings: {error}");
        }
        // Write synchronously because the prompt may never drain its printer queue.
        eprintln!("\n{message}");
        std::process::exit(status);
    });
    loop {
        match editor.readline("aprs> ") {
            Ok(line) if line.trim().is_empty() => {}
            Ok(line) => {
                editor.add_history_entry(line.as_str())?;
                match frame(opt.port, opt.from.clone(), &line) {
                    Ok(frame) => {
                        stream.write_all(&frame).with_context(|| {
                            format!("writing APRS frame to {}", opt.kiss_address)
                        })?;
                        println!("Frame written to KISS socket");
                    }
                    Err(error) => eprintln!("{error:#}"),
                }
            }
            Err(ReadlineError::Interrupted | ReadlineError::Eof) => return Ok(()),
            Err(error) => return Err(error).context("reading an APRS message"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rax25::{Addr, Packet, PacketType, PollFinal};
    use std::net::TcpListener;
    use std::time::Duration;

    const ARGS: [&str; 3] = ["aprs-send", "--from", "m0abc-7"];
    const LINE: &str = "m0xyz-9   Hello world";

    #[test]
    fn sends_two_aprs_frames_on_one_connection() -> Result<()> {
        let mut args = Opt::try_parse_from(ARGS)?;
        assert_eq!(args.port, 0);
        assert_eq!(args.kiss_address, "[::1]:7878");
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        args.kiss_address = listener.local_addr()?.to_string();
        let mut sender = connect(&args.kiss_address)?;

        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let outgoing = frame(args.port, args.from.clone(), LINE)?;
        sender.write_all(&outgoing)?;
        let mut bytes = vec![0; outgoing.len()];
        stream.read_exact(&mut bytes)?;
        assert_eq!(bytes.first(), Some(&0xc0));
        assert_eq!(bytes.last(), Some(&0xc0));
        let decoded = rax25::unescape(&bytes[1..bytes.len() - 1])?;
        assert_eq!(decoded[0], 0);
        assert_eq!(Addr::parse(&decoded[1..8])?.call(), "APZ001");
        assert_eq!(Addr::parse(&decoded[8..15])?.call(), "M0ABC-7");
        assert_eq!(decoded[15], 0x03);
        assert_eq!(&decoded[17..], b":M0XYZ-9  :Hello world");
        let packet = Packet::parse(&decoded[1..], None)?;
        let PacketType::Ui(ui) = packet.packet_type() else {
            panic!("expected AX.25 UI frame");
        };
        assert_eq!(ui.pid, 0xf0);
        assert_eq!(ui.push, PollFinal::Clear);

        let outgoing = frame(args.port, args.from.clone(), "M0DEST-1 Second message")?;
        sender.write_all(&outgoing)?;
        bytes.resize(outgoing.len(), 0);
        stream.read_exact(&mut bytes)?;
        assert_eq!(bytes, outgoing);
        Ok(())
    }

    #[test]
    fn escapes_port_twelve_command() -> Result<()> {
        let args = Opt::try_parse_from(ARGS.into_iter().chain(["--port", "12"]))?;
        let frame = frame(args.port, args.from, LINE)?;
        assert_eq!(&frame[..3], &[0xc0, 0xdb, 0xdc]);
        assert_eq!(rax25::unescape(&frame[1..frame.len() - 1])?[0], 0xc0);
        Ok(())
    }

    #[test]
    fn rejects_invalid_input() -> Result<()> {
        assert!(Opt::try_parse_from(["aprs-send", "--from", "M0ABC-16"]).is_err());
        assert!(Opt::try_parse_from(ARGS.into_iter().chain(["--port", "16"])).is_err());

        let args = Opt::try_parse_from(ARGS)?;
        assert!(frame(args.port, args.from.clone(), "M0XYZ-16 Hello").is_err());
        assert!(frame(args.port, args.from.clone(), "M0XYZ-9").is_err());
        for message in ["", "two\nlines", "café", "|", "~", "{"] {
            assert!(frame(args.port, args.from.clone(), &format!("M0XYZ-9 {message}")).is_err());
        }
        assert!(
            frame(
                args.port,
                args.from.clone(),
                &format!("M0XYZ-9 {}", "a".repeat(67))
            )
            .is_ok()
        );
        assert!(
            frame(
                args.port,
                args.from.clone(),
                &format!("M0XYZ-9 {}", "a".repeat(68))
            )
            .is_err()
        );
        Ok(())
    }
}
