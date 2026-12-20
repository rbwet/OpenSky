#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("opensky-host only runs on macOS.");
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    cli::main()
}

#[cfg(target_os = "macos")]
mod cli {
    use anyhow::{bail, Context, Result};
    use clap::{Parser, ValueEnum};
    use opensky_codec::RateControl;
    use opensky_host::{config, server, HostConfig, SharedStatus, SourceKind, Status};
    use opensky_mac::cg;
    use opensky_transport::{CongestionControl, Identity, PrivateDir, Tuning};
    use std::net::{IpAddr, SocketAddr};
    use std::path::PathBuf;
    use std::sync::Arc;
    use tokio::sync::watch;

    #[derive(Clone, Copy, Debug, ValueEnum)]
    enum SourceArg {
        Screen,
        Test,
    }

    #[derive(Clone, Copy, Debug, ValueEnum)]
    enum RateControlArg {
        LowLatency,
        Classic,
    }

    #[derive(Clone, Copy, Debug, ValueEnum)]
    enum CongestionArg {
        Bbr,
        Cubic,
    }

    /// Longest the process waits for the server to shut down cleanly on exit.
    const EXIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

    /// OpenSky host: stream this Mac's screen with minimal latency.
    #[derive(Parser, Debug)]
    #[command(version, about)]
    struct Args {
        /// Address to listen on.
        #[arg(long, default_value = "0.0.0.0")]
        bind: IpAddr,
        /// UDP port to listen on.
        #[arg(long, default_value_t = opensky_protocol::DEFAULT_PORT)]
        port: u16,
        /// What to stream. `test` is a synthetic animation that needs no Screen
        /// Recording permission. Remote input is off with `test` unless
        /// --test-input is given: otherwise a client would be controlling the
        /// real desktop while looking at a synthetic picture.
        #[arg(long, value_enum, default_value_t = SourceArg::Screen)]
        source: SourceArg,
        /// With --source test, inject remote input into the real desktop anyway.
        #[arg(long)]
        test_input: bool,
        /// Native size of the synthetic source, WIDTHxHEIGHT.
        #[arg(long, default_value = "1920x1080")]
        test_size: String,
        /// Run without the menu-bar UI (for SSH sessions and scripts).
        #[arg(long)]
        headless: bool,
        /// VideoToolbox rate controller.
        #[arg(long, value_enum, default_value_t = RateControlArg::LowLatency)]
        rate_control: RateControlArg,
        /// Floor for the adaptive bitrate.
        #[arg(long, default_value_t = 500)]
        min_bitrate_kbps: u32,
        /// Bitrate a session starts at before adapting.
        #[arg(long, default_value_t = 6_000)]
        start_bitrate_kbps: u32,
        /// Ceiling for the adaptive bitrate, whatever the client asks for.
        #[arg(long, default_value_t = 50_000)]
        max_bitrate_kbps: u32,
        /// Highest frame rate a client may request.
        #[arg(long, default_value_t = 120)]
        max_fps: u32,
        /// ScreenCaptureKit queue depth (frames it may hold for us).
        #[arg(long, default_value_t = 3)]
        queue_depth: u32,
        /// Insert a keyframe every N seconds. Default: only when the client needs one.
        #[arg(long)]
        keyframe_interval: Option<u32>,
        /// Ignore remote keyboard and mouse input.
        #[arg(long)]
        no_input: bool,
        /// Refuse microphone passthrough.
        #[arg(long)]
        no_mic: bool,
        /// Output device (name substring) the client's microphone is played into.
        #[arg(long, default_value = "BlackHole")]
        mic_device: String,
        /// Jitter cushion for the client's microphone, in milliseconds.
        #[arg(long, default_value_t = 10)]
        mic_buffer_ms: u32,
        /// QUIC congestion controller.
        #[arg(long, value_enum, default_value_t = CongestionArg::Bbr)]
        congestion: CongestionArg,
        /// Where the host identity and pairing token live.
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Generate a new pairing token and exit. A host that is already
        /// running keeps accepting the old token until it is restarted.
        #[arg(long)]
        reset_token: bool,
        /// Print the pairing token and the full connect command, then exit.
        /// (They are not printed at normal start-up: the token is a credential
        /// and has no business in logs or scrollback.)
        #[arg(long)]
        print_pairing: bool,
        /// List capturable displays and exit.
        #[arg(long)]
        list_displays: bool,
        /// List audio output devices (candidates for --mic-device) and exit.
        #[arg(long)]
        list_audio: bool,
    }

    fn parse_size(s: &str) -> Result<(u32, u32)> {
        let (w, h) = s.split_once(['x', 'X']).with_context(|| format!("expected WIDTHxHEIGHT, got {s:?}"))?;
        let (w, h): (u32, u32) = (w.trim().parse()?, h.trim().parse()?);
        if !(320..=7680).contains(&w) || !(200..=4320).contains(&h) {
            bail!("size {w}x{h} is out of range");
        }
        Ok((w, h))
    }

    fn host_name() -> String {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is valid for its length; gethostname NUL-terminates on success.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len() - 1) };
        if rc != 0 {
            return "mac".to_owned();
        }
        let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    }

    pub fn main() -> Result<()> {
        let args = Args::parse();
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
            .with_writer(std::io::stderr)
            .init();

        if args.list_audio {
            for name in opensky_audio::output_device_names() {
                println!("{name}");
            }
            return Ok(());
        }
        if args.list_displays {
            for d in opensky_capture::list_displays()? {
                println!(
                    "{}: {}x{} points, {}x{} pixels{}",
                    d.index, d.width, d.height, d.pixel_width, d.pixel_height,
                    if d.is_main { " (main)" } else { "" }
                );
            }
            return Ok(());
        }
        if args.min_bitrate_kbps == 0 || args.min_bitrate_kbps > args.max_bitrate_kbps {
            bail!("--min-bitrate-kbps must be non-zero and no greater than --max-bitrate-kbps");
        }

        let state_path = config::state_dir(args.state_dir.clone())?;
        let state = PrivateDir::open_or_create(&state_path)
            .with_context(|| format!("preparing the state directory {}", state_path.display()))?;
        let identity = Identity::load_or_generate(&state).context("loading the host identity")?;
        let token = if args.reset_token { config::reset_token(&state)? } else { config::load_or_create_token(&state)? };
        let fingerprint = identity.fingerprint();
        let name = host_name();

        // The token authorises viewing and controlling this Mac. It is shown
        // only on explicit request (here, or via the menu bar's copy items).
        let connect_command = format!("opensky {name}:{} --token {token} --fingerprint {fingerprint}", args.port);
        let cfg_token = token.clone();
        if args.reset_token {
            // The token is read once at start-up, so replacing the file does
            // nothing to a host that is already running — and saying
            // "regenerated" while one keeps honouring the old token would be
            // dangerously misleading to someone revoking a leaked credential.
            println!("A new pairing token has been generated.");
            println!("IMPORTANT: a host that is already running still accepts the OLD token, and any client");
            println!("connected to it stays connected. Quit that host now, then start it again.");
            println!();
        }
        if args.print_pairing || args.reset_token {
            println!("fingerprint  {fingerprint}");
            println!("token        {token}");
            println!("connect with {connect_command}");
            println!("\n(Tip: `export OPENSKY_TOKEN=...` on the client instead of --token keeps it out of process listings.)");
            return Ok(());
        }
        println!("OpenSky host {}", env!("CARGO_PKG_VERSION"));
        println!("  fingerprint  {fingerprint}");
        println!("  pairing      run `opensky-host --print-pairing`{}", if args.headless { "" } else { " or use the menu bar's \"Copy Connect Command\"" });

        let source = match args.source {
            SourceArg::Screen => SourceKind::Screen,
            SourceArg::Test => SourceKind::Test,
        };
        if source == SourceKind::Screen && !cg::has_screen_capture_access() {
            cg::request_screen_capture_access();
            tracing::warn!(
                "Screen Recording permission is not granted; clients will be refused until it is. \
                 Enable it in System Settings → Privacy & Security → Screen & System Audio Recording, then restart."
            );
        }
        // With the synthetic source the client cannot see the real desktop, so
        // letting it type and click there is off unless explicitly asked for.
        let allow_input = !args.no_input && (source == SourceKind::Screen || args.test_input);
        if source == SourceKind::Test && !args.no_input && !args.test_input {
            tracing::info!("synthetic source: remote input is disabled (pass --test-input to inject into the real desktop)");
        }
        if allow_input && !cg::has_accessibility_access() {
            cg::request_accessibility_access();
            tracing::warn!(
                "Accessibility permission is not granted; remote keyboard and mouse input will be ignored. \
                 Enable it in System Settings → Privacy & Security → Accessibility, then restart."
            );
        }

        let tuning = Tuning {
            congestion: match args.congestion {
                CongestionArg::Bbr => CongestionControl::Bbr,
                CongestionArg::Cubic => CongestionControl::Cubic,
            },
            ..Tuning::default()
        };
        let cfg = Arc::new(HostConfig {
            token,
            host_name: name,
            source,
            test_size: parse_size(&args.test_size)?,
            test_frame_limit: None,
            rate_control: match args.rate_control {
                RateControlArg::LowLatency => RateControl::LowLatency,
                RateControlArg::Classic => RateControl::Classic,
            },
            min_bitrate_bps: args.min_bitrate_kbps.saturating_mul(1000),
            start_bitrate_bps: args.start_bitrate_kbps.saturating_mul(1000),
            max_bitrate_bps: args.max_bitrate_kbps.saturating_mul(1000),
            max_fps: args.max_fps.clamp(1, 240),
            queue_depth: args.queue_depth.clamp(1, 8),
            keyframe_interval_s: args.keyframe_interval.filter(|s| *s > 0),
            allow_input,
            allow_mic: !args.no_mic,
            mic_device: args.mic_device.clone(),
            mic_buffer_us: args.mic_buffer_ms.clamp(2, 200) * 1000,
            tuning: tuning.clone(),
            input_observer: None,
        });

        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("opensky-net").enable_all().build()?;
        let addr = SocketAddr::new(args.bind, args.port);
        let endpoint = {
            let _guard = runtime.enter();
            opensky_transport::server_endpoint(addr, &identity, &tuning)?
        };
        let listening = endpoint.local_addr()?.to_string();
        println!("  listening    {listening} (udp)");
        let status: SharedStatus = Arc::new(parking_lot::Mutex::new(Status { listening, client: None }));

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let serve = runtime.spawn(server::serve(endpoint, cfg, status.clone(), shutdown_rx));
        if args.headless {
            // Wait for Ctrl-C, then shut down cleanly.
            return runtime.block_on(async {
                let _ = tokio::signal::ctrl_c().await;
                tracing::info!("shutting down");
                let _ = shutdown_tx.send(true);
                serve.await??;
                anyhow::Ok(())
            });
        }

        // Menu-bar mode: AppKit owns the main thread. Both ways out — Ctrl-C
        // from a terminal and Quit from the menu — stop the server and wait
        // for it to finish before the process exits, so a session is always
        // torn down properly and no key or button is left held on this Mac.
        let serve = Arc::new(tokio::sync::Mutex::new(Some(serve)));
        async fn stop_server(shutdown: watch::Sender<bool>, serve: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<anyhow::Result<()>>>>>) {
            let _ = shutdown.send(true);
            // The lock is held while waiting, so if both exit paths fire at
            // once the second one waits here for the first to finish instead
            // of finding nothing to wait for and exiting early.
            let mut guard = serve.lock().await;
            let Some(task) = guard.take() else { return };
            // The server gives a session 10 s to stop; allow a little more
            // than that before giving up on a clean exit.
            if tokio::time::timeout(EXIT_TIMEOUT, task).await.is_err() {
                tracing::error!("the server did not shut down within {EXIT_TIMEOUT:?}; exiting anyway");
            }
            drop(guard);
        }
        {
            let (shutdown, serve) = (shutdown_tx.clone(), serve.clone());
            runtime.spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    tracing::info!("shutting down");
                    stop_server(shutdown, serve).await;
                    std::process::exit(0);
                }
            });
        }
        let handle = runtime.handle().clone();
        opensky_host::menubar::run(opensky_host::menubar::MenuModel {
            status,
            connect_command,
            token: cfg_token,
            fingerprint: fingerprint.to_string(),
            needs_screen_recording: source == SourceKind::Screen,
            on_quit: Box::new(move || handle.block_on(stop_server(shutdown_tx.clone(), serve.clone()))),
        });
        Ok(())
    }
}
