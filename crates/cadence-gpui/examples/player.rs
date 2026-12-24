//! A small gpui video player.
//!
//! ```text
//! cargo run --release -p cadence-gpui --example player -- movie.mp4
//! ```
//!
//! Space play/pause, Left/Right seek -/+5 s, Up/Down volume, `[` and `]` speed
//! -/+0.25x, S next subtitle track (then none), T next subtitle look
//! (outline, shadow, outline and shadow, boxed yellow), Z and X subtitle
//! delay -/+100 ms, A next audio track, Esc quit.
//! V next way to show a stereo or VR video (3D side by side, VR180, ...),
//! E other eye; in VR drag with the left button to look around, scroll to
//! zoom, R to look straight ahead again.
//! With several audio tracks a row of buttons picks one.

#[cfg(not(any(windows, target_os = "macos")))]
fn main() {
    eprintln!("this example needs Windows or macOS (its gpui part is not built on Linux)");
}

#[cfg(any(windows, target_os = "macos"))]
fn main() {
    app::main();
}

#[cfg(any(windows, target_os = "macos"))]
mod app {
    use std::time::Duration;

    use cadence_gpui::{
        SubtitleShadow, SubtitleStyle, VideoPlayer, VideoPlayerEvent,
        cadence::{self, Camera, Eye, Projection, StereoLayout, ViewMode},
        video_view,
    };
    use gpui::{
        App, Bounds, ClickEvent, Context, Entity, FocusHandle, KeyBinding, MouseButton,
        MouseDownEvent, MouseMoveEvent, Pixels, Point, ScrollEvent, SharedString, Subscription,
        Window, WindowBounds, WindowOptions, actions, div, prelude::*, px, rgb, size,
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
            CycleSubtitleStyle,
            SubtitlesEarlier,
            SubtitlesLater,
            CycleAudio,
            CycleView,
            SwitchEye,
            ResetCamera,
            Quit
        ]
    );

    /// An app's own subtitle look: larger yellow text on a dark box, raised
    /// off the bottom edge, ignoring the file's colours and placement.
    fn boxed_subtitles() -> SubtitleStyle {
        SubtitleStyle {
            font_size: 0.065,
            color: gpui::yellow(),
            outline_width: 0.0,
            background: Some(gpui::black().opacity(0.65)),
            margin_vertical: 0.08,
            file_styles: false,
            ..Default::default()
        }
    }

    /// The subtitle looks T steps through, the default (outline) first.
    fn subtitle_looks() -> [(&'static str, SubtitleStyle); 4] {
        let shadow = Some(SubtitleShadow::default());
        [
            ("outline", SubtitleStyle::default()),
            (
                "shadow",
                SubtitleStyle {
                    outline_width: 0.0,
                    shadow,
                    ..Default::default()
                },
            ),
            (
                "outline and shadow",
                SubtitleStyle {
                    shadow,
                    ..Default::default()
                },
            ),
            ("box", boxed_subtitles()),
        ]
    }

    /// The ways to show a video V steps through, as it is first.
    fn view_modes() -> [(&'static str, ViewMode); 9] {
        use Projection::{Equirectangular, Fisheye, Flat, HalfEquirectangular};
        use StereoLayout::{HalfSideBySide, HalfTopBottom, Mono, SideBySide, TopBottom};
        let fisheye = Fisheye { fov: 190.0 };
        [
            ("as it is", ViewMode::default()),
            ("3D half SBS", ViewMode::new(Flat, HalfSideBySide)),
            ("3D full SBS", ViewMode::new(Flat, SideBySide)),
            ("3D half top-bottom", ViewMode::new(Flat, HalfTopBottom)),
            ("VR180 SBS", ViewMode::new(HalfEquirectangular, SideBySide)),
            ("VR180 fisheye SBS", ViewMode::new(fisheye, SideBySide)),
            ("VR360", ViewMode::new(Equirectangular, Mono)),
            (
                "VR360 top-bottom",
                ViewMode::new(Equirectangular, TopBottom),
            ),
            ("VR360 SBS", ViewMode::new(Equirectangular, SideBySide)),
        ]
    }

    struct PlayerWindow {
        video: Entity<VideoPlayer>,
        focus: FocusHandle,
        status: SharedString,
        /// Where the pointer was while it drags the VR camera.
        dragging: Option<Point<Pixels>>,
        _subscriptions: Vec<Subscription>,
    }

    impl PlayerWindow {
        fn new(video: Entity<VideoPlayer>, window: &mut Window, cx: &mut Context<Self>) -> Self {
            let focus = cx.focus_handle();
            focus.focus(window, cx);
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
                        VideoPlayerEvent::AudioTrackChanged(id) => {
                            this.status = format!("audio track {id}").into();
                        }
                        VideoPlayerEvent::ReadTimedOut => {
                            this.status = "the disk does not answer".into();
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
                dragging: None,
                _subscriptions: subscriptions,
            }
        }

        /// Plays audio track `id`, or the next one with `None`; a failure
        /// shows in the status line.
        fn select_audio(&mut self, id: Option<usize>, cx: &mut Context<Self>) {
            let r = self.video.update(cx, |v, cx| match id {
                Some(id) => v.select_audio_track(id, cx),
                None => v.cycle_audio_track(cx).map(|_| ()),
            });
            if let Err(e) = r {
                self.status = format!("audio track: {e}").into();
                cx.notify();
            }
        }

        /// Shows the next of [`subtitle_looks`], naming it in the status
        /// line.
        fn cycle_subtitle_style(&mut self, cx: &mut Context<Self>) {
            let looks = subtitle_looks();
            let current = self.video.read(cx).subtitle_style();
            let shown = looks.iter().position(|(_, style)| style == current);
            let next = shown.map_or(0, |i| (i + 1) % looks.len());
            let (name, style) = looks[next].clone();
            self.status = format!("subtitle look: {name}").into();
            self.with_video(cx, |v, cx| v.set_subtitle_style(style, cx));
        }

        /// Shows the video in the next of [`view_modes`], keeping the eye.
        fn cycle_view(&mut self, cx: &mut Context<Self>) {
            let modes = view_modes();
            let current = self.video.read(cx).view_mode();
            let shown = modes.iter().position(|(_, m)| {
                (m.projection, m.layout) == (current.projection, current.layout)
            });
            let (name, mode) = modes[shown.map_or(0, |i| (i + 1) % modes.len())];
            self.status = format!("view: {name}").into();
            let mode = ViewMode {
                eye: current.eye,
                ..mode
            };
            self.with_video(cx, |v, cx| v.set_view_mode(mode, cx));
        }

        fn switch_eye(&mut self, cx: &mut Context<Self>) {
            self.with_video(cx, |v, cx| {
                let view = v.view_mode();
                let eye = match view.eye {
                    Eye::Left => Eye::Right,
                    Eye::Right => Eye::Left,
                };
                v.set_view_mode(ViewMode { eye, ..view }, cx);
            });
        }

        fn drag(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
            let Some(last) = self.dragging else { return };
            if event.pressed_button != Some(MouseButton::Left) {
                self.dragging = None;
                return;
            }
            self.dragging = Some(event.position);
            self.with_video(cx, |v, cx| v.drag_camera(event.position - last, cx));
        }

        fn shift_subtitles(&mut self, by_ms: i64, cx: &mut Context<Self>) {
            self.with_video(cx, |v, cx| {
                let delay = v.subtitle_delay_ms();
                v.set_subtitle_delay_ms(delay.saturating_add(by_ms), cx);
            });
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

    /// "subs: eng" (language or title of the track shown) with the delay if
    /// there is one, "subs: off", or nothing for a file without subtitles.
    fn subtitle_label(v: &VideoPlayer) -> String {
        if v.subtitle_tracks().is_empty() {
            return String::new();
        }
        let shown = v
            .subtitle_track()
            .and_then(|id| v.subtitle_tracks().iter().find(|t| t.id == id));
        match shown {
            Some(t) => {
                let name = t.language.as_deref().or(t.title.as_deref()).unwrap_or("on");
                match v.subtitle_delay_ms() {
                    0 => format!("subs: {name}"),
                    delay => format!("subs: {name} {delay:+} ms"),
                }
            }
            None => "subs: off".to_string(),
        }
    }

    /// One button per audio track ("eng · English Stereo · AAC 2ch"), the one
    /// playing highlighted; nothing for a file with fewer than two tracks.
    fn audio_picker(
        tracks: &[(usize, String)],
        active: Option<usize>,
        cx: &mut Context<PlayerWindow>,
    ) -> impl IntoElement {
        let mut row = div().flex().flex_row().flex_wrap().gap_2().px_2().pb_2();
        if tracks.len() < 2 {
            return row;
        }
        row = row.child("audio:");
        for (id, label) in tracks {
            let id = *id;
            let bg = if active == Some(id) {
                0x2f5f9f
            } else {
                0x2a2a2a
            };
            row = row.child(
                div()
                    .id(("audio-track", id))
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(bg))
                    .hover(|s| s.bg(rgb(0x3a3a3a)))
                    .cursor_pointer()
                    .child(label.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_audio(Some(id), cx);
                    })),
            );
        }
        row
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
            let audio: Vec<(usize, String)> =
                v.audio_tracks().iter().map(|t| (t.id, t.label())).collect();
            let active_audio = v.audio_track();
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
                .on_action(cx.listener(|this, _: &CycleSubtitleStyle, _, cx| {
                    this.cycle_subtitle_style(cx);
                }))
                .on_action(cx.listener(|this, _: &SubtitlesEarlier, _, cx| {
                    this.shift_subtitles(-100, cx);
                }))
                .on_action(cx.listener(|this, _: &SubtitlesLater, _, cx| {
                    this.shift_subtitles(100, cx);
                }))
                .on_action(cx.listener(|this, _: &CycleAudio, _, cx| {
                    this.select_audio(None, cx);
                }))
                .on_action(cx.listener(|this, _: &CycleView, _, cx| this.cycle_view(cx)))
                .on_action(cx.listener(|this, _: &SwitchEye, _, cx| this.switch_eye(cx)))
                .on_action(cx.listener(|this, _: &ResetCamera, _, cx| {
                    this.with_video(cx, |v, cx| v.set_camera(Camera::default(), cx));
                }))
                .on_action(|_: &Quit, _, cx| cx.quit())
                .size_full()
                .flex()
                .flex_col()
                .bg(rgb(0x101010))
                .text_color(rgb(0xe0e0e0))
                .child(
                    div()
                        .flex()
                        .flex_grow(1.0)
                        .w_full()
                        .child(video_view(self.video.clone()).size_full())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, _, _| {
                                this.dragging = Some(event.position);
                            }),
                        )
                        .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                            this.drag(event, cx);
                        }))
                        .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                            let lines = f32::from(event.delta.pixel_delta(px(20.0)).y) / 20.0;
                            this.with_video(cx, |v, cx| v.zoom_camera(0.95f32.powf(lines), cx));
                        })),
                )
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
                .child(audio_picker(&audio, active_audio, cx))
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
        // At least 640x360 for the picture, so the controls fit next to
        // tiny videos.
        let (ww, wh) = (
            (w as f32 * scale).max(640.0),
            (h as f32 * scale).max(360.0) + 44.0,
        );
        // Room for the row of audio track buttons.
        let wh = if player.audio_tracks().len() > 1 {
            wh + 40.0
        } else {
            wh
        };

        gpui_platform::application().run(move |cx: &mut App| {
            cx.bind_keys([
                KeyBinding::new("space", TogglePlay, None),
                KeyBinding::new("left", SeekBack, None),
                KeyBinding::new("right", SeekForward, None),
                KeyBinding::new("up", VolumeUp, None),
                KeyBinding::new("down", VolumeDown, None),
                KeyBinding::new("[", SpeedDown, None),
                KeyBinding::new("]", SpeedUp, None),
                KeyBinding::new("s", CycleSubtitles, None),
                KeyBinding::new("t", CycleSubtitleStyle, None),
                KeyBinding::new("z", SubtitlesEarlier, None),
                KeyBinding::new("x", SubtitlesLater, None),
                KeyBinding::new("a", CycleAudio, None),
                KeyBinding::new("v", CycleView, None),
                KeyBinding::new("e", SwitchEye, None),
                KeyBinding::new("r", ResetCamera, None),
                KeyBinding::new("escape", Quit, None),
            ]);
            cx.on_window_closed(|cx, _| {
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
            // The window opens once this closure has returned.
            cx.spawn(async move |cx| {
                if let Err(e) = opened.await {
                    eprintln!("window: {e}");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
            cx.activate(true);
        });
    }
}
