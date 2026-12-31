//! Minimal static test peer talking `HELLO` / `SOUND ON` / `SOUND OFF` over
//! `/run/nac-launcher/window.sock` for `tests/sound_live.rs`.
//!
//! Usage:
//! - `sound_test_peer <app-id> hold <stop_file>`: sends `HELLO <id>` + `SOUND ON`, prints
//!   `SOUND_PLAYING`, `SOUND_PAUSED`, or `SOUND_LOST`, holds until `<stop_file>` exists (or
//!   `SOUND LOST` / EOF arrives, with a 30 s safety cap), then sends `SOUND OFF` and exits 0.
//! - `sound_test_peer <app-id> corked <stop_file>`: opens a corked PulseAudio playback stream
//!   on `/var/run/pulse/native` with client property `application.process.binary=internet`,
//!   prints `PULSE_CORKED`, then behaves like `hold`.
//! - `sound_test_peer <app-id> try`: sends `HELLO <id>` + `SOUND ON`, prints the first reply
//!   (`SOUND_PLAYING`, `SOUND_PAUSED`, or `SOUND_LOST`), and exits 0.

#[cfg(unix)]
fn open_corked_pulse_stream() -> Result<std::os::unix::net::UnixStream, String> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    fn put_u32(b: &mut Vec<u8>, v: u32) {
        b.push(b'L');
        b.extend_from_slice(&v.to_be_bytes());
    }
    fn put_bool(b: &mut Vec<u8>, v: bool) {
        b.push(if v { b'1' } else { b'0' });
    }
    fn put_proplist(b: &mut Vec<u8>, props: &[(&str, &str)]) {
        b.push(b'P');
        for &(k, v) in props {
            b.push(b't');
            b.extend_from_slice(k.as_bytes());
            b.push(0);
            let val = format!("{v}\0");
            put_u32(b, val.len() as u32);
            b.push(b'x');
            b.extend_from_slice(&(val.len() as u32).to_be_bytes());
            b.extend_from_slice(val.as_bytes());
        }
        b.push(b'N');
    }
    fn send_cmd(s: &mut UnixStream, payload: &[u8]) -> Result<(), String> {
        let mut hdr = [0u8; 20];
        hdr[0..4].copy_from_slice(&(payload.len() as u32).to_be_bytes());
        hdr[4..8].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        s.write_all(&hdr).and_then(|()| s.write_all(payload)).map_err(|e| format!("write: {e}"))?;
        let mut rhdr = [0u8; 20];
        s.read_exact(&mut rhdr).map_err(|e| format!("read hdr: {e}"))?;
        let rlen = u32::from_be_bytes(rhdr[0..4].try_into().unwrap()) as usize;
        let mut rbuf = vec![0u8; rlen];
        s.read_exact(&mut rbuf).map_err(|e| format!("read body: {e}"))?;
        // PA_COMMAND_REPLY == 2 ('L' + u32(2))
        if rbuf.len() < 5
            || rbuf[0] != b'L'
            || u32::from_be_bytes(rbuf[1..5].try_into().unwrap()) != 2
        {
            return Err(format!("PulseAudio command rejected (len={rlen})"));
        }
        Ok(())
    }

    let mut pa = UnixStream::connect("/var/run/pulse/native")
        .map_err(|e| format!("connect /var/run/pulse/native: {e}"))?;
    let _ = pa.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = pa.set_write_timeout(Some(Duration::from_secs(5)));

    // 1. PA_COMMAND_AUTH (8), protocol version 15, 256-byte zero cookie.
    let mut auth = Vec::new();
    put_u32(&mut auth, 8);
    put_u32(&mut auth, 1);
    put_u32(&mut auth, 15);
    auth.push(b'x');
    auth.extend_from_slice(&256u32.to_be_bytes());
    auth.extend_from_slice(&[0u8; 256]);
    send_cmd(&mut pa, &auth).map_err(|e| format!("auth: {e}"))?;

    // 2. PA_COMMAND_SET_CLIENT_NAME (9) with application.process.binary=internet.
    let mut cname = Vec::new();
    put_u32(&mut cname, 9);
    put_u32(&mut cname, 2);
    put_proplist(
        &mut cname,
        &[("application.name", "sound_test_peer"), ("application.process.binary", "internet")],
    );
    send_cmd(&mut pa, &cname).map_err(|e| format!("cname: {e}"))?;

    // 3. PA_COMMAND_CREATE_PLAYBACK_STREAM (3) with corked=true (PA_STREAM_START_CORKED), v15.
    let mut create = Vec::new();
    put_u32(&mut create, 3);
    put_u32(&mut create, 3);
    // sample_spec: S16LE (3), 2 channels, 48000 Hz
    create.push(b'a');
    create.push(3);
    create.push(2);
    create.extend_from_slice(&48_000u32.to_be_bytes());
    // channel_map: 2 channels (FRONT_LEFT=1, FRONT_RIGHT=2)
    create.push(b'm');
    create.push(2);
    create.push(1);
    create.push(2);
    put_u32(&mut create, 0xFFFF_FFFF); // default sink index
    create.push(b'N'); // default sink name (NULL)
    put_u32(&mut create, 0xFFFF_FFFF); // maxlength
    put_bool(&mut create, true); // corked = true!
    put_u32(&mut create, 0xFFFF_FFFF); // tlength
    put_u32(&mut create, 0xFFFF_FFFF); // prebuf
    put_u32(&mut create, 0xFFFF_FFFF); // minreq
    put_u32(&mut create, 0); // syncid
    // cvolume: 2 channels, PA_VOLUME_NORM (0x10000)
    create.push(b'v');
    create.push(2);
    create.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    create.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    for _ in 0..9 {
        put_bool(&mut create, false); // no_remap..adjust_latency
    }
    put_proplist(&mut create, &[("media.name", "corked-tone")]);
    for _ in 0..5 {
        put_bool(&mut create, false); // volume_set..fail_on_suspend
    }
    send_cmd(&mut pa, &create).map_err(|e| format!("create: {e}"))?;
    Ok(pa)
}

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    use std::env;
    use std::io::{self, BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::process::ExitCode;
    use std::time::{Duration, Instant};

    use nac_app::runtime::handover::{ClientMsg, ServerMsg, WINDOW_SOCK_PATH};

    let args: Vec<String> = env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: {} <app-id> <hold <stop_file> | try>", args[0]);
        return ExitCode::FAILURE;
    }
    let id = &args[1];
    let mode = args[2].as_str();
    let stop_file = args.get(3).map(String::as_str);

    let _pa_guard = if mode == "corked" {
        match open_corked_pulse_stream() {
            Ok(pa) => {
                println!("PULSE_CORKED");
                let _ = io::stdout().flush();
                Some(pa)
            }
            Err(err) => {
                eprintln!("open_corked_pulse_stream: {err}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    let mut stream = match UnixStream::connect(WINDOW_SOCK_PATH) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("connect {WINDOW_SOCK_PATH}: {err}");
            return ExitCode::FAILURE;
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let hello = ClientMsg::Hello { id: id.clone(), had_window: false }.encode();
    if stream.write_all(&hello).is_err() || stream.write_all(&ClientMsg::SoundOn.encode()).is_err()
    {
        eprintln!("write failed");
        return ExitCode::FAILURE;
    }

    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut line = String::new();
    let got_sound = loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                println!("SOUND_EOF");
                let _ = io::stdout().flush();
                return ExitCode::SUCCESS;
            }
            Ok(_) => match ServerMsg::parse(&line) {
                Some(ServerMsg::SoundPlaying) => {
                    println!("SOUND_PLAYING");
                    let _ = io::stdout().flush();
                    break true;
                }
                Some(ServerMsg::SoundPaused) => {
                    println!("SOUND_PAUSED");
                    let _ = io::stdout().flush();
                    break true;
                }
                Some(ServerMsg::SoundLost) => {
                    println!("SOUND_LOST");
                    let _ = io::stdout().flush();
                    break false;
                }
                _ => continue,
            },
            Err(err) => {
                eprintln!("read failed: {err}");
                return ExitCode::FAILURE;
            }
        }
    };

    if mode == "try" || !got_sound {
        if got_sound {
            let _ = stream.write_all(&ClientMsg::SoundOff.encode());
        }
        return ExitCode::SUCCESS;
    }

    let deadline = Instant::now() + Duration::from_secs(30);
    let _ = reader.get_ref().set_read_timeout(Some(Duration::from_millis(50)));
    while Instant::now() < deadline {
        if let Some(p) = stop_file
            && Path::new(p).exists()
        {
            break;
        }
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                println!("SOUND_EOF");
                let _ = io::stdout().flush();
                return ExitCode::SUCCESS;
            }
            Ok(_) => match ServerMsg::parse(&line) {
                Some(ServerMsg::SoundPlaying) => {
                    println!("SOUND_PLAYING");
                    let _ = io::stdout().flush();
                }
                Some(ServerMsg::SoundPaused) => {
                    println!("SOUND_PAUSED");
                    let _ = io::stdout().flush();
                }
                Some(ServerMsg::SoundLost) => {
                    println!("SOUND_LOST");
                    let _ = io::stdout().flush();
                    return ExitCode::SUCCESS;
                }
                _ => {}
            },
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => {
                println!("SOUND_EOF");
                let _ = io::stdout().flush();
                return ExitCode::SUCCESS;
            }
        }
    }

    let _ = stream.write_all(&ClientMsg::SoundOff.encode());
    println!("SOUND_OFF_SENT");
    let _ = io::stdout().flush();
    ExitCode::SUCCESS
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::SUCCESS
}
