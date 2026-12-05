//! A small gpui video player.
//!
//! ```text
//! cargo run --release -p cadence-gpui --example player -- movie.mp4
//! ```
//!
//! Space play/pause, Left/Right seek -/+5 s, Up/Down volume, `[` and `]` speed
//! -/+0.25x, S next subtitle track (then none), Esc quit.

#[cfg(not(any(windows, target_os = "macos")))]
fn main() {
    eprintln!("this example needs Windows or macOS (gpui does not build on Linux yet)");
}

#[cfg(any(windows, target_os = "macos"))]
fn main() {
    app::main();
}

#[cfg(any(windows, target_os = "macos"))]
mod app {
    use std::time::Duration;

    use cadence_gpui::{VideoPlayer, VideoPlayerEvent, cadence, video_view};
    use gpui::{
        App, Application, Bounds, ClickEvent, Context, Entity, FocusHandle, KeyBinding,
        SharedString, Subscription, Window, WindowBounds, WindowOptions, actions, div, prelude::*,
        px, rgb, size,
    };

    actions!(
        player,
        [
            TogglePlay,
            SeekBack,
            SeekForward,
            VolumeUp,
            VolumeDown,
            SpeedDown,
            SpeedUp,
            CycleSubtitles,
            Quit
        ]
    );

    struct PlayerWindow {
        video: Entity<VideoPlayer>,
        focus: FocusHandle,
        status: SharedString,
        _subscriptions: Vec<Subscription>,
    }

    impl PlayerWindow {
        fn new(video: Entity<VideoPlayer>, window: &mut Window, cx: &mut Context<Self>) -> Self {
            let focus = cx.focus_handle();
            focus.focus(window);
            let subscriptions = vec![
                // Re-render the controls when the player notifies (state or
                // second changed).
                cx.observe(&video, |_, _, cx| cx.notify()),
                cx.subscribe(&video, |this, _, event: &VideoPlayerEvent, cx| {
                    match event {
                        VideoPlayerEvent::Ended => this.status = "ended".into(),
                        VideoPlayerEvent::Warning(w) => {
                            this.status = format!("warning: {w}").into()
                        }
                        VideoPlayerEvent::AudioLost(e) => {
                            this.status = format!("audio lost: {e}").into();
                        }
                        VideoPlayerEvent::DecoderChanged { from, to, .. } => {
                            this.status = format!("decoder {from} failed, now {to}").into();
                        }
                        _ => return,
                    }
                    cx.notify();
                }),
            ];
            Self {
                video,
                focus,
                status: SharedString::default(),
                _subscriptions: subscriptions,
            }
        }

        fn with_video(
            &mut self,
            cx: &mut Context<Self>,
            f: impl FnOnce(&mut VideoPlayer, &mut Context<VideoPlayer>),
        ) {
            self.video.update(cx, f);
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

    fn button(
        id: &'static str,
        label: impl Into<SharedString>,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .px_3()
            .py_1()
            .rounded_md()
            .bg(rgb(0x2a2a2a))
            .hover(|s| s.bg(rgb(0x3a3a3a)))
            .cursor_pointer()
            .child(label.into())
            .on_click(on_click)
    }

    /// "subs: eng" (language or title of the track shown), "subs: off", or
    /// nothing for a file without subtitles.
    fn subtitle_label(v: &VideoPlayer) -> String {
        if v.subtitle_tracks().is_empty() {
            return String::new();
        }
        let shown = v
            .subtitle_track()
            .and_then(|id| v.subtitle_tracks().iter().find(|t| t.id == id));
        match shown {
            Some(t) => format!(
                "subs: {}",
                t.language.as_deref().or(t.title.as_deref()).unwrap_or("on")
            ),
            None => "subs: off".to_string(),
        }
    }

    impl Render for PlayerWindow {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let v = self.video.read(cx);
            let time = format!(
                "{} / {}",
                clock(v.position()),
                v.duration().map_or_else(|| "?".to_string(), clock)
            );
            let volume = format!("vol {:.0}%  {}x", v.volume() * 100.0, v.speed());
            let subtitles = subtitle_label(v);
            let play_label = if v.is_playing() { "Pause" } else { "Play" };

            div()
                .track_focus(&self.focus)
                .on_action(cx.listener(|this, _: &TogglePlay, _, cx| {
                    this.with_video(cx, |v, cx| {
                        let _ = v.toggle_pause(cx);
                    });
                }))
                .on_action(cx.listener(|this, _: &SeekBack, _, cx| {
                    this.with_video(cx, |v, cx| v.seek_by(-5.0, cx));
                }))
                .on_action(cx.listener(|this, _: &SeekForward, _, cx| {
                    this.with_video(cx, |v, cx| v.seek_by(5.0, cx));
                }))
                .on_action(cx.listener(|this, _: &VolumeUp, _, cx| {
                    this.with_video(cx, |v, cx| {
                        let vol = v.volume();
                        v.set_volume((vol + 0.1).min(2.0), cx);
                    });
                }))
                .on_action(cx.listener(|this, _: &VolumeDown, _, cx| {
                    this.with_video(cx, |v, cx| {
                        let vol = v.volume();
                        v.set_volume((vol - 0.1).max(0.0), cx);
                    });
                }))
                .on_action(cx.listener(|this, _: &SpeedDown, _, cx| {
                    this.with_video(cx, |v, cx| {
                        let speed = v.speed();
                        v.set_speed(speed - 0.25, cx);
                    });
                }))
                .on_action(cx.listener(|this, _: &SpeedUp, _, cx| {
                    this.with_video(cx, |v, cx| {
                        let speed = v.speed();
                        v.set_speed(speed + 0.25, cx);
                    });
                }))
                .on_action(cx.listener(|this, _: &CycleSubtitles, _, cx| {
                    this.with_video(cx, |v, cx| {
                        v.cycle_subtitle_track(cx);
                    });
                }))
                .on_action(|_: &Quit, _, cx| cx.quit())
                .size_full()
                .flex()
                .flex_col()
                .bg(rgb(0x101010))
                .text_color(rgb(0xe0e0e0))
                .child(video_view(self.video.clone()).flex_grow().w_full())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .p_2()
                        .child(button(
                            "back",
                            "-5 s",
                            cx.listener(|this, _, _, cx| {
                                this.with_video(cx, |v, cx| v.seek_by(-5.0, cx));
                            }),
                        ))
                        .child(button(
                            "play",
                            play_label,
                            cx.listener(|this, _, _, cx| {
                                this.with_video(cx, |v, cx| {
                                    let _ = v.toggle_pause(cx);
                                });
                            }),
                        ))
                        .child(button(
                            "forward",
                            "+5 s",
                            cx.listener(|this, _, _, cx| {
                                this.with_video(cx, |v, cx| v.seek_by(5.0, cx));
                            }),
                        ))
                        .child(time)
                        .child(volume)
                        .child(subtitles)
                        .child(self.status.clone()),
                )
        }
    }

    pub(crate) fn main() {
        let Some(path) = std::env::args_os().nth(1) else {
            eprintln!("usage: player <file>");
            return;
        };
        let player = match cadence::Player::open(&path) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("{}: {e}", std::path::Path::new(&path).display());
                return;
            }
        };
        let (w, h) = player
            .video_rotation()
            .apply(player.video_size().unwrap_or((960, 540)));
        // Fit big videos into a 1280x720 window, plus the control bar.
        let scale = (1280.0 / w as f32).min(720.0 / h as f32).min(1.0);
        let (ww, wh) = (w as f32 * scale, h as f32 * scale + 44.0);

        Application::new().run(move |cx: &mut App| {
            cx.bind_keys([
                KeyBinding::new("space", TogglePlay, None),
                KeyBinding::new("left", SeekBack, None),
                KeyBinding::new("right", SeekForward, None),
                KeyBinding::new("up", VolumeUp, None),
                KeyBinding::new("down", VolumeDown, None),
                KeyBinding::new("[", SpeedDown, None),
                KeyBinding::new("]", SpeedUp, None),
                KeyBinding::new("s", CycleSubtitles, None),
                KeyBinding::new("escape", Quit, None),
            ]);
            cx.on_window_closed(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let bounds = Bounds::centered(None, size(px(ww), px(wh)), cx);
            let opened = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                move |window, cx| {
                    let video = cx.new(|cx| VideoPlayer::new(player, cx));
                    video.update(cx, |v, cx| {
                        if let Err(e) = v.play(cx) {
                            eprintln!("play: {e}");
                        }
                    });
                    cx.new(|cx| PlayerWindow::new(video, window, cx))
                },
            );
            if let Err(e) = opened {
                eprintln!("window: {e}");
                cx.quit();
            }
            cx.activate(true);
        });
    }
}
