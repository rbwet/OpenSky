#[cfg(not(target_os = "macos"))]
fn main() {
    // The transport, protocol and input layers are portable; what is missing
    // elsewhere is a hardware decoder + presenter backend.
    eprintln!("The OpenSky client currently requires macOS (VideoToolbox decode). Other platforms are not implemented yet.");
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
fn main() {
    if let Err(e) = app::main() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "macos")]
mod app {
    use anyhow::{bail, Context, Result};
    use clap::{Parser, ValueEnum};
    use opensky_audio::MicConfig;
    use opensky_client::keys::hid_usage;
    use opensky_client::known_hosts::KnownHosts;
    use opensky_client::present_mac::LayerPresenter;
    use opensky_client::session::{probe_host, ClientConfig, Event, NullPresenter, Presenter, Session};
    use opensky_client::view;
    use opensky_protocol::input::{InputEvent, MouseButton};
    use opensky_protocol::msg::{Codec, StreamRequest};
    use opensky_transport::{parse_fingerprint, CongestionControl, Fingerprint, Tuning};
    use std::collections::HashSet;
    use std::io::{IsTerminal, Write};
    use std::net::{SocketAddr, ToSocketAddrs};
    use std::sync::Arc;
    use std::time::Duration;
    use winit::application::ApplicationHandler;
    use winit::dpi::LogicalSize;
    use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
    use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
    use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
    use winit::platform::macos::EventLoopBuilderExtMacOS;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::{Fullscreen, Window, WindowId};

    #[derive(Clone, Copy, Debug, ValueEnum)]
    enum CodecArg {
        H264,
        Hevc,
    }

    #[derive(Clone, Copy, Debug, ValueEnum)]
    enum CongestionArg {
        Bbr,
        Cubic,
    }

    /// OpenSky client: view and control a Mac running opensky-host.
    ///
    /// While the window has focus every key goes to the remote Mac, including
    /// ⌘Q. Local shortcuts all use ⌃⌥⇧: Q quits, F toggles full screen.
    // Deliberately not `Debug`: it holds the pairing token.
    #[derive(Parser)]
    #[command(name = "opensky", version, about)]
    struct Args {
        /// Host to connect to: `name`, `name:port` or an IP address.
        host: Option<String>,
        /// Pairing token (from `opensky-host --print-pairing`). Visible to
        /// other users in process listings and kept in shell history: prefer
        /// --token-file, the OPENSKY_TOKEN environment variable, or simply
        /// omit it to be asked (without echo).
        #[arg(long, env = "OPENSKY_TOKEN", hide_env_values = true)]
        token: Option<String>,
        /// Read the pairing token from this file (first line).
        #[arg(long, conflicts_with = "token")]
        token_file: Option<std::path::PathBuf>,
        /// The host's certificate fingerprint (printed by the host). If omitted,
        /// the fingerprint remembered from a previous connection is used; on
        /// first contact you are asked to confirm it.
        #[arg(long)]
        fingerprint: Option<String>,
        #[arg(long, value_enum, default_value_t = CodecArg::H264)]
        codec: CodecArg,
        /// Frames per second to request.
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// Largest stream to request, WIDTHxHEIGHT. The host scales its display to fit.
        #[arg(long, default_value = "1920x1200")]
        max_size: String,
        /// Ceiling for the host's adaptive bitrate.
        #[arg(long, default_value_t = 20_000)]
        bitrate_kbps: u32,
        /// Which of the host's displays to show (see `opensky-host --list-displays`).
        #[arg(long)]
        display: Option<u32>,
        /// Do not draw the remote pointer into the video.
        #[arg(long)]
        no_remote_cursor: bool,
        /// Keep the local pointer visible over the window.
        #[arg(long)]
        local_cursor: bool,
        /// Watch only: send no keyboard or mouse input.
        #[arg(long)]
        view_only: bool,
        /// Send this machine's microphone to the host.
        #[arg(long)]
        mic: bool,
        /// Microphone to use (name substring). Default: the system default input.
        #[arg(long)]
        mic_device: Option<String>,
        /// Microphone packet duration in milliseconds: 2.5, 5, 10 or 20.
        #[arg(long, default_value = "5")]
        mic_frame_ms: String,
        /// Start in full screen.
        #[arg(long)]
        fullscreen: bool,
        /// No window: connect, decode and print latency statistics.
        #[arg(long)]
        headless: bool,
        /// Exit after this many seconds (for scripted measurements).
        #[arg(long)]
        duration: Option<u64>,
        /// Print the once-a-second statistics line to the terminal as well as the window title.
        #[arg(long)]
        stats: bool,
        /// Diagnostic: when --duration expires, save a PNG of the client's own
        /// window (what the compositor is actually showing) to this path.
        #[arg(long, hide = true)]
        debug_capture_window: Option<std::path::PathBuf>,
        #[arg(long, value_enum, default_value_t = CongestionArg::Bbr)]
        congestion: CongestionArg,
        /// Name shown on the host. Default: this machine's host name.
        #[arg(long)]
        name: Option<String>,
        /// List microphones and exit.
        #[arg(long)]
        list_audio: bool,
    }

    fn parse_size(s: &str) -> Result<(u32, u32)> {
        let (w, h) = s.split_once(['x', 'X']).with_context(|| format!("expected WIDTHxHEIGHT, got {s:?}"))?;
        Ok((w.trim().parse()?, h.trim().parse()?))
    }

    fn local_name() -> String {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is valid for its length.
        let rc = unsafe { libc_gethostname(buf.as_mut_ptr() as *mut std::ffi::c_char, buf.len() - 1) };
        if rc != 0 {
            return "opensky-client".into();
        }
        let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    }

    extern "C" {
        #[link_name = "gethostname"]
        fn libc_gethostname(name: *mut std::ffi::c_char, len: usize) -> std::ffi::c_int;
    }

    /// Splits `host[:port]`, tolerating bracketed IPv6 literals.
    fn split_host_port(target: &str) -> (String, u16) {
        let default = opensky_protocol::DEFAULT_PORT;
        if let Some(rest) = target.strip_prefix('[') {
            if let Some((addr, tail)) = rest.split_once(']') {
                let port = tail.strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(default);
                return (addr.to_owned(), port);
            }
        }
        match target.rsplit_once(':') {
            // A single colon separates host and port; more than one is a bare IPv6 address.
            Some((host, port)) if !host.contains(':') => match port.parse() {
                Ok(port) => (host.to_owned(), port),
                Err(_) => (target.to_owned(), default),
            },
            _ => (target.to_owned(), default),
        }
    }

    fn resolve(host: &str, port: u16) -> Result<SocketAddr> {
        let addrs: Vec<SocketAddr> =
            (host, port).to_socket_addrs().with_context(|| format!("could not resolve {host:?}"))?.collect();
        // Prefer IPv4: it is what LAN and Tailscale MagicDNS names usually mean.
        addrs.iter().find(|a| a.is_ipv4()).or(addrs.first()).copied().with_context(|| format!("{host:?} has no addresses"))
    }

    /// Asks the user whether to trust a host seen for the first time.
    fn confirm_on_terminal(host_key: &str, fingerprint: Fingerprint) -> bool {
        eprintln!("\nThe host {host_key} is not known yet. It presented this certificate fingerprint:\n\n    {fingerprint}\n");
        eprintln!("Compare it with the fingerprint printed by opensky-host (or shown in its menu).");
        if !std::io::stdin().is_terminal() {
            eprintln!("Not running interactively, so it cannot be confirmed here. Re-run with --fingerprint {fingerprint}");
            return false;
        }
        eprint!("Do they match? Trust this host and send it the pairing token? [y/N] ");
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer).is_ok() && matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
    }

    struct Plan {
        /// Everything but the pin, which is settled in `connect`.
        config: ClientConfig,
        /// The fingerprint to require, if one is already known.
        pin: Option<Fingerprint>,
        host_key: String,
        known_hosts: Option<KnownHosts>,
        local_cursor: bool,
        view_only: bool,
        fullscreen: bool,
        print_stats: bool,
        duration: Option<u64>,
        capture_to: Option<std::path::PathBuf>,
    }

    fn plan(args: &Args) -> Result<Plan> {
        let target = args.host.as_deref().context("no host given (try `opensky <host>`)")?;
        let token = read_token(args)?;
        let (host, port) = split_host_port(target);
        let addr = resolve(&host, port)?;
        let host_key = format!("{host}:{port}");

        // A fingerprint on the command line wins; otherwise use the one
        // remembered for this host, if any. Either way the host is remembered
        // after a successful connection.
        let kh = KnownHosts::load(&KnownHosts::default_path()?)?;
        let remembered = kh.get(&host_key);
        let pin = match &args.fingerprint {
            Some(text) => Some(parse_fingerprint(text)?),
            None => remembered,
        };
        let known_hosts = Some(kh);

        let (max_width, max_height) = parse_size(&args.max_size)?;
        let mic = if args.mic {
            let frame_us = match args.mic_frame_ms.as_str() {
                "2.5" => 2_500,
                "5" => 5_000,
                "10" => 10_000,
                "20" => 20_000,
                other => bail!("--mic-frame-ms must be 2.5, 5, 10 or 20 (got {other})"),
            };
            Some(MicConfig { device: args.mic_device.clone(), frame_us, ..MicConfig::default() })
        } else {
            None
        };
        let config = ClientConfig {
            addr,
            token,
            // Placeholder; `connect` replaces it with the real pin before use.
            pin: pin.unwrap_or(Fingerprint([0; 32])),
            drop_datagram: None,
            client_name: args.name.clone().unwrap_or_else(local_name),
            request: StreamRequest {
                codec: match args.codec {
                    CodecArg::H264 => Codec::H264,
                    CodecArg::Hevc => Codec::Hevc,
                },
                max_width,
                max_height,
                fps: args.fps.clamp(1, 240),
                max_bitrate_kbps: args.bitrate_kbps.max(100),
                show_cursor: !args.no_remote_cursor,
                display_index: args.display,
            },
            tuning: Tuning {
                congestion: match args.congestion {
                    CongestionArg::Bbr => CongestionControl::Bbr,
                    CongestionArg::Cubic => CongestionControl::Cubic,
                },
                ..Tuning::default()
            },
            mic,
        };
        Ok(Plan {
            config,
            pin,
            host_key,
            known_hosts,
            local_cursor: args.local_cursor,
            view_only: args.view_only,
            fullscreen: args.fullscreen,
            print_stats: args.stats,
            duration: args.duration,
            capture_to: args.debug_capture_window.clone(),
        })
    }

    /// Reads the pairing token from wherever it was supplied, asking for it
    /// (without echo) if it was not.
    fn read_token(args: &Args) -> Result<String> {
        let token = if let Some(token) = &args.token {
            token.clone()
        } else if let Some(path) = &args.token_file {
            let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
            text.lines().next().unwrap_or("").to_owned()
        } else if std::io::stdin().is_terminal() {
            prompt_hidden("Pairing token: ")?
        } else {
            bail!("no pairing token: pass --token-file, set OPENSKY_TOKEN, or run interactively to be asked");
        };
        let token = token.trim().to_owned();
        if token.is_empty() {
            bail!("the pairing token is empty");
        }
        Ok(token)
    }

    /// Restores the terminal's settings when dropped, however we leave.
    struct EchoOff {
        original: libc::termios,
    }

    impl EchoOff {
        /// Turns terminal echo off, or fails: a prompt advertised as hidden
        /// must never fall back to showing what is typed.
        fn engage() -> Result<Self> {
            // SAFETY: termios calls on stdin with a properly sized struct.
            unsafe {
                let mut term = std::mem::MaybeUninit::<libc::termios>::uninit();
                if libc::tcgetattr(libc::STDIN_FILENO, term.as_mut_ptr()) != 0 {
                    return Err(std::io::Error::last_os_error()).context("reading terminal settings");
                }
                let original = term.assume_init();
                let mut silent = original;
                silent.c_lflag &= !libc::ECHO;
                if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &silent) != 0 {
                    return Err(std::io::Error::last_os_error()).context("turning terminal echo off");
                }
                // Believe the terminal, not the return code: check it took effect.
                let mut check = std::mem::MaybeUninit::<libc::termios>::uninit();
                if libc::tcgetattr(libc::STDIN_FILENO, check.as_mut_ptr()) != 0 || check.assume_init().c_lflag & libc::ECHO != 0 {
                    libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &original);
                    bail!("the terminal would not turn echo off");
                }
                Ok(Self { original })
            }
        }
    }

    impl Drop for EchoOff {
        fn drop(&mut self) {
            // SAFETY: restoring settings previously read from the same descriptor.
            if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original) } != 0 {
                eprintln!("warning: could not restore terminal echo; run `stty echo` if typing stays invisible");
            }
        }
    }

    /// Prompts on the terminal with echo turned off. If echo cannot be turned
    /// off, nothing is read.
    fn prompt_hidden(prompt: &str) -> Result<String> {
        let guard = EchoOff::engage().context("cannot hide the pairing token as you type it; use --token-file instead")?;
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        let read = std::io::stdin().read_line(&mut line);
        drop(guard);
        eprintln!();
        read.context("reading the pairing token")?;
        Ok(line)
    }

    /// Connects. A host seen for the first time is handled in two steps so the
    /// token never travels to an unconfirmed host: (1) a throwaway connection
    /// learns its certificate fingerprint and is closed; (2) once the user has
    /// approved that fingerprint, a second connection is made that requires it.
    /// The user can take as long as they like over step 1½ — no connection is
    /// open, so the host's handshake deadline does not apply.
    async fn connect(plan: Plan, presenter: Box<dyn Presenter>, on_event: impl Fn(Event) + Send + Sync + 'static) -> Result<Session> {
        let Plan { mut config, pin, host_key, mut known_hosts, .. } = plan;
        // Needs remembering if we have no record of it, or the record differs
        // from a fingerprint the user gave explicitly.
        let needs_remembering = known_hosts.as_ref().is_some_and(|kh| pin.is_none() || kh.get(&host_key) != pin);
        config.pin = match pin {
            Some(pin) => pin,
            None => {
                let seen = probe_host(config.addr, &config.tuning).await.with_context(|| format!("reaching {host_key}"))?;
                let key = host_key.clone();
                // A blocking terminal read does not belong on a network worker.
                let approved = tokio::task::spawn_blocking(move || confirm_on_terminal(&key, seen)).await?;
                if !approved {
                    bail!("host identity was not accepted; nothing was sent to it");
                }
                seen
            }
        };
        let pin = config.pin;
        let session = Session::connect(config, presenter, on_event).await?;
        if needs_remembering {
            if let Some(kh) = known_hosts.as_mut() {
                match kh.remember(&host_key, pin) {
                    Ok(()) => eprintln!("Remembered {host_key}; future connections will require this fingerprint."),
                    Err(e) => eprintln!("warning: could not remember the host fingerprint: {e:#}"),
                }
            }
        }
        Ok(session)
    }

    fn describe(event: &Event) -> Option<String> {
        match event {
            Event::Stats { summary, lost, rtt_ms, host_bitrate_kbps, .. } => Some(format!(
                "{summary}  rtt {rtt_ms:.1} ms  target {:.1} Mbps{}",
                *host_bitrate_kbps as f32 / 1000.0,
                if *lost > 0 { format!("  lost {lost}") } else { String::new() }
            )),
            Event::Mic { ok: true, detail } => Some(format!("mic: {detail}")),
            Event::Mic { ok: false, detail } => Some(format!("mic unavailable: {detail}")),
            Event::Closed { reason } => Some(format!("disconnected: {reason}")),
        }
    }

    pub fn main() -> Result<()> {
        let args = Args::parse();
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
            .with_writer(std::io::stderr)
            .init();
        if args.list_audio {
            for name in opensky_audio::input_device_names() {
                println!("{name}");
            }
            return Ok(());
        }
        let plan = plan(&args)?;
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("opensky-net").enable_all().build()?;
        if args.headless {
            let duration = plan.duration;
            return runtime.block_on(run_headless(plan, duration));
        }
        run_windowed(plan, runtime)
    }

    async fn run_headless(plan: Plan, duration: Option<u64>) -> Result<()> {
        let session = connect(plan, Box::new(NullPresenter), |event| {
            if let Some(line) = describe(&event) {
                println!("{line}");
            }
        })
        .await?;
        let info = &session.info;
        println!(
            "connected to {}: {:?} {}x{} @ {} fps (input {})",
            info.host_name, info.codec, info.width, info.height, info.fps,
            if info.input_enabled { "enabled" } else { "disabled on host" }
        );
        let limit = async {
            match duration {
                Some(secs) => tokio::time::sleep(Duration::from_secs(secs)).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = session.closed() => {}
            _ = limit => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        println!("{} frames presented ({} received, {} skipped while catching up)", session.frames_presented(), session.frames_received(), session.frames_skipped());
        session.shutdown().await;
        Ok(())
    }

    enum UserEvent {
        Connected(Box<Session>),
        Failed(String),
        Session(Event),
        /// The --duration limit was reached.
        TimeUp,
    }

    struct App {
        runtime: tokio::runtime::Runtime,
        proxy: EventLoopProxy<UserEvent>,
        plan: Option<Plan>,
        local_cursor: bool,
        view_only: bool,
        fullscreen: bool,
        print_stats: bool,
        duration: Option<u64>,
        capture_to: Option<std::path::PathBuf>,
        window: Option<Arc<Window>>,
        session: Option<Box<Session>>,
        video: (u32, u32),
        pointer: (f64, f64),
        modifiers: ModifiersState,
        focused: bool,
        /// Keys whose press was used as a local shortcut. Their repeats and
        /// their release belong to us too, and must not leak to the host.
        consumed: HashSet<KeyCode>,
        exit_code: i32,
    }

    impl App {
        fn send(&self, event: InputEvent) {
            if self.view_only {
                return;
            }
            // Nothing is forwarded while another window has focus, apart from
            // letting go of whatever was held.
            if !self.focused && event != InputEvent::ReleaseAll {
                return;
            }
            if let Some(session) = &self.session {
                if session.info.input_enabled {
                    session.send_input(event);
                }
            }
        }

        fn pointer_normalized(&self) -> (f32, f32) {
            let size = self.window.as_ref().map(|w| w.inner_size()).unwrap_or_default();
            view::normalize(self.pointer, (size.width as f64, size.height as f64), self.video)
        }

        fn set_title(&self, text: &str) {
            if let Some(w) = &self.window {
                w.set_title(text);
            }
        }

        /// ⌃⌥⇧ held: the chord reserved for local shortcuts.
        fn local_chord(&self) -> bool {
            self.modifiers.control_key() && self.modifiers.alt_key() && self.modifiers.shift_key() && !self.modifiers.super_key()
        }

        fn toggle_fullscreen(&mut self) {
            if let Some(w) = &self.window {
                self.fullscreen = !self.fullscreen;
                w.set_fullscreen(self.fullscreen.then_some(Fullscreen::Borderless(None)));
            }
        }
    }

    impl ApplicationHandler<UserEvent> for App {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            if self.window.is_some() {
                return;
            }
            let attrs = Window::default_attributes().with_title("OpenSky — connecting…").with_inner_size(LogicalSize::new(960.0, 540.0));
            let window = match event_loop.create_window(attrs) {
                Ok(w) => Arc::new(w),
                Err(e) => {
                    eprintln!("error: could not create a window: {e}");
                    self.exit_code = 1;
                    event_loop.exit();
                    return;
                }
            };
            // Raw key events only; no text composition between us and the host.
            window.set_ime_allowed(false);

            let presenter = window.window_handle().ok().and_then(|h| match h.as_raw() {
                // SAFETY: winit hands out a valid NSView pointer, and `resumed`
                // runs on the main thread.
                RawWindowHandle::AppKit(h) => LayerPresenter::attach(unsafe { h.ns_view.cast::<objc2_app_kit::NSView>().as_ref() }),
                _ => None,
            });
            let Some(presenter) = presenter else {
                eprintln!("error: could not attach a video layer to the window");
                self.exit_code = 1;
                event_loop.exit();
                return;
            };
            if self.fullscreen {
                window.set_fullscreen(Some(Fullscreen::Borderless(None)));
            }
            self.window = Some(window);

            let Some(plan) = self.plan.take() else { return };
            let proxy = self.proxy.clone();
            let events = self.proxy.clone();
            self.runtime.spawn(async move {
                let result = connect(plan, Box::new(presenter), move |event| {
                    let _ = events.send_event(UserEvent::Session(event));
                })
                .await;
                let _ = proxy.send_event(match result {
                    Ok(session) => UserEvent::Connected(Box::new(session)),
                    Err(e) => UserEvent::Failed(format!("{e:#}")),
                });
            });
        }

        fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
            match event {
                UserEvent::Connected(session) => {
                    let info = session.info.clone();
                    self.video = (info.width, info.height);
                    if let Some(w) = &self.window {
                        let scale = w.scale_factor();
                        let screen = w
                            .current_monitor()
                            .map(|m| (m.size().width as f64 / m.scale_factor() * 0.9, m.size().height as f64 / m.scale_factor() * 0.85))
                            .unwrap_or((1280.0, 800.0));
                        if !self.fullscreen {
                            let (lw, lh) = view::initial_window_size(self.video, scale, screen);
                            let _ = w.request_inner_size(LogicalSize::new(lw, lh));
                        }
                        w.set_cursor_visible(self.local_cursor || !self.focused);
                    }
                    self.set_title(&format!("OpenSky — {}", info.host_name));
                    eprintln!(
                        "connected to {}: {:?} {}x{} @ {} fps{}",
                        info.host_name, info.codec, info.width, info.height, info.fps,
                        if info.input_enabled { "" } else { " (view only: the host has no Accessibility permission)" }
                    );
                    self.session = Some(session);
                    if let Some(secs) = self.duration {
                        let proxy = self.proxy.clone();
                        self.runtime.spawn(async move {
                            tokio::time::sleep(Duration::from_secs(secs)).await;
                            let _ = proxy.send_event(UserEvent::TimeUp);
                        });
                    }
                }
                UserEvent::TimeUp => {
                    if let (Some(path), Some(w)) = (&self.capture_to, &self.window) {
                        let number = w.window_handle().ok().and_then(|h| match h.as_raw() {
                            // SAFETY: valid NSView pointer, main thread.
                            RawWindowHandle::AppKit(h) => unsafe { h.ns_view.cast::<objc2_app_kit::NSView>().as_ref() }.window().map(|win| win.windowNumber()),
                            _ => None,
                        });
                        match number.map(|n| opensky_client::selfshot::capture_own_window(n, path)) {
                            Some(Ok((w, h))) => eprintln!("saved a {w}x{h} image of the window to {}", path.display()),
                            Some(Err(e)) => eprintln!("window capture failed: {e:#}"),
                            None => eprintln!("window capture failed: no window"),
                        }
                    }
                    if let Some(session) = &self.session {
                        eprintln!("{} frames presented, {} skipped while catching up", session.frames_presented(), session.frames_skipped());
                    }
                    self.send(InputEvent::ReleaseAll);
                    event_loop.exit();
                }
                UserEvent::Failed(reason) => {
                    eprintln!("error: {reason}");
                    self.exit_code = 1;
                    event_loop.exit();
                }
                UserEvent::Session(event) => {
                    match &event {
                        Event::Stats { .. } => {
                            if let (Some(line), Some(session)) = (describe(&event), &self.session) {
                                if self.print_stats {
                                    eprintln!("{line}");
                                }
                                self.set_title(&format!("OpenSky — {} — {line}", session.info.host_name));
                            }
                        }
                        Event::Mic { .. } => {
                            if let Some(line) = describe(&event) {
                                eprintln!("{line}");
                            }
                        }
                        Event::Closed { reason } => {
                            eprintln!("disconnected: {reason}");
                            event_loop.exit();
                        }
                    }
                }
            }
        }

        fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
            match event {
                WindowEvent::CloseRequested => {
                    self.send(InputEvent::ReleaseAll);
                    event_loop.exit();
                }
                WindowEvent::Focused(focused) => {
                    self.focused = focused;
                    if !focused {
                        // Whatever was held stays held on the host otherwise.
                        self.send(InputEvent::ReleaseAll);
                        self.consumed.clear();
                    }
                    if let Some(w) = &self.window {
                        w.set_cursor_visible(self.local_cursor || !focused || self.session.is_none());
                    }
                }
                WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
                WindowEvent::CursorMoved { position, .. } => {
                    self.pointer = (position.x, position.y);
                    let (x, y) = self.pointer_normalized();
                    self.send(InputEvent::MouseMove { x, y });
                }
                WindowEvent::MouseInput { state, button, .. } => {
                    let button = match button {
                        winit::event::MouseButton::Left => MouseButton::Left,
                        winit::event::MouseButton::Right => MouseButton::Right,
                        winit::event::MouseButton::Middle => MouseButton::Middle,
                        winit::event::MouseButton::Back => MouseButton::Back,
                        winit::event::MouseButton::Forward => MouseButton::Forward,
                        winit::event::MouseButton::Other(_) => return,
                    };
                    let (x, y) = self.pointer_normalized();
                    self.send(InputEvent::MouseButton { button, pressed: state == ElementState::Pressed, x, y });
                }
                WindowEvent::MouseWheel { delta, .. } => {
                    let event = match delta {
                        MouseScrollDelta::LineDelta(dx, dy) => InputEvent::Scroll { dx, dy, precise: false },
                        MouseScrollDelta::PixelDelta(p) => {
                            // Physical pixels here; the host scrolls in points.
                            let scale = self.window.as_ref().map(|w| w.scale_factor()).unwrap_or(1.0).max(0.1);
                            InputEvent::Scroll { dx: (p.x / scale) as f32, dy: (p.y / scale) as f32, precise: true }
                        }
                    };
                    self.send(event);
                }
                WindowEvent::KeyboardInput { event, .. } => {
                    let PhysicalKey::Code(code) = event.physical_key else { return };
                    let pressed = event.state == ElementState::Pressed;
                    // A key that triggered a local shortcut stays ours until it
                    // is released: its auto-repeats and its key-up are swallowed
                    // even if the modifiers have since been let go.
                    if self.consumed.contains(&code) {
                        if !pressed {
                            self.consumed.remove(&code);
                        }
                        return;
                    }
                    if pressed && !event.repeat && self.local_chord() && matches!(code, KeyCode::KeyQ | KeyCode::KeyF) {
                        self.consumed.insert(code);
                        // The chord's modifiers already went to the host; let go of them.
                        self.send(InputEvent::ReleaseAll);
                        match code {
                            KeyCode::KeyQ => event_loop.exit(),
                            _ => self.toggle_fullscreen(),
                        }
                        return;
                    }
                    if let Some(usage) = hid_usage(code) {
                        // Auto-repeat arrives as further presses; the host marks them as repeats.
                        self.send(InputEvent::Key { usage, pressed });
                    }
                }
                _ => {}
            }
        }
    }

    fn run_windowed(mut plan: Plan, runtime: tokio::runtime::Runtime) -> Result<()> {
        // First contact needs a terminal prompt, which is awkward behind a
        // window; say so up front instead of hanging.
        if plan.pin.is_none() && !std::io::stdin().is_terminal() {
            bail!("this host is not known yet and there is no terminal to confirm its fingerprint; pass --fingerprint");
        }
        let (local_cursor, view_only, fullscreen) = (plan.local_cursor, plan.view_only, plan.fullscreen);
        let (print_stats, duration, capture_to) = (plan.print_stats, plan.duration, plan.capture_to.take());
        plan.config.client_name.truncate(64);

        // No default menu: ⌘Q and friends must reach the window so they can be
        // forwarded, rather than quitting the client.
        let event_loop = EventLoop::<UserEvent>::with_user_event().with_default_menu(false).build().context("creating the event loop")?;
        let mut app = App {
            runtime,
            proxy: event_loop.create_proxy(),
            plan: Some(plan),
            local_cursor,
            view_only,
            fullscreen,
            print_stats,
            duration,
            capture_to,
            window: None,
            session: None,
            video: (1920, 1080),
            pointer: (0.0, 0.0),
            modifiers: ModifiersState::empty(),
            focused: true,
            consumed: HashSet::new(),
            exit_code: 0,
        };
        event_loop.run_app(&mut app).context("running the event loop")?;
        // Orderly exit: release anything held on the host (and wait for that
        // to be delivered), then stop the decoder and the microphone.
        if let Some(session) = app.session.take() {
            app.runtime.block_on(session.shutdown());
        }
        app.runtime.shutdown_timeout(Duration::from_millis(300));
        if app.exit_code != 0 {
            std::process::exit(app.exit_code);
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::split_host_port;

        #[test]
        fn host_port_parsing() {
            let d = opensky_protocol::DEFAULT_PORT;
            assert_eq!(split_host_port("studio.local"), ("studio.local".into(), d));
            assert_eq!(split_host_port("studio.local:5000"), ("studio.local".into(), 5000));
            assert_eq!(split_host_port("100.64.0.7:47800"), ("100.64.0.7".into(), 47800));
            assert_eq!(split_host_port("fd7a:115c:a1e0::1"), ("fd7a:115c:a1e0::1".into(), d));
            assert_eq!(split_host_port("[fd7a:115c:a1e0::1]:6000"), ("fd7a:115c:a1e0::1".into(), 6000));
            assert_eq!(split_host_port("[::1]"), ("::1".into(), d));
            assert_eq!(split_host_port("host:notaport"), ("host:notaport".into(), d));
        }
    }
}
