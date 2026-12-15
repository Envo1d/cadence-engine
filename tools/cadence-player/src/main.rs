//! `cadence-player`: a minimal windowed player.
//!
//! ```text
//! cadence-player [--start SECS] [--no-audio] [--device NAME] [--lang CODE] [--software] [--threads N] <file>
//! ```
//!
//! Keys: Space play/pause, Left/Right seek -/+5 s (to a keyframe), Up/Down volume,
//! `[` and `]` speed -/+0.25x, S next subtitle track (then none), Z and X
//! subtitle delay -/+100 ms, A next audio track, F fullscreen, Esc quit. The
//! title bar shows the position.
//! This host has no text renderer, so subtitles are printed to the console
//! as they change (bitmap subtitles as their size and place). `--lang`
//! picks the audio track in that language (e.g. `rus`) at open.
//!
//! It is a thin host for `cadence::Player`: every redraw it calls
//! `update`, then draws `current_frame` with the D3D11 renderer and
//! presents with vsync. Windows only for now (the renderer is D3D11).

use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "usage: cadence-player [--start SECS] [--no-audio] [--device NAME] [--lang CODE] [--software] [--threads N] <file>";

#[derive(Debug)]
struct Args {
    file: PathBuf,
    start: f64,
    config: cadence::PlayerConfig,
}

fn parse_args() -> Result<Args, String> {
    let mut file = None;
    let mut start = 0.0;
    let mut config = cadence::PlayerConfig::default();
    let mut it = std::env::args_os().skip(1);
    while let Some(a) = it.next() {
        match a.to_str() {
            Some("--no-audio") => config.audio = cadence::AudioMode::Disabled,
            Some("--software") => config.hardware = cadence::HardwarePolicy::Disable,
            Some("--threads") => {
                let n = it.next().and_then(|v| v.to_str()?.parse().ok());
                config.decoder_threads = Some(n.ok_or("--threads needs a positive number")?);
            }
            Some("--device") => {
                let name = it.next().and_then(|v| v.into_string().ok());
                config.audio = cadence::AudioMode::Device(name.ok_or("--device needs a name")?);
            }
            Some("--lang") => {
                let lang = it.next().and_then(|v| v.into_string().ok());
                config.audio_language = Some(lang.ok_or("--lang needs a language code")?);
            }
            Some("--start") => {
                start = it
                    .next()
                    .and_then(|v| v.to_str().and_then(|s| s.parse::<f64>().ok()))
                    .filter(|x| x.is_finite() && *x >= 0.0)
                    .ok_or("--start needs a non-negative number")?;
            }
            Some(s) if s.starts_with("--") => return Err(format!("unknown option {s}")),
            _ => file = Some(PathBuf::from(a)),
        }
    }
    Ok(Args {
        file: file.ok_or("no input file")?,
        start,
        config,
    })
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn run(args: Args) -> Result<(), String> {
    let _ = (args.file, args.start, args.config);
    Err("cadence-player needs Windows (the only renderer today is D3D11)".into())
}

#[cfg(windows)]
fn run(args: Args) -> Result<(), String> {
    use winit::event_loop::EventLoop;
    let event_loop = EventLoop::new().map_err(|e| e.to_string())?;
    let mut app = app::App::new(args);
    event_loop.run_app(&mut app).map_err(|e| e.to_string())?;
    app.into_result()
}

#[cfg(windows)]
mod app {
    use std::time::{Duration, Instant};

    use cadence::windows::{GpuContext, WindowSurface};
    use cadence::{Player, PlayerEvent, PlayerState, SeekMode};
    use winit::application::ApplicationHandler;
    use winit::dpi::{LogicalSize, PhysicalSize};
    use winit::event::{ElementState, KeyEvent, WindowEvent};
    use winit::event_loop::ActiveEventLoop;
    use winit::keyboard::{Key, NamedKey};
    use winit::window::{Fullscreen, Window, WindowId};

    use super::Args;

    pub(crate) struct App {
        args: Args,
        running: Option<Running>,
        error: Option<String>,
    }

    struct Running {
        // Field order matters: the swap chain must go before the window.
        surface: WindowSurface,
        window: Window,
        player: Player,
        name: String,
        title_at: Instant,
        /// `frames_shown` at the last redraw: unchanged means the same
        /// frame, which the renderer then does not upload again.
        shown: Option<u64>,
    }

    impl App {
        pub(crate) fn new(args: Args) -> Self {
            Self {
                args,
                running: None,
                error: None,
            }
        }

        pub(crate) fn into_result(self) -> Result<(), String> {
            self.error.map_or(Ok(()), Err)
        }

        fn fail(&mut self, event_loop: &ActiveEventLoop, e: String) {
            self.error = Some(e);
            self.running = None;
            event_loop.exit();
        }

        fn start(&self, event_loop: &ActiveEventLoop) -> Result<Running, String> {
            let file = &self.args.file;
            let mut player = Player::open_with(file, self.args.config.clone())
                .map_err(|e| format!("{}: {e}", file.display()))?;
            describe(&player);
            if self.args.start > 0.0 {
                player.seek(Duration::from_secs_f64(self.args.start));
            }
            let (w, h) = player
                .video_rotation()
                .apply(player.video_size().unwrap_or((640, 360)));
            // Fit large videos into a 1280x720 logical window.
            let scale = (1280.0 / f64::from(w)).min(720.0 / f64::from(h)).min(1.0);
            let attrs = Window::default_attributes()
                .with_title("cadence-player")
                .with_inner_size(LogicalSize::new(f64::from(w) * scale, f64::from(h) * scale));
            let window = event_loop.create_window(attrs).map_err(|e| e.to_string())?;
            // Without hardware decoding there is no shared device yet; the
            // renderer still needs one (CPU frames are uploaded to it).
            let gpu = match player.gpu() {
                Some(g) => g.clone(),
                None => GpuContext::shared().map_err(|e| e.to_string())?,
            };
            let size = window.inner_size();
            let mut surface = WindowSurface::new(&gpu, &window, size.width, size.height)
                .map_err(|e| e.to_string())?;
            surface
                .renderer_mut()
                .set_aspect_ratio(player.display_aspect());
            surface.renderer_mut().set_rotation(player.video_rotation());
            player.play().map_err(|e| e.to_string())?;
            let name = file.file_name().map_or_else(
                || file.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            Ok(Running {
                surface,
                window,
                player,
                name,
                title_at: Instant::now() - Duration::from_secs(1),
                shown: None,
            })
        }
    }

    impl ApplicationHandler for App {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            if self.running.is_some() {
                return;
            }
            match self.start(event_loop) {
                Ok(r) => {
                    r.window.request_redraw();
                    self.running = Some(r);
                }
                Err(e) => self.fail(event_loop, e),
            }
        }

        fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
            let Some(r) = self.running.as_mut() else {
                return;
            };
            let result = match event {
                WindowEvent::CloseRequested => {
                    event_loop.exit();
                    Ok(())
                }
                WindowEvent::Resized(PhysicalSize { width, height }) => {
                    r.surface.resize(width, height).map_err(|e| e.to_string())
                }
                WindowEvent::KeyboardInput {
                    event:
                        KeyEvent {
                            state: ElementState::Pressed,
                            logical_key,
                            ..
                        },
                    ..
                } => r.key(event_loop, &logical_key),
                WindowEvent::RedrawRequested => r.redraw(),
                _ => Ok(()),
            };
            if let Err(e) = result {
                self.fail(event_loop, e);
            }
        }
    }

    impl Running {
        fn key(&mut self, event_loop: &ActiveEventLoop, key: &Key) -> Result<(), String> {
            let p = &mut self.player;
            let (volume, speed) = (p.volume(), p.speed());
            match key {
                Key::Named(NamedKey::Space) => p.toggle_pause().map_err(|e| e.to_string())?,
                // Keyframe seeks, as most players step: far cheaper than
                // exact ones in long groups of pictures.
                Key::Named(NamedKey::ArrowLeft) => p.seek_by_with(-5.0, SeekMode::PreviousKeyframe),
                Key::Named(NamedKey::ArrowRight) => p.seek_by_with(5.0, SeekMode::NextKeyframe),
                Key::Named(NamedKey::ArrowUp) => p.set_volume((volume + 0.1).min(2.0)),
                Key::Named(NamedKey::ArrowDown) => p.set_volume((volume - 0.1).max(0.0)),
                Key::Character(c) if c.as_str() == "[" => p.set_speed(speed - 0.25),
                Key::Character(c) if c.as_str() == "]" => p.set_speed(speed + 0.25),
                Key::Character(c) if c.eq_ignore_ascii_case("s") => {
                    let shown = p.cycle_subtitle_track();
                    let track =
                        shown.and_then(|id| p.subtitle_tracks().iter().find(|t| t.id == id));
                    match track {
                        Some(t) => println!(
                            "subtitles: {} {}",
                            t.codec.name(),
                            t.language.as_deref().or(t.title.as_deref()).unwrap_or("")
                        ),
                        None => println!("subtitles: off"),
                    }
                }
                Key::Character(c) if c.eq_ignore_ascii_case("z") || c.eq_ignore_ascii_case("x") => {
                    let step = if c.eq_ignore_ascii_case("z") {
                        -100
                    } else {
                        100
                    };
                    let delay = p.subtitle_delay_ms().saturating_add(step);
                    p.set_subtitle_delay_ms(delay);
                    println!("subtitle delay: {delay:+} ms");
                }
                Key::Character(c) if c.eq_ignore_ascii_case("a") => {
                    match p.cycle_audio_track() {
                        Ok(Some(id)) => {
                            if let Some(t) = p.audio_tracks().iter().find(|t| t.id == id) {
                                println!("audio: {t}");
                            }
                        }
                        Ok(None) => println!("audio: none"),
                        // No sound (--no-audio) or the track cannot be decoded.
                        Err(e) => eprintln!("audio track: {e}"),
                    }
                }
                Key::Named(NamedKey::Escape) => event_loop.exit(),
                Key::Character(c) if c.eq_ignore_ascii_case("f") => {
                    let full = self.window.fullscreen().is_some();
                    self.window
                        .set_fullscreen((!full).then_some(Fullscreen::Borderless(None)));
                }
                _ => {}
            }
            self.title_at = Instant::now() - Duration::from_secs(1);
            Ok(())
        }

        fn redraw(&mut self) -> Result<(), String> {
            self.player.update();
            while let Some(event) = self.player.poll_event() {
                match event {
                    PlayerEvent::Ended => println!("end of file"),
                    PlayerEvent::FrameReady { .. } => {}
                    PlayerEvent::SubtitlesChanged => {
                        for cue in self.player.subtitles() {
                            match &cue.image {
                                Some(i) => println!(
                                    "> [picture {}x{} at {},{}]",
                                    i.width, i.height, i.x, i.y
                                ),
                                None => {
                                    println!("> {}", cue.text.to_plain().replace('\n', " / "));
                                }
                            }
                        }
                    }
                    PlayerEvent::Warning(w) => eprintln!("warning: {w}"),
                    PlayerEvent::AudioLost(e) => eprintln!("audio lost: {e}"),
                    PlayerEvent::DecoderChanged {
                        from, to, reason, ..
                    } => {
                        eprintln!("decoder: {from} failed ({reason}), now {to}");
                    }
                    other => eprintln!("{other:?}"),
                }
            }
            // Present blocks until vsync, which paces this loop at the
            // display's refresh rate.
            let hdr_before = self.surface.hdr_output();
            let shown = self.player.stats().frames_shown;
            let frame = self.player.current_frame();
            if self.shown == Some(shown) {
                self.surface.render_again(frame, true)
            } else {
                self.surface.render(frame, true)
            }
            .map_err(|e| e.to_string())?;
            self.shown = Some(shown);
            let hdr = self.surface.hdr_output();
            if hdr != hdr_before {
                match hdr {
                    Some(d) => println!(
                        "display: HDR, peak {:.0} cd/m², SDR white {:.0} cd/m²",
                        d.peak_nits, d.sdr_white_nits
                    ),
                    None => println!("display: SDR"),
                }
            }
            if self.title_at.elapsed() >= Duration::from_millis(250) {
                self.title_at = Instant::now();
                self.window.set_title(&self.title());
            }
            self.window.request_redraw();
            Ok(())
        }

        fn title(&self) -> String {
            let p = &self.player;
            let state = match p.state() {
                PlayerState::Playing => "",
                PlayerState::Paused => "  [paused]",
                PlayerState::Ended => "  [ended]",
            };
            let total = p.duration().map_or_else(|| "?".into(), clock);
            format!(
                "{}  {} / {total}  vol {:.0}%  {}x{state}",
                self.name,
                clock(p.position()),
                p.volume() * 100.0,
                p.speed()
            )
        }
    }

    fn clock(d: Duration) -> String {
        let s = d.as_secs();
        if s >= 3600 {
            format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
        } else {
            format!("{}:{:02}", s / 60, s % 60)
        }
    }

    fn describe(player: &Player) {
        #[cfg(feature = "ffmpeg")]
        match cadence::ffmpeg::load() {
            Ok(f) => println!("ffmpeg: {} ({})", f.version, f.license),
            Err(e) => println!("ffmpeg: not used: {e}"),
        }
        for info in [player.audio_decoder(), player.video_decoder()]
            .into_iter()
            .flatten()
        {
            println!("{info}");
        }
        println!(
            "output: {}, frames {}",
            if player.has_audio_output() {
                "audio device"
            } else {
                "no audio"
            },
            if player.gpu().is_some() {
                "on GPU (zero-copy when hardware-decoded)"
            } else {
                "in system memory"
            }
        );
    }
}
